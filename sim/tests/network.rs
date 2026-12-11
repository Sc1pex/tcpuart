#![cfg(feature = "qemu")]

use sim::{CONN_NAME, Port, Sim, UartConfig, transfer};
use std::{
    future::pending,
    time::{Duration, Instant},
};
use tokio::{
    join, select,
    time::{sleep, timeout},
};

async fn assert_silent(port: &Port) {
    let res = timeout(Duration::from_millis(300), port.read_exact(1)).await;
    assert!(res.is_err(), "received unexpected data");
}

/// Write until canceled
async fn flood(port: &Port) {
    loop {
        port.write(&[b'x'; 256]).await;
    }
}

/// Read until canceled
async fn discard(port: &Port) {
    loop {
        port.read_exact(100).await;
    }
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
    sleep(Duration::from_secs(1)).await;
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
        sleep(Duration::from_secs(3)).await;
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
async fn reconnects_to_rebooted_esp() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;

    // If the ESP reboots before acknowledging everything, the retransmission is
    // answered with a reset, which the daemon notices
    sleep(Duration::from_secs(1)).await;
    sim.esp.reboot().await;

    sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn survives_many_reconnects() {
    let sim = Sim::start().await;
    let mut conn = sim.net.accept().await;

    // lwIP allows 10 sockets by default
    for _ in 0..15 {
        transfer(&sim.pty, &sim.device, 100).await;
        conn.daemon.reset();
        conn.esp.reset();
        conn = sim.net.accept().await;
    }
    transfer(&sim.pty, &sim.device, 100).await;
}

#[tokio::test]
async fn new_client_replaces_vanished_one() {
    let sim = Sim::start().await;
    let conn = sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;

    // The ESP is not notified
    conn.daemon.reset();

    sim.net.accept().await;
    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn uart_settings_survive_esp_reboot() {
    let sim = Sim::start().await;
    let conn = sim.net.accept().await;
    let config = UartConfig {
        baudrate: 9600,
        stop_bits: 2,
    };
    sim.pty.configure(config);
    sim.esp.wait_uart_config(config).await;

    sim.esp.reboot().await;
    // Noticing the reboot is tested by reconnects_to_rebooted_esp
    conn.daemon.reset();

    sim.net.accept().await;
    sim.esp.wait_uart_config(config).await;
}

#[tokio::test]
async fn survives_unsupported_baudrate() {
    let sim = Sim::start().await;
    sim.net.accept().await;

    sim.pty.configure(UartConfig {
        baudrate: 50,
        stop_bits: 1,
    });
    transfer(&sim.pty, &sim.device, 1000).await;
    transfer(&sim.device, &sim.pty, 1000).await;
}

#[tokio::test]
async fn reset_fails_if_esp_does_not_respond() {
    let sim = Sim::start().await;
    sim.net.accept().await;

    sim.net.to_esp.pause();
    assert!(sim.daemon.reset(CONN_NAME).await.is_err());
}

#[tokio::test]
async fn daemon_responds_while_reset_is_pending() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    sim.net.to_esp.pause();

    let reset = async {
        let _ = sim.daemon.reset(CONN_NAME).await;
        pending().await
    };
    let list = async {
        // Let the reset start first
        sleep(Duration::from_millis(200)).await;
        timeout(Duration::from_secs(2), sim.daemon.list())
            .await
            .expect("daemon is blocked by the reset");
    };
    select! {
        () = reset => {}
        () = list => {}
    }
}

#[tokio::test]
async fn daemon_responds_while_pty_is_not_read() {
    let sim = Sim::start().await;
    sim.net.accept().await;

    let list = async {
        // Takes a few seconds to fill the buffer
        for _ in 0..50 {
            sleep(Duration::from_millis(100)).await;
            timeout(Duration::from_secs(2), sim.daemon.list())
                .await
                .expect("daemon is blocked by the pty");
        }
    };
    select! {
        () = flood(&sim.device) => {}
        () = list => {}
    }
}

#[tokio::test]
async fn reset_works_during_heavy_traffic() {
    let sim = Sim::start().await;
    sim.net.accept().await;
    // Fast enough to fill the queue before the reset ends
    let config = UartConfig {
        baudrate: 921600,
        stop_bits: 1,
    };
    sim.pty.configure(config);
    sim.esp.wait_uart_config(config).await;

    let traffic = async {
        // The UART task doesn't take messages during the reset, so first block the
        // TCP task by filling the queue between them, then fill the other queue
        sleep(Duration::from_millis(100)).await;
        sim.pty.write(&[b'x'; 10_000]).await;
        sleep(Duration::from_millis(100)).await;
        flood(&sim.device).await
    };
    let reset = timeout(Duration::from_secs(5), sim.daemon.reset(CONN_NAME));
    select! {
        res = reset => assert_eq!(res.expect("no response to the reset"), Ok(())),
        () = traffic => {}
        () = discard(&sim.pty) => {}
        () = discard(&sim.device) => {}
    }
}
