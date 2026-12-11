use crate::DEADLINE;
use common::ctl::{
    ConnectionInfo, DaemonRequest, DaemonRequestEncoder, DaemonResponse, DaemonResponseDecoder,
};
use futures::{SinkExt, StreamExt};
use std::{
    future::pending,
    net::SocketAddr,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};
use tokio::{net::UnixStream, runtime, select, sync::oneshot, time::timeout};
use tokio_util::codec::{FramedRead, FramedWrite};
use tracing_subscriber::{EnvFilter, fmt};

/// The daemon, running on its own thread
pub struct Daemon {
    socket_path: PathBuf,
    kill: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Daemon {
    pub async fn start(dir: &Path) -> Self {
        // Fails if another test already did it
        let _ = fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .with_test_writer()
            .try_init();

        let socket_path = dir.join("daemon.sock");
        let path = socket_path.clone();
        let (kill_tx, kill_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();

        let thread = thread::spawn(move || {
            let runtime = runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let daemon = tcpuart_daemon::Daemon::bind(path).expect("failed to start daemon");
                let _ = ready_tx.send(());
                // Not using the shutdown of the daemon, so it can be stopped even
                // if it is stuck handling a request
                select! {
                    _ = daemon.run(pending()) => {}
                    _ = kill_rx => {}
                }
            });
        });
        ready_rx.await.expect("failed to start daemon");

        Self {
            socket_path,
            kill: Some(kill_tx),
            thread: Some(thread),
        }
    }

    /// Returns the path of the pty
    pub async fn add(&self, name: &str, addr: SocketAddr) -> Result<String, String> {
        let SocketAddr::V4(addr) = addr else {
            panic!("the daemon only supports IPv4");
        };
        let req = DaemonRequest::Add {
            name: name.to_string(),
            addr: (*addr.ip()).into(),
            port: addr.port(),
        };
        match self.request(req).await {
            DaemonResponse::AddOk(path) => Ok(path),
            resp => Err(error(resp)),
        }
    }

    pub async fn remove(&self, name: &str) -> Result<(), String> {
        let name = name.to_string();
        match self.request(DaemonRequest::Remove { name }).await {
            DaemonResponse::RemoveOk => Ok(()),
            resp => Err(error(resp)),
        }
    }

    pub async fn list(&self) -> Vec<ConnectionInfo> {
        match self.request(DaemonRequest::List).await {
            DaemonResponse::List(list) => list,
            resp => panic!("list failed: {}", error(resp)),
        }
    }

    /// Reset the device attached to the ESP
    pub async fn reset(&self, name: &str) -> Result<(), String> {
        let name = name.to_string();
        match self.request(DaemonRequest::Reset { name }).await {
            DaemonResponse::ResetOk => Ok(()),
            resp => Err(error(resp)),
        }
    }

    async fn request(&self, req: DaemonRequest) -> DaemonResponse {
        let description = format!("{req:?}");
        let exchange = async {
            let stream = UnixStream::connect(&self.socket_path)
                .await
                .expect("failed to connect to the daemon");
            let (reader, writer) = stream.into_split();
            let mut writer = FramedWrite::new(writer, DaemonRequestEncoder);
            let mut reader = FramedRead::new(reader, DaemonResponseDecoder);

            writer.send(req).await.expect("failed to send request");
            reader
                .next()
                .await
                .expect("daemon closed the connection")
                .expect("invalid response")
        };
        timeout(DEADLINE, exchange).await.unwrap_or_else(|_| {
            panic!("daemon did not respond to {description} within {DEADLINE:?}")
        })
    }
}

fn error(resp: DaemonResponse) -> String {
    match resp {
        DaemonResponse::Error(e) => e,
        resp => panic!("unexpected response of type {}", resp.msg_type()),
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // An error means that the daemon panicked
        let _ = self.kill.take().unwrap().send(());
        let res = self.thread.take().unwrap().join();
        if res.is_err() && !thread::panicking() {
            panic!("daemon panicked");
        }
    }
}
