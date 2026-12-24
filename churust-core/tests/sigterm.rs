//! `docker stop` and Kubernetes end a process with SIGTERM, not Ctrl-C.
//!
//! One test, alone in its own binary: the signal goes to the whole process.

#![cfg(unix)]

use churust_core::{App, Call, Churust};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn app(port: u16) -> App {
    Churust::server()
        .host("127.0.0.1")
        .port(port)
        .routing(|r| {
            r.get("/", |_c: Call| async { "hi" });
        })
        .build()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Returns once a request is answered, which proves the accept loop is running
/// and so has registered its shutdown signal.
fn wait_until_serving<S: Read + Write>(connect: impl Fn() -> std::io::Result<S>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(mut stream) = connect() {
            stream
                .write_all(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
                .unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            return;
        }
        assert!(Instant::now() < deadline, "the server never came up");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sigterm_drains_every_ctrl_c_entry_point() {
    let (done, finished) = std::sync::mpsc::channel();
    let runtime = || tokio::runtime::Runtime::new().unwrap();

    let shared = free_port();
    let tx = done.clone();
    std::thread::spawn(move || tx.send(("start", runtime().block_on(app(shared).start()))));
    wait_until_serving(|| std::net::TcpStream::connect(("127.0.0.1", shared)));

    let sharded = free_port();
    let tx = done.clone();
    std::thread::spawn(move || tx.send(("run_sharded", app(sharded).run_sharded(2))));
    wait_until_serving(|| std::net::TcpStream::connect(("127.0.0.1", sharded)));

    let path = std::env::temp_dir().join(format!("churust-sigterm-{}", std::process::id()));
    let socket = path.clone();
    std::thread::spawn(move || {
        done.send(("start_unix", runtime().block_on(app(0).start_unix(socket))))
    });
    wait_until_serving(|| std::os::unix::net::UnixStream::connect(&path));

    let killed = std::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());

    for _ in 0..3 {
        let (name, result) = finished
            .recv_timeout(Duration::from_secs(10))
            .expect("a server ignored SIGTERM");
        result.unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    let _ = std::fs::remove_file(path);
}
