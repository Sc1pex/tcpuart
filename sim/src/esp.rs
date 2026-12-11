//! The firmware, running in QEMU

use crate::{DEADLINE, Port, UartConfig, env_path};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    sync::{Mutex, mpsc},
    time::{Instant, sleep, timeout},
};

const FLASH_SIZE: usize = 4 * 1024 * 1024;
const EFUSE_SIZE: usize = 1024;
const TCP_PORT: u16 = 15113;

const UART1_BASE: u32 = 0x6001_0000;
const UART_CLKDIV: u32 = UART1_BASE + 0x14;
const UART_CONF0: u32 = UART1_BASE + 0x20;
const UART_CLOCK: u64 = 80_000_000;

pub struct Esp {
    addr: SocketAddr,
    qmp: Mutex<Qmp>,
    /// Receives a message every time the firmware finishes booting
    ready: Mutex<mpsc::UnboundedReceiver<()>>,
    dir: PathBuf,
    // Killed on drop
    _qemu: Child,
}

impl Esp {
    /// Returns once the firmware is ready to accept a client, along with the
    /// other side of its UART
    pub(crate) async fn start(dir: &Path) -> (Self, Port) {
        fs::write(dir.join("flash.bin"), flash_image()).expect("failed to write flash image");
        fs::write(dir.join("efuse.bin"), efuse_image()).expect("failed to write efuse image");

        // QEMU connects to these when it starts
        let qmp_listener = UnixListener::bind(dir.join("qmp.sock")).unwrap();
        let console_listener = UnixListener::bind(dir.join("console.sock")).unwrap();
        let uart_listener = UnixListener::bind(dir.join("uart.sock")).unwrap();

        let path = |name: &str| dir.join(name).display().to_string();
        let mut qemu = Command::new(qemu_path())
            .args(["-M", "esp32s3", "-m", "32M"])
            .args(["-display", "none", "-monitor", "none"])
            .args([
                "-global",
                "driver=timer.esp32s3.timg,property=wdt_disable,value=true",
            ])
            .args([
                "-global",
                "driver=nvram.esp32s3.efuse,property=drive,value=efuse",
            ])
            .arg("-drive")
            .arg(format!(
                "file={},if=none,format=raw,id=efuse",
                path("efuse.bin")
            ))
            .arg("-drive")
            .arg(format!("file={},if=mtd,format=raw", path("flash.bin")))
            .args(["-nic", "user,model=open_eth"])
            // UART0: console
            .arg("-chardev")
            .arg(format!(
                "socket,id=console,path={},logfile={}",
                path("console.sock"),
                path("console.log")
            ))
            .args(["-serial", "chardev:console"])
            // UART1: device
            .arg("-chardev")
            .arg(format!("socket,id=device,path={}", path("uart.sock")))
            .args(["-serial", "chardev:device"])
            .arg("-qmp")
            .arg(format!("unix:{}", path("qmp.sock")))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(dir.join("qemu.log")).unwrap())
            .kill_on_drop(true)
            .spawn()
            .expect("failed to start QEMU");

        let connect = async {
            let (console, _) = console_listener.accept().await.unwrap();
            let (uart, _) = uart_listener.accept().await.unwrap();
            let (qmp, _) = qmp_listener.accept().await.unwrap();
            (console, uart, Qmp::new(qmp).await)
        };
        let (console, uart, mut qmp) = tokio::select! {
            res = timeout(DEADLINE, connect) => res.expect("QEMU did not start"),
            _ = qemu.wait() => panic!("QEMU failed to start:\n{}", read_log(dir, "qemu.log")),
        };

        let (ready_tx, ready_rx) = mpsc::unbounded_channel();
        tokio::spawn(watch_console(console, ready_tx));

        let esp = Self {
            addr: ([127, 0, 0, 1], qmp.forward_port().await).into(),
            qmp: Mutex::new(qmp),
            ready: Mutex::new(ready_rx),
            dir: dir.to_path_buf(),
            _qemu: qemu,
        };
        esp.wait_ready().await;
        (esp, Port::new("device", uart))
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Reset the ESP, and wait until it is ready to accept a client. Its
    /// connections are lost without notifying the other side.
    pub async fn reboot(&self) {
        while self.ready.lock().await.try_recv().is_ok() {}
        self.qmp.lock().await.execute("system_reset", None).await;
        self.wait_ready().await;
    }

    /// Stop executing the firmware
    pub async fn freeze(&self) {
        self.qmp.lock().await.execute("stop", None).await;
    }

    pub async fn unfreeze(&self) {
        self.qmp.lock().await.execute("cont", None).await;
    }

    /// Wait until the UART is configured as expected
    pub async fn wait_uart_config(&self, config: UartConfig) {
        let expected = (clkdiv(config.baudrate), conf0_stop_bits(config.stop_bits));
        let deadline = Instant::now() + DEADLINE;
        loop {
            let mut qmp = self.qmp.lock().await;
            let actual = (
                qmp.read_register(UART_CLKDIV).await,
                qmp.read_register(UART_CONF0).await & CONF0_STOP_BITS,
            );
            drop(qmp);

            if actual == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "UART is not configured as {config:?}: CLKDIV and CONF0 are {actual:#x?}, expected {expected:#x?}"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Everything logged by the firmware
    pub fn console(&self) -> String {
        read_log(&self.dir, "console.log")
    }

    async fn wait_ready(&self) {
        match timeout(DEADLINE, self.ready.lock().await.recv()).await {
            Ok(Some(())) => {}
            Ok(None) => panic!("QEMU exited:\n{}", read_log(&self.dir, "qemu.log")),
            Err(_) => panic!(
                "firmware was not ready after {DEADLINE:?}:\n{}",
                self.console()
            ),
        }
    }
}

fn read_log(dir: &Path, name: &str) -> String {
    let log = fs::read(dir.join(name)).unwrap_or_default();
    String::from_utf8_lossy(&log).into_owned()
}

async fn watch_console(console: UnixStream, ready: mpsc::UnboundedSender<()>) {
    let mut console = BufReader::new(console);
    let mut line = Vec::new();
    while matches!(console.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
        // Sent by server/main/net_qemu.c
        if line.trim_ascii() == b"SIM_READY" {
            let _ = ready.send(());
        }
        line.clear();
    }
}

/// Does the same calculation as `uart_ll_set_baudrate` from ESP-IDF.
///
/// The baudrate can't be calculated from the register, because QEMU does not
/// emulate the register of the other divider.
fn clkdiv(baudrate: u32) -> u32 {
    const MAX_DIV: u64 = 0xfff;
    let baudrate = baudrate as u64;
    let sclk_div = UART_CLOCK.div_ceil(MAX_DIV * baudrate);
    let div = (UART_CLOCK << 4) / (baudrate * sclk_div);
    ((div >> 4) | (div & 0xf) << 20) as u32
}

const CONF0_STOP_BITS: u32 = 0b11 << 4;

fn conf0_stop_bits(stop_bits: u8) -> u32 {
    match stop_bits {
        1 => 1 << 4,
        2 => 3 << 4,
        other => panic!("invalid stop bits: {other}"),
    }
}

/// Connection used to control QEMU
struct Qmp {
    stream: BufReader<UnixStream>,
}

impl Qmp {
    async fn new(stream: UnixStream) -> Self {
        let mut qmp = Self {
            stream: BufReader::new(stream),
        };
        qmp.receive().await; // Greeting
        qmp.execute("qmp_capabilities", None).await;
        qmp
    }

    async fn receive(&mut self) -> Value {
        let mut line = String::new();
        timeout(DEADLINE, self.stream.read_line(&mut line))
            .await
            .expect("QEMU did not respond")
            .expect("failed to read from QEMU");
        assert!(!line.is_empty(), "QEMU exited");
        serde_json::from_str(&line).expect("invalid message from QEMU")
    }

    async fn execute(&mut self, command: &str, arguments: Option<Value>) -> Value {
        let mut message = json!({ "execute": command });
        if let Some(arguments) = arguments {
            message["arguments"] = arguments;
        }
        self.stream
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("failed to write to QEMU");

        loop {
            let mut response = self.receive().await;
            if let Some(error) = response.get("error") {
                panic!("QEMU command {command} failed: {error}");
            }
            // Anything else is an event
            if let Some(value) = response.get_mut("return") {
                return value.take();
            }
        }
    }

    async fn monitor(&mut self, command: &str) -> String {
        let arguments = json!({ "command-line": command });
        let output = self.execute("human-monitor-command", Some(arguments)).await;
        output.as_str().unwrap().to_string()
    }

    async fn read_register(&mut self, addr: u32) -> u32 {
        // 0000000060010020: 0x0000001c
        let output = self.monitor(&format!("xp /1wx {addr:#x}")).await;
        output
            .trim()
            .rsplit_once("0x")
            .and_then(|(_, value)| u32::from_str_radix(value, 16).ok())
            .unwrap_or_else(|| panic!("failed to read register {addr:#x}: {output}"))
    }

    /// Forward a port of the host to the firmware.
    ///
    /// QEMU can choose a free port by itself, but the command that shows which
    /// one it chose (`info usernet`) crashes Espressif's QEMU 9.2.2.
    async fn forward_port(&mut self) -> u16 {
        let mut output = String::new();
        // Something else can take the port before QEMU does
        for _ in 0..10 {
            let port = free_port();
            output = self
                .monitor(&format!("hostfwd_add tcp:127.0.0.1:{port}-:{TCP_PORT}"))
                .await;
            if output.trim().is_empty() {
                return port;
            }
        }
        panic!("failed to forward a port to the firmware: {output}");
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn qemu_path() -> PathBuf {
    const NAME: &str = "qemu-system-xtensa";

    if let Some(path) = env_path("TCPUART_QEMU") {
        return path;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(qemu) = std::env::split_paths(&path)
        .map(|dir| dir.join(NAME))
        .find(|p| p.is_file())
    {
        return qemu;
    }

    // Where ESP-IDF installs it
    let tools = env_path("IDF_TOOLS_PATH")
        .or_else(|| Some(env_path("HOME")?.join(".espressif")))
        .map(|dir| dir.join("tools/qemu-xtensa"));
    tools
        .and_then(|dir| fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .filter_map(|version| Some(version.ok()?.path().join("qemu/bin").join(NAME)))
        .filter(|p| p.is_file())
        .max()
        .expect("QEMU not found, install it with `idf_tools.py install qemu-xtensa` or set TCPUART_QEMU")
}

fn flash_image() -> Vec<u8> {
    let dir = env_path("TCPUART_FIRMWARE")
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../server/build-qemu"));
    let args = fs::read_to_string(dir.join("flash_args")).unwrap_or_else(|e| {
        panic!(
            "firmware not found in {}: {e}. Build it as described in server/sdkconfig.defaults.qemu",
            dir.display()
        )
    });

    let mut image = vec![0xff; FLASH_SIZE];
    // The first line contains options, the others are "0x10000 server.bin"
    for line in args.lines().skip(1) {
        let (offset, file) = line.split_once(' ').expect("invalid flash_args");
        let offset = usize::from_str_radix(offset.trim_start_matches("0x"), 16)
            .expect("invalid offset in flash_args");
        let data = fs::read(dir.join(file)).expect("failed to read firmware");
        image[offset..offset + data.len()].copy_from_slice(&data);
    }
    image
}

/// Same as the default of `idf.py qemu`: everything is 0, except for the chip
/// revision (0.3)
fn efuse_image() -> Vec<u8> {
    let mut image = vec![0; EFUSE_SIZE];
    image[38] = 0x0c;
    image
}
