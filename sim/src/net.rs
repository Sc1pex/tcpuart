//! TCP proxy between the daemon and the ESP

use crate::DEADLINE;
use std::{future::pending, io, net::SocketAddr, pin::pin, sync::Mutex, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpSocket, TcpStream,
        tcp::{ReadHalf, WriteHalf},
    },
    select,
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

const CHUNK_SIZE: usize = 256;
/// How many chunks can be in transit in each direction
const MAX_CHUNKS: usize = 1024;

/// The network between the daemon and the ESP.
///
/// The settings of a direction apply to all connections, including open ones.
pub struct Net {
    pub to_esp: Direction,
    pub to_daemon: Direction,

    addr: SocketAddr,
    esp_addr: SocketAddr,
    /// `None` while refusing connections
    listener: Option<TcpListener>,
    /// Bound but not listening, keeps the port reserved while refusing connections
    reserved: Option<TcpSocket>,
    relays: Mutex<JoinSet<()>>,
}

impl Net {
    pub fn new(esp_addr: SocketAddr) -> io::Result<Self> {
        let socket = bind(([127, 0, 0, 1], 0).into())?;

        Ok(Self {
            to_esp: Direction::default(),
            to_daemon: Direction::default(),
            addr: socket.local_addr()?,
            esp_addr,
            listener: Some(socket.listen(16)?),
            reserved: None,
            relays: Mutex::default(),
        })
    }

    /// The address the daemon has to connect to
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Wait for the daemon to connect, and connect it to the ESP.
    ///
    /// QEMU accepts connections before the firmware does, so this does not mean
    /// that the firmware is handling the connection.
    pub async fn accept(&self) -> Conn {
        let listener = self
            .listener
            .as_ref()
            .expect("accept called while refusing connections");

        let (daemon, _) = timeout(DEADLINE, listener.accept())
            .await
            .unwrap_or_else(|_| panic!("daemon did not connect within {DEADLINE:?}"))
            .expect("failed to accept the daemon");
        let esp = TcpStream::connect(self.esp_addr)
            .await
            .expect("failed to connect to the esp");
        daemon.set_nodelay(true).unwrap();
        esp.set_nodelay(true).unwrap();

        let (daemon_end, daemon_cmd) = End::new();
        let (esp_end, esp_cmd) = End::new();
        self.relays.lock().unwrap().spawn(relay(
            (daemon, daemon_cmd),
            (esp, esp_cmd),
            self.to_esp.0.subscribe(),
            self.to_daemon.0.subscribe(),
        ));

        Conn {
            daemon: daemon_end,
            esp: esp_end,
        }
    }

    /// Start or stop refusing new connections. Connections that were not yet
    /// accepted are reset
    pub fn refuse(&mut self, refuse: bool) {
        if refuse {
            // The listener has to be closed before the port can be bound again
            self.listener = None;
            self.reserved.get_or_insert_with(|| {
                bind(self.addr).expect("failed to bind the proxy port again")
            });
        } else if let Some(socket) = self.reserved.take() {
            self.listener = Some(socket.listen(16).expect("failed to listen again"));
        }
    }
}

fn bind(addr: SocketAddr) -> io::Result<TcpSocket> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    Ok(socket)
}

#[derive(Clone, Copy, Default)]
struct Settings {
    latency: Duration,
    bandwidth: Option<u32>,
    paused: bool,
}

/// Network conditions in one direction
#[derive(Default)]
pub struct Direction(watch::Sender<Settings>);

impl Direction {
    pub fn latency(&self, latency: Duration) {
        self.0.send_modify(|s| s.latency = latency);
    }

    /// Limit the bandwidth, in bytes per second
    pub fn bandwidth(&self, bandwidth: Option<u32>) {
        self.0.send_modify(|s| s.bandwidth = bandwidth);
    }

    /// Stop delivering anything, including closed connections
    pub fn pause(&self) {
        self.0.send_modify(|s| s.paused = true);
    }

    pub fn resume(&self) {
        self.0.send_modify(|s| s.paused = false);
    }
}

/// A connection between the daemon and the ESP. Dropping it does not close the
/// connection.
///
/// Closing or resetting one end stops the traffic, but the other end stays open
/// and is not notified.
pub struct Conn {
    pub daemon: End,
    pub esp: End,
}

pub struct End(oneshot::Sender<EndCommand>);

enum EndCommand {
    Close,
    Reset,
}

impl End {
    fn new() -> (Self, oneshot::Receiver<EndCommand>) {
        let (tx, rx) = oneshot::channel();
        (Self(tx), rx)
    }

    /// Close this end normally (FIN)
    pub fn close(self) {
        // An error means the connection is already closed
        let _ = self.0.send(EndCommand::Close);
    }

    /// Close this end abruptly (RST)
    pub fn reset(self) {
        let _ = self.0.send(EndCommand::Reset);
    }
}

/// Never completes if the `End` is dropped
async fn wait_command(rx: oneshot::Receiver<EndCommand>) -> EndCommand {
    match rx.await {
        Ok(cmd) => cmd,
        Err(_) => pending().await,
    }
}

async fn run_command(mut stream: TcpStream, cmd: EndCommand) {
    match cmd {
        EndCommand::Reset => reset(stream),
        EndCommand::Close => {
            let _ = stream.shutdown().await;
            // Closing a socket with unread data sends a RST
            let mut buf = [0; CHUNK_SIZE];
            while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
        }
    }
}

fn reset(stream: TcpStream) {
    let _ = stream.set_zero_linger();
}

async fn relay(
    (mut daemon, daemon_cmd): (TcpStream, oneshot::Receiver<EndCommand>),
    (mut esp, esp_cmd): (TcpStream, oneshot::Receiver<EndCommand>),
    to_esp: watch::Receiver<Settings>,
    to_daemon: watch::Receiver<Settings>,
) {
    enum Stopped {
        Daemon(EndCommand),
        Esp(EndCommand),
        Pipes(Result<((), ()), ConnectionReset>),
    }

    let mut daemon_cmd = pin!(wait_command(daemon_cmd));
    let mut esp_cmd = pin!(wait_command(esp_cmd));

    let stopped = {
        let (daemon_read, daemon_write) = daemon.split();
        let (esp_read, esp_write) = esp.split();
        select! {
            cmd = &mut daemon_cmd => Stopped::Daemon(cmd),
            cmd = &mut esp_cmd => Stopped::Esp(cmd),
            res = async {
                tokio::try_join!(
                    pipe(daemon_read, esp_write, to_esp),
                    pipe(esp_read, daemon_write, to_daemon),
                )
            } => Stopped::Pipes(res),
        }
    };

    match stopped {
        Stopped::Daemon(cmd) => {
            tokio::join!(run_command(daemon, cmd), async {
                let cmd = esp_cmd.await;
                run_command(esp, cmd).await
            });
        }
        Stopped::Esp(cmd) => {
            tokio::join!(run_command(esp, cmd), async {
                let cmd = daemon_cmd.await;
                run_command(daemon, cmd).await
            });
        }
        Stopped::Pipes(Ok(_)) => {}
        Stopped::Pipes(Err(ConnectionReset)) => {
            reset(daemon);
            reset(esp);
        }
    }
}

struct ConnectionReset;

enum Packet {
    Data(Vec<u8>),
    Fin,
    Rst,
}

/// Forward everything from `from` to `to`, until `from` is closed
async fn pipe(
    mut from: ReadHalf<'_>,
    mut to: WriteHalf<'_>,
    mut settings: watch::Receiver<Settings>,
) -> Result<(), ConnectionReset> {
    let (tx, mut rx) = mpsc::channel(MAX_CHUNKS);

    let receive = async move {
        let mut buf = [0; CHUNK_SIZE];
        loop {
            let packet = match from.read(&mut buf).await {
                Ok(0) => Packet::Fin,
                Ok(n) => Packet::Data(buf[..n].to_vec()),
                Err(_) => Packet::Rst,
            };
            let last = !matches!(packet, Packet::Data(_));
            if tx.send((Instant::now(), packet)).await.is_err() || last {
                // The packets still in transit have to be delivered
                return pending().await;
            }
        }
    };

    let deliver = async move {
        while let Some((sent_at, packet)) = rx.recv().await {
            let latency = settings.borrow().latency;
            sleep_until(sent_at + latency).await;
            let current = match settings.wait_for(|s| !s.paused).await {
                Ok(settings) => *settings,
                // The network was dropped
                Err(_) => return Err(ConnectionReset),
            };

            match packet {
                Packet::Data(data) => {
                    to.write_all(&data).await.map_err(|_| ConnectionReset)?;
                    if let Some(bandwidth) = current.bandwidth {
                        sleep(Duration::from_secs_f64(
                            data.len() as f64 / bandwidth as f64,
                        ))
                        .await;
                    }
                }
                Packet::Fin => {
                    let _ = to.shutdown().await;
                    return Ok(());
                }
                Packet::Rst => return Err(ConnectionReset),
            }
        }
        Ok(())
    };

    select! {
        res = deliver => res,
        () = receive => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the sockets of the daemon and of the ESP
    async fn connect() -> (Net, Conn, TcpStream, TcpStream) {
        let esp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let net = Net::new(esp.local_addr().unwrap()).unwrap();
        let daemon = TcpStream::connect(net.addr()).await.unwrap();
        let conn = net.accept().await;
        let (esp, _) = esp.accept().await.unwrap();
        (net, conn, daemon, esp)
    }

    async fn read(stream: &mut TcpStream, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        timeout(DEADLINE, stream.read_exact(&mut buf))
            .await
            .expect("nothing received")
            .unwrap();
        buf
    }

    async fn is_silent(stream: &mut TcpStream) -> bool {
        timeout(Duration::from_millis(100), stream.read(&mut [0; 1]))
            .await
            .is_err()
    }

    async fn is_closed(stream: &mut TcpStream) -> bool {
        let res = timeout(DEADLINE, stream.read(&mut [0; 1])).await;
        matches!(res.expect("still open"), Ok(0))
    }

    async fn is_reset(stream: &mut TcpStream) -> bool {
        let res = timeout(DEADLINE, stream.read(&mut [0; 1])).await;
        matches!(res.expect("still open"), Err(e) if e.kind() == io::ErrorKind::ConnectionReset)
    }

    #[tokio::test]
    async fn forwards_both_directions() {
        let (_net, _, mut daemon, mut esp) = connect().await;
        daemon.write_all(b"to esp").await.unwrap();
        assert_eq!(read(&mut esp, 6).await, b"to esp");
        esp.write_all(b"to daemon").await.unwrap();
        assert_eq!(read(&mut daemon, 9).await, b"to daemon");
    }

    #[tokio::test]
    async fn latency_delays_one_direction() {
        let (net, _conn, mut daemon, mut esp) = connect().await;
        net.to_esp.latency(Duration::from_millis(300));

        let start = Instant::now();
        esp.write_all(b"a").await.unwrap();
        read(&mut daemon, 1).await;
        assert!(start.elapsed() < Duration::from_millis(300));

        let start = Instant::now();
        daemon.write_all(b"a").await.unwrap();
        read(&mut esp, 1).await;
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[tokio::test]
    async fn bandwidth_is_limited() {
        let (net, _conn, mut daemon, mut esp) = connect().await;
        net.to_esp.bandwidth(Some(10_000));

        let start = Instant::now();
        daemon.write_all(&[0; 5_000]).await.unwrap();
        read(&mut esp, 5_000).await;
        // The last chunk is not waited for
        assert!(start.elapsed() >= Duration::from_millis(450));
    }

    #[tokio::test]
    async fn pause_holds_data_and_close() {
        let (net, _conn, mut daemon, mut esp) = connect().await;
        net.to_esp.pause();
        daemon.write_all(b"held").await.unwrap();
        drop(daemon);
        assert!(is_silent(&mut esp).await);

        net.to_esp.resume();
        assert_eq!(read(&mut esp, 4).await, b"held");
        assert!(is_closed(&mut esp).await);
    }

    #[tokio::test]
    async fn ends_are_independent() {
        let (_net, conn, mut daemon, mut esp) = connect().await;
        conn.daemon.reset();
        assert!(is_reset(&mut daemon).await);
        assert!(is_silent(&mut esp).await);

        conn.esp.close();
        assert!(is_closed(&mut esp).await);
    }

    #[tokio::test]
    async fn dropping_conn_keeps_it_open() {
        let (_net, conn, mut daemon, mut esp) = connect().await;
        drop(conn);
        daemon.write_all(b"a").await.unwrap();
        assert_eq!(read(&mut esp, 1).await, b"a");
    }

    #[tokio::test]
    async fn reset_is_forwarded() {
        let (_net, _conn, daemon, mut esp) = connect().await;
        reset(daemon);
        assert!(is_reset(&mut esp).await);
    }

    #[tokio::test]
    async fn refuses_connections() {
        let esp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut net = Net::new(esp.local_addr().unwrap()).unwrap();

        net.refuse(true);
        let err = TcpStream::connect(net.addr()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);

        net.refuse(false);
        let _daemon = TcpStream::connect(net.addr()).await.unwrap();
        net.accept().await;
    }
}
