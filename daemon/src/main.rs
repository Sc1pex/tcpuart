use clap::Parser;
use tcpuart_daemon::Daemon;
use tokio::signal;
use tracing_subscriber::{EnvFilter, fmt};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to the unix socket
    #[arg(
        short,
        long,
        env = "TCPUART_SOCKET",
        default_value = "/tmp/tcpuart.sock"
    )]
    socket: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    fmt().with_env_filter(EnvFilter::from_default_env()).init();

    let args = Args::parse();
    let daemon = Daemon::bind(args.socket).expect("Failed to bind to socket");
    daemon
        .run(async {
            let _ = signal::ctrl_c().await;
        })
        .await;
}
