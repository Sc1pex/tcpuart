use async_pty::AsyncPty;
use common::{
    ctl::{DaemonRequest, DaemonRequestDecoder, DaemonResponse, DaemonResponseEncoder},
    msg::{DeviceControlRequest, DeviceControlResponse},
};
use connection::Connection;
use event::DaemonEvent;
use futures::{SinkExt, StreamExt};
use nix::{fcntl::OFlag, pty};
use state::State;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
};
use tokio_util::codec::{FramedRead, FramedWrite};
use tracing::{error, info, instrument};

mod async_pty;
mod connection;
mod event;
mod state;
mod tcp_bridge;

pub struct Daemon {
    listener: UnixListener,
    socket_path: PathBuf,
}

impl Daemon {
    /// Bind the control socket, replacing any existing file at `socket_path`.
    /// Must be called from within a tokio runtime.
    pub fn bind(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;

        Ok(Self {
            listener,
            socket_path,
        })
    }

    /// Handle requests until `shutdown` completes, then remove the control socket
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let mut state = State::default();
        let (event_tx, mut event_rx) = mpsc::channel(128);
        tokio::pin!(shutdown);

        info!(
            path = %self.socket_path.display(),
            "daemon started and listening for connections"
        );
        loop {
            tokio::select! {
                res = self.listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let event_tx = event_tx.clone();
                            tokio::spawn(async move { handle_stream(stream, event_tx).await });
                        }
                        Err(e) => error!(error = %e, "accept failed"),
                    }
                }
                Some(event) = event_rx.recv() => {
                    match event {
                        DaemonEvent::CliCommand(ctl_message, sender) => {
                            let resp = handle_daemon_request(&mut state, ctl_message, event_tx.clone()).await;
                            let _ = sender.send(resp);
                        }
                        DaemonEvent::ConnectionClosed(name) => {
                            info!(name, "connection closed, removing from state");
                            state.remove(&name);
                        }
                    }
                }
                _ = &mut shutdown => {
                    break;
                }
            }
        }

        info!(path = %self.socket_path.display(), "cleaning up socket");
        let _ = fs::remove_file(&self.socket_path);
    }
}

async fn handle_stream(stream: UnixStream, event_tx: mpsc::Sender<DaemonEvent>) {
    let (reader, writer) = stream.into_split();
    let mut reader = FramedRead::new(reader, DaemonRequestDecoder);
    let mut writer = FramedWrite::new(writer, DaemonResponseEncoder);

    while let Some(msg) = reader.next().await {
        match msg {
            Ok(msg) => {
                let (tx, rx) = oneshot::channel();
                if event_tx
                    .send(DaemonEvent::CliCommand(msg, tx))
                    .await
                    .is_err()
                {
                    // Main tasked closed
                    return;
                }
                let resp = match rx.await {
                    Ok(resp) => resp,
                    Err(_) => DaemonResponse::Error("Something went wrong".to_string()),
                };
                writer
                    .send(resp)
                    .await
                    .expect("Failed to send message to user");
            }
            Err(e) => {
                error!(error = %e, "failed to decode message from user");
                break;
            }
        }
    }
}

#[instrument(skip(state, event_tx))]
async fn handle_daemon_request(
    state: &mut State,
    msg: DaemonRequest,
    event_tx: mpsc::Sender<DaemonEvent>,
) -> DaemonResponse {
    match msg {
        DaemonRequest::Add { name, addr, port } => {
            if state.exists(&name) {
                return DaemonResponse::Error(format!(
                    "Connection with name '{name}' already exists"
                ));
            }

            let master = match pty::posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)
            {
                Ok(master) => master,
                Err(e) => {
                    error!(error = %e, "failed to open pty master");
                    return DaemonResponse::Error(format!(
                        "Failed to create pty. See daemon logs for details"
                    ));
                }
            };
            if let Err(e) = pty::grantpt(&master) {
                error!(error = %e, "failed to grant pty");
                return DaemonResponse::Error(format!(
                    "Failed to grant pty. See daemon logs for details"
                ));
            }
            if let Err(e) = pty::unlockpt(&master) {
                error!(error = %e, "failed to unlock pty");
                return DaemonResponse::Error(format!(
                    "Failed to unlock pty. See daemon logs for details"
                ));
            }

            let slave_name = match unsafe { pty::ptsname(&master) } {
                Ok(name) => name,
                Err(e) => {
                    error!(error = %e, "failed to get pts name");
                    return DaemonResponse::Error(format!(
                        "Failed to get pts name. See daemon logs for details"
                    ));
                }
            };

            let master = match AsyncPty::new(master) {
                Ok(master) => master,
                Err(e) => {
                    error!(error = %e, "failed to create AsyncPty");
                    return DaemonResponse::Error(
                        "Failed to create AsyncPty. See daemon logs for details".to_string(),
                    );
                }
            };

            let conn = Connection::build_and_spawn(
                name.clone(),
                addr,
                port,
                master,
                slave_name.clone(),
                event_tx,
            );
            state.add(conn);
            DaemonResponse::AddOk(slave_name)
        }
        DaemonRequest::Remove { name } => {
            if state.remove(&name) {
                DaemonResponse::RemoveOk
            } else {
                DaemonResponse::Error(format!("No connection found with name: {name}"))
            }
        }
        DaemonRequest::List => DaemonResponse::List(state.list().await),
        DaemonRequest::Reset { name } => {
            match state
                .send_hardware_ctl(&name, DeviceControlRequest::Reset)
                .await
            {
                Some(res) => match res {
                    Ok(resp) => match resp {
                        DeviceControlResponse::Ok => DaemonResponse::ResetOk,
                        DeviceControlResponse::NotSupported => DaemonResponse::Error(format!(
                            "Connection '{name}' does not support reset command"
                        )),
                    },
                    Err(_) => DaemonResponse::Error(format!(
                        "Connection '{name}' is currently unavailable (offline or busy)"
                    )),
                },
                None => DaemonResponse::Error(format!("No connection found with name: {name}")),
            }
        }
    }
}
