//! Runs the daemon against the real firmware, with a network that can fail in
//! between:
//!
//! ```text
//! pty <-> daemon <-> net <-> esp (QEMU) <-> device
//! ```
//!
//! The firmware has to be built first, see `server/sdkconfig.defaults.qemu`. Then
//! run the tests with `cargo test -p sim --features qemu`.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;

pub mod daemon;
pub mod esp;
pub mod net;
pub mod port;

pub use daemon::Daemon;
pub use esp::Esp;
pub use net::{Conn, Net};
pub use port::{Port, Pty, transfer};

/// How long to wait for anything that should happen
pub const DEADLINE: Duration = Duration::from_secs(10);

/// Name of the connection added to the daemon
pub const CONN_NAME: &str = "esp";

pub struct Sim {
    /// The side of the application
    pub pty: Pty,
    pub daemon: Daemon,
    pub net: Net,
    pub esp: Esp,
    /// The device attached to the UART of the ESP
    pub device: Port,

    // Dropped last, everything else uses files from it
    _dir: Dir,
}

impl Sim {
    /// Start the firmware and the daemon. The daemon tries to connect, but the
    /// ESP has no client until `net.accept()` is called.
    pub async fn start() -> Self {
        let dir = Dir::new();
        let (esp, device) = Esp::start(dir.path()).await;
        let net = Net::new(esp.addr()).expect("failed to start the proxy");
        let daemon = Daemon::start(dir.path()).await;
        let pty_path = daemon
            .add(CONN_NAME, net.addr())
            .await
            .expect("failed to add the connection");
        let pty = Pty::open(Path::new(&pty_path)).expect("failed to open the pty");

        Self {
            pty,
            daemon,
            net,
            esp,
            device,
            _dir: dir,
        }
    }
}

/// Serial port settings. Linux forces ptys to use 8 data bits and no parity, so
/// those never reach the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UartConfig {
    pub baudrate: u32,
    pub stop_bits: u8,
}

/// A temporary directory that is kept if the test fails
struct Dir(TempDir);

impl Dir {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("tcpuart-sim-")
            .tempdir()
            .expect("failed to create a temporary directory");
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.disable_cleanup(true);
            eprintln!("esp logs kept in {}", self.path().display());
        }
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}
