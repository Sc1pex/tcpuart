//! The two ends that data goes through: the pty and the device

use crate::{DEADLINE, UartConfig};
use nix::sys::termios::{self, BaudRate, ControlFlags, SetArg};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    ops::Deref,
    os::{fd::AsFd, unix::fs::OpenOptionsExt},
    path::Path,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::{
    io::{
        AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf,
        unix::AsyncFd,
    },
    sync::Mutex,
    time::timeout,
};

trait Stream: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> Stream for T {}
type BoxStream = Pin<Box<dyn Stream>>;

/// One end of the serial connection. Can be read and written at the same time.
///
/// Reads and writes panic if they make no progress for `DEADLINE`. Canceling a
/// read does not lose data.
pub struct Port {
    name: &'static str,
    reader: Mutex<Reader>,
    writer: Mutex<WriteHalf<BoxStream>>,
}

struct Reader {
    stream: ReadHalf<BoxStream>,
    /// Received, but not returned yet
    buf: Vec<u8>,
}

impl Port {
    pub(crate) fn new(
        name: &'static str,
        stream: impl AsyncRead + AsyncWrite + Send + 'static,
    ) -> Self {
        let (reader, writer) = tokio::io::split(Box::pin(stream) as BoxStream);
        Self {
            name,
            reader: Mutex::new(Reader {
                stream: reader,
                buf: Vec::new(),
            }),
            writer: Mutex::new(writer),
        }
    }

    pub async fn write(&self, mut data: &[u8]) {
        let mut writer = self.writer.lock().await;
        while !data.is_empty() {
            let n = timeout(DEADLINE, writer.write(data))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "{}: write blocked for {DEADLINE:?}, {} bytes left",
                        self.name,
                        data.len()
                    )
                })
                .unwrap_or_else(|e| panic!("{}: write failed: {e}", self.name));
            data = &data[n..];
        }
    }

    pub async fn read_exact(&self, len: usize) -> Vec<u8> {
        let mut reader = self.reader.lock().await;
        while reader.buf.len() < len {
            self.fill(&mut reader, &format!("{len} bytes")).await;
        }
        reader.buf.drain(..len).collect()
    }

    /// Returns everything before `marker`, and discards `marker`
    pub async fn read_until(&self, marker: &[u8]) -> Vec<u8> {
        let mut reader = self.reader.lock().await;
        loop {
            let found = reader.buf.windows(marker.len()).position(|w| w == marker);
            if let Some(pos) = found {
                let mut data: Vec<u8> = reader.buf.drain(..pos + marker.len()).collect();
                data.truncate(pos);
                return data;
            }
            let expected = format!("{:?}", String::from_utf8_lossy(marker));
            self.fill(&mut reader, &expected).await;
        }
    }

    async fn fill(&self, reader: &mut Reader, expected: &str) {
        let Reader { stream, buf } = reader;
        let received = buf.len();
        let n = timeout(DEADLINE, stream.read_buf(buf))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{}: expected {expected}, received {received} bytes and then nothing for {DEADLINE:?}",
                    self.name
                )
            })
            .unwrap_or_else(|e| panic!("{}: read failed: {e}", self.name));
        assert!(n > 0, "{}: closed while expecting {expected}", self.name);
    }
}

/// Send `len` random bytes and check that exactly the same bytes are received
pub async fn transfer(from: &Port, to: &Port, len: usize) {
    let mut data = vec![0; len];
    fastrand::fill(&mut data);

    let ((), received) = tokio::join!(from.write(&data), to.read_exact(len));
    if let Some(pos) = data.iter().zip(&received).position(|(a, b)| a != b) {
        panic!(
            "{} -> {}: wrong data at byte {pos} of {len}",
            from.name, to.name
        );
    }
}

/// The application side of a pty created by the daemon
pub struct Pty {
    port: Port,
    file: File,
}

impl Pty {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(nix::libc::O_NOCTTY | nix::libc::O_NONBLOCK)
            .open(path)?;

        let mut tio = termios::tcgetattr(&file)?;
        termios::cfmakeraw(&mut tio);
        termios::tcsetattr(&file, SetArg::TCSANOW, &tio)?;

        let pty = Self {
            port: Port::new("pty", PtyStream(AsyncFd::new(file.try_clone()?)?)),
            file,
        };
        // Same as the default of the firmware
        pty.configure(UartConfig {
            baudrate: 115200,
            stop_bits: 1,
        });
        Ok(pty)
    }

    pub fn configure(&self, config: UartConfig) {
        let baudrate = match config.baudrate {
            50 => BaudRate::B50,
            9600 => BaudRate::B9600,
            19200 => BaudRate::B19200,
            57600 => BaudRate::B57600,
            115200 => BaudRate::B115200,
            230400 => BaudRate::B230400,
            921600 => BaudRate::B921600,
            other => panic!("baudrate {other} is not supported by the simulator"),
        };

        let mut tio = termios::tcgetattr(self.file.as_fd()).unwrap();
        termios::cfsetspeed(&mut tio, baudrate).unwrap();
        tio.control_flags
            .set(ControlFlags::CSTOPB, config.stop_bits == 2);
        termios::tcsetattr(self.file.as_fd(), SetArg::TCSANOW, &tio).unwrap();
    }
}

impl Deref for Pty {
    type Target = Port;

    fn deref(&self) -> &Port {
        &self.port
    }
}

struct PtyStream(AsyncFd<File>);

impl AsyncRead for PtyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut guard = ready!(self.0.poll_read_ready(cx))?;
            let unfilled = buf.initialize_unfilled();
            if let Ok(res) = guard.try_io(|file| file.get_ref().read(unfilled)) {
                return Poll::Ready(res.map(|n| buf.advance(n)));
            }
        }
    }
}

impl AsyncWrite for PtyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = ready!(self.0.poll_write_ready(cx))?;
            if let Ok(res) = guard.try_io(|file| file.get_ref().write(data)) {
                return Poll::Ready(res);
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
