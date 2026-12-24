//! The shutdown future is where signal handlers get registered, so it must have
//! been polled before the first request can be answered.

use churust_core::{Call, Churust};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

#[test]
fn shutdown_is_polled_before_anything_is_served() {
    let polled = Arc::new(AtomicBool::new(false));
    let seen = polled.clone();
    let app = Churust::server()
        .routing(move |r| {
            r.get("/", move |_c: Call| {
                let seen = seen.clone();
                async move { format!("polled={}", seen.load(Ordering::SeqCst)) }
            });
        })
        .build();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));

    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let mut first = true;
    let shutdown = std::future::poll_fn(move |cx| {
        if std::mem::take(&mut first) {
            // Slow enough that workers started too early would answer first.
            std::thread::sleep(Duration::from_millis(500));
            polled.store(true, Ordering::SeqCst);
        }
        match std::pin::Pin::new(&mut stopped).poll(cx) {
            Poll::Ready(_) => Poll::Ready(()),
            Poll::Pending => Poll::Pending,
        }
    });
    let server = std::thread::spawn(move || {
        churust_core::engine::serve_sharded(app, vec![addr], 2, shutdown)
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut sock = loop {
        if let Ok(sock) = TcpStream::connect(addr) {
            break sock;
        }
        assert!(Instant::now() < deadline, "the server never came up");
        std::thread::sleep(Duration::from_millis(5));
    };
    sock.write_all(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    sock.read_to_string(&mut answer).unwrap();
    assert!(answer.ends_with("polled=true"), "{answer}");

    stop.send(()).unwrap();
    server.join().unwrap().unwrap();
}
