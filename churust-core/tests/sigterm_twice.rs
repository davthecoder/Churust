//! A second SIGTERM ends a server whose drain is stuck.
//!
//! The test runs itself again as the server, because the signal ends a process.

#![cfg(unix)]

use churust_core::{Call, Churust};
use std::io::Write;
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

const PORT_VAR: &str = "CHURUST_TEST_STUCK_PORT";

fn serve_forever(port: u16) {
    Churust::server()
        .host("127.0.0.1")
        .port(port)
        .shutdown_timeout_ms(0)
        .request_timeout_ms(0)
        .routing(|r| {
            r.get("/stuck", |_c: Call| async {
                std::future::pending::<()>().await;
                "never"
            });
        })
        .build()
        .run_sharded(2)
        .unwrap();
}

#[test]
fn a_second_sigterm_ends_a_stuck_drain() {
    if let Ok(port) = std::env::var(PORT_VAR) {
        return serve_forever(port.parse().unwrap());
    }

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_second_sigterm_ends_a_stuck_drain"])
        .env(PORT_VAR, port.to_string())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut client = loop {
        if let Ok(client) = TcpStream::connect(("127.0.0.1", port)) {
            break client;
        }
        assert!(Instant::now() < deadline, "the server never came up");
        std::thread::sleep(Duration::from_millis(10));
    };
    client
        .write_all(b"GET /stuck HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    // Long enough for the signal handler and the request to both be in place.
    std::thread::sleep(Duration::from_millis(300));

    let terminate = |pid: u32| {
        let sent = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    };

    terminate(server.id());
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        server.try_wait().unwrap().is_none(),
        "the first signal drains rather than kills"
    );

    terminate(server.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            server.kill().unwrap();
            panic!("the second SIGTERM was ignored");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
