#![cfg(feature = "qemu")]

use sim::{CONN_NAME, Port, Sim, UartConfig, transfer};
use std::time::{Duration, Instant};
use tokio::{join, time::timeout};

async fn assert_silent(port: &Port) {
    let res = timeout(Duration::from_millis(300), port.read_exact(1)).await;
    assert!(res.is_err(), "received unexpected data");
}

#[tokio::test]
async fn transfers_both_directions() {
    let sim = Sim::start().await;
    sim.net.accept().await;

    join!(
        transfer(&sim.pty, &sim.device, 20_000),
        transfer(&sim.device, &sim.pty, 20_000),
    );
}

#[tokio::test]
async fn pty_settings_are_applied_to_uart() {
    let sim = Sim::start().await;
    sim.net.accept().await;

    for (baudrate, stop_bits) in [(9600, 1), (57600, 2), (230400, 1)] {
        let config = UartConfig {
            baudrate,
            stop_bits,
        };
        sim.pty.configure(config);
        sim.esp.wait_uart_config(config).await;
    }
}

#[tokio::test]
async fn device_can_be_reset() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    assert_eq!(sim.daemon.reset(CONN_NAME).await, Ok(()));
}

#[tokio::test]
async fn output_before_connect_is_delivered() {
    let sim = Sim::start().await;
    sim.device.write(b"boot log").await;

    sim.net.accept().await;
    assert_eq!(sim.pty.read_exact(8).await, b"boot log");
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn recovers_from_connection_reset() {
    let sim = Sim::start().await;
    let mut conn = sim.net.accept().await;

    for _ in 0..3 {
        transfer(&sim.pty, &sim.device, 1000).await;
        transfer(&sim.device, &sim.pty, 1000).await;

        conn.daemon.reset();
        conn.esp.reset();
        conn = sim.net.accept().await;
    }
    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn recovers_from_reset_mid_transfer() {
    let sim = Sim::start().await;
    let conn = sim.net.accept().await;

    // Slow enough to still be in transit after the first byte arrives
    sim.net.to_esp.bandwidth(Some(5_000));
    sim.pty.write(&[b'x'; 5000]).await;
    sim.device.read_exact(1).await;
    conn.daemon.reset();
    conn.esp.reset();
    sim.net.to_esp.bandwidth(None);

    sim.net.accept().await;
    sim.pty.write(b"END").await;
    let before = sim.device.read_until(b"END").await;
    assert!(before.len() < 4999, "nothing was lost");
    assert!(before.iter().all(|&b| b == b'x'));

    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn reconnects_after_being_refused() {
    let mut sim = Sim::start().await;
    let conn = sim.net.accept().await;

    sim.net.refuse(true);
    conn.daemon.reset();
    conn.esp.reset();
    // Enough for a few attempts
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!sim.daemon.list().await[0].connected);

    sim.net.refuse(false);
    sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn works_on_slow_network() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    for direction in [&sim.net.to_esp, &sim.net.to_daemon] {
        direction.latency(Duration::from_millis(300));
        direction.bandwidth(Some(2_000));
    }

    let start = Instant::now();
    join!(
        transfer(&sim.pty, &sim.device, 4_000),
        transfer(&sim.device, &sim.pty, 4_000),
    );
    assert!(start.elapsed() > Duration::from_secs(2), "not slowed down");
}

#[tokio::test]
async fn data_survives_network_outage() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    sim.net.to_esp.pause();
    sim.net.to_daemon.pause();

    let outage = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        // The daemon has to stay responsive
        assert_eq!(sim.daemon.list().await.len(), 1);
        sim.net.to_esp.resume();
        sim.net.to_daemon.resume();
    };
    join!(
        transfer(&sim.pty, &sim.device, 20_000),
        transfer(&sim.device, &sim.pty, 20_000),
        outage,
    );
}

#[tokio::test]
async fn data_survives_frozen_esp() {
    let sim = Sim::start().await;
    sim.net.accept().await;

    sim.esp.freeze().await;
    sim.pty.write(b"frozen").await;
    assert_silent(&sim.device).await;

    sim.esp.unfreeze().await;
    assert_eq!(sim.device.read_exact(6).await, b"frozen");
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
#[ignore = "the daemon doesn't notice that the ESP rebooted while the connection was idle"]
async fn reconnects_to_rebooted_esp() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;

    // If the ESP reboots before acknowledging everything, the retransmission is
    // answered with a reset, which the daemon notices
    tokio::time::sleep(Duration::from_secs(1)).await;
    sim.esp.reboot().await;

    sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}
