//! A client that asks for a large response and then stops reading must not keep
//! its connection slot for ever: `request_timeout_ms` ends when the handler
//! returns, and a connection that is writing is not idle.

use churust_core::{Call, Churust};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// Far more than the socket buffers on either side can absorb.
const BIG: usize = 64 * 1024 * 1024;

async fn serve(write_timeout_ms: u64) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let app = Churust::server()
        .max_connections(1)
        .write_timeout_ms(write_timeout_ms)
        .routing(|r| {
            r.get("/", |_c: Call| async { "ok" });
            r.get("/big", |_c: Call| async { "x".repeat(BIG) });
        })
        .build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(app.start_on(listener, async move {
        let _ = stopped.await;
    }));
    (addr, stop)
}

fn get(addr: SocketAddr, path: &str) -> TcpStream {
    let mut sock = TcpStream::connect(addr).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        sock,
        "GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n"
    )
    .unwrap();
    sock
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_stops_reading_loses_its_slot() {
    let (addr, _stop) = serve(500).await;
    let _stalled = get(addr, "/big");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let answer = tokio::task::spawn_blocking(move || {
        let mut answer = String::new();
        let _ = get(addr, "/").read_to_string(&mut answer);
        answer
    })
    .await
    .unwrap();

    assert!(
        answer.starts_with("HTTP/1.1 200"),
        "the only slot was never freed: {answer:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reader_that_keeps_reading_gets_everything() {
    let (addr, _stop) = serve(500).await;

    let received = tokio::task::spawn_blocking(move || {
        let mut sock = get(addr, "/big");
        let mut buf = vec![0u8; 1024 * 1024];
        let mut total = 0;
        // Pauses shorter than the deadline, together far longer than it.
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(150));
            sock.read_exact(&mut buf).unwrap();
            total += buf.len();
        }
        let mut rest = Vec::new();
        sock.read_to_end(&mut rest).unwrap();
        total + rest.len()
    })
    .await
    .unwrap();

    assert!(received > BIG, "cut off after {received} bytes");
}

/// A download that was fast and then slows to about 100 KB/s is still a
/// download. The kernel only reports a socket writable once a good part of its
/// send buffer is free, so a large buffer can look stalled for a long time.
///
/// The deadline is longer here because loopback reopens a full window only in
/// steps of 64 KB or more, which a slow reader takes a while to free.
// Only Linux lets the server bound its unsent data.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_slows_down_is_not_cut_off() {
    let (addr, _stop) = serve(2_000).await;

    let received = tokio::task::spawn_blocking(move || {
        let mut sock = get(addr, "/big");
        let mut total = 0;
        // Fast first, so the send buffer grows to its full size.
        let mut buf = vec![0u8; 1024 * 1024];
        for _ in 0..24 {
            sock.read_exact(&mut buf).unwrap();
            total += buf.len();
        }
        // Then 400 KB/s for several deadlines' worth of time.
        let mut slow = [0u8; 40 * 1024];
        for _ in 0..80 {
            std::thread::sleep(Duration::from_millis(100));
            sock.read_exact(&mut slow).unwrap();
            total += slow.len();
        }
        let mut rest = Vec::new();
        let _ = sock.read_to_end(&mut rest);
        total + rest.len()
    })
    .await
    .unwrap();

    assert!(received > BIG, "cut off after {received} bytes");
}
