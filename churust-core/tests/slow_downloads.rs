//! A response still being sent is not an idle connection: neither the
//! keep-alive watchdog nor a graceful shutdown may cut it off.

use churust_core::{engine, AppBuilder, Body, Call, Churust, Response};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Far more than the loopback socket buffers hold.
const N: usize = 8 << 20;

async fn serve(builder: AppBuilder) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let app = builder
        .routing(|r| {
            r.get("/", |_c: Call| async {
                Response::bytes("application/octet-stream", vec![b'a'; N])
            });
        })
        .build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(engine::serve_on(app, listener, async {
        let _ = rx.await;
    }));
    (addr, tx)
}

/// Read one HTTP/1.1 response steadily at about 3 MiB/s, firing `shutdown`
/// part way through if given. Returns the bytes received.
async fn read_slowly(
    addr: SocketAddr,
    mut shutdown: Option<tokio::sync::oneshot::Sender<()>>,
) -> usize {
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let start = Instant::now();
    let (mut total, mut buf) = (0, vec![0; 64 * 1024]);
    while total < N {
        if start.elapsed() > Duration::from_millis(300) {
            if let Some(tx) = shutdown.take() {
                let _ = tx.send(());
            }
        }
        match tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => total += n,
            _ => break,
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    total
}

#[tokio::test(flavor = "multi_thread")]
async fn the_idle_watchdog_does_not_cut_a_slow_download() {
    let (addr, _tx) = serve(Churust::server().keep_alive_ms(500)).await;
    let got = read_slowly(addr, None).await;
    assert!(got >= N, "got {got} of {N}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_graceful_shutdown_does_not_cut_a_slow_download() {
    let (addr, tx) = serve(Churust::server()).await;
    let got = read_slowly(addr, Some(tx)).await;
    assert!(got >= N, "got {got} of {N}");
}

/// An HTTP/2 client that holds the server back with flow control rather than
/// with a full socket, which leaves no write pending on the server.
async fn h2_get(addr: SocketAddr) -> (h2::RecvStream, tokio::task::JoinHandle<()>) {
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (send, conn) = h2::client::handshake(tcp).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let request = http::Request::get("http://x/").body(()).unwrap();
    let mut send = send.ready().await.unwrap();
    let (response, _) = send.send_request(request, true).unwrap();
    (response.await.unwrap().into_body(), driver)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_idle_watchdog_does_not_cut_a_slow_http2_download() {
    let (addr, _tx) = serve(Churust::server().keep_alive_ms(500)).await;
    let (mut body, _driver) = h2_get(addr).await;
    let mut total = 0;
    // 64 KiB of window every 20 ms or so: about 2.5 s for the whole body.
    while let Some(Ok(chunk)) = body.data().await {
        total += chunk.len();
        body.flow_control().release_capacity(chunk.len()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(total, N);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http2_peer_that_stops_reading_is_still_reaped() {
    let (addr, _tx) = serve(Churust::server().keep_alive_ms(300).write_timeout_ms(700)).await;
    // Never releases capacity, so the server can never finish.
    let (_body, driver) = h2_get(addr).await;
    tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("the connection was held open by a peer that reads nothing")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_streamed_body_survives_a_slow_reader() {
    let app = Churust::server()
        .keep_alive_ms(500)
        .routing(|r| {
            r.get("/", |_c: Call| async {
                let chunks = futures_util::stream::iter(
                    (0..N / 65536).map(|_| Ok::<_, std::io::Error>(vec![b'a'; 65536].into())),
                );
                Response::stream("application/octet-stream", Body::from_stream(chunks))
            });
        })
        .build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(engine::serve_on(app, listener, std::future::pending()));
    let got = read_slowly(addr, None).await;
    assert!(got >= N, "got {got} of {N}");
}
