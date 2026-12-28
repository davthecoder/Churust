#![cfg(feature = "tls")]
//! Peers that try to hold a server's resources: a trickled body, and over TLS
//! stalled headers, a stalled reader and a flood of silent handshakes.
//!
//! The plain-TCP forms of the last three are covered by `h2_slowloris.rs`,
//! `write_timeout.rs` and `accept_limits.rs`.

use churust_core::{App, AppBuilder, Body, Call, Churust, Response};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

/// Larger than the socket buffers on either side, so writing it needs a reader.
const BIG: usize = 32 * 1024 * 1024;

fn routes(builder: AppBuilder) -> App {
    builder
        .routing(|r| {
            r.get("/", |_c: Call| async { "ok" });
            r.get("/big", |_c: Call| async {
                let chunk = bytes::Bytes::from(vec![b'x'; 64 * 1024]);
                let chunks = futures_util::stream::iter(
                    (0..BIG / chunk.len()).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
                );
                Response::stream("application/octet-stream", Body::from_stream(chunks))
            });
            r.post("/", |body: String| async move { body });
        })
        .build()
}

/// Serve on an ephemeral port. Dropping the sender stops the server.
async fn serve(app: App) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(app.start_on(listener, async {
        let _ = stopped.await;
    }));
    (addr, stop)
}

/// A builder serving a certificate made for this test, and a client that trusts
/// it and nothing else.
fn tls(tag: &str) -> (AppBuilder, tokio_rustls::TlsConnector) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("churust-abuse-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert_path, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();

    let builder = Churust::server().tls(
        cert_path.to_string_lossy().into_owned(),
        key_path.to_string_lossy().into_owned(),
    );
    (builder, tokio_rustls::TlsConnector::from(Arc::new(client)))
}

async fn connect(connector: &tokio_rustls::TlsConnector, addr: SocketAddr) -> TlsStream<TcpStream> {
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    connector.connect(name, tcp).await.expect("handshake")
}

/// The answer to `GET /` on a fresh connection, if it comes within `patience`.
async fn get(
    connector: &tokio_rustls::TlsConnector,
    addr: SocketAddr,
    patience: Duration,
) -> String {
    tokio::time::timeout(patience, async {
        let mut sock = connect(connector, addr).await;
        sock.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        let _ = sock.read_to_end(&mut answer).await;
        String::from_utf8_lossy(&answer).into_owned()
    })
    .await
    .unwrap_or_else(|_| panic!("no answer within {patience:?}"))
}

#[tokio::test]
async fn a_trickled_request_body_is_cut_off() {
    let app = routes(Churust::server().request_timeout_ms(500));
    let (addr, _stop) = serve(app).await;

    let sock = TcpStream::connect(addr).await.unwrap();
    let (mut read, mut write) = sock.into_split();
    write
        .write_all(b"POST / HTTP/1.1\r\nhost: x\r\ncontent-length: 1000\r\n\r\n")
        .await
        .unwrap();
    let trickle = tokio::spawn(async move {
        while write.write_all(b"a").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    let started = Instant::now();
    let mut answer = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(5), read.read_to_end(&mut answer)).await;
    trickle.abort();

    assert!(closed.is_ok(), "still open after 5s with a 500ms timeout");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "closed only after {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_tls_client_that_stalls_in_its_headers_is_closed() {
    let (builder, connector) = tls("headers");
    let (addr, _stop) = serve(routes(builder.header_read_timeout_ms(500))).await;

    let mut sock = connect(&connector, addr).await;
    sock.write_all(b"GET / HTTP/1.1\r\nhost: loc")
        .await
        .unwrap();

    let mut answer = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(2), sock.read_to_end(&mut answer)).await;
    assert!(closed.is_ok(), "still open after 2s with a 500ms deadline");
}

#[tokio::test]
async fn a_tls_client_that_stops_reading_releases_its_slot() {
    let (builder, connector) = tls("reader");
    let app = routes(builder.max_connections(1).write_timeout_ms(500));
    let (addr, _stop) = serve(app).await;

    let mut stalled = connect(&connector, addr).await;
    stalled
        .write_all(b"GET /big HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let answer = get(&connector, addr, Duration::from_secs(3)).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
}

/// The first flight a real client sends, to replay and then say nothing more.
fn client_hello(connector: &tokio_rustls::TlsConnector) -> Vec<u8> {
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut client = rustls::ClientConnection::new(connector.config().clone(), name).unwrap();
    let mut hello = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut hello).unwrap();
    }
    hello
}

/// Open `count` connections that send `opening` and then stall.
async fn stall(addr: SocketAddr, count: usize, opening: &[u8]) -> Vec<TcpStream> {
    let mut peers = Vec::new();
    for _ in 0..count {
        let mut peer = TcpStream::connect(addr).await.unwrap();
        peer.write_all(opening).await.unwrap();
        peers.push(peer);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    peers
}

#[tokio::test]
async fn silent_sockets_hold_no_handshake_slot() {
    let (builder, connector) = tls("silent");
    let (addr, _stop) = serve(routes(builder.max_tls_handshakes(4))).await;
    let _peers = stall(addr, 64, b"").await;

    let answer = get(&connector, addr, Duration::from_millis(500)).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
}

#[tokio::test]
async fn an_unfinished_client_hello_holds_no_handshake_slot() {
    let (builder, connector) = tls("partial");
    let (addr, _stop) = serve(routes(builder.max_tls_handshakes(4))).await;
    let _peers = stall(addr, 64, &client_hello(&connector)[..1]).await;

    let answer = get(&connector, addr, Duration::from_millis(500)).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
}

#[tokio::test]
async fn a_stalled_handshake_is_aborted_after_a_second_if_another_is_waiting() {
    let (builder, connector) = tls("evict");
    let (addr, _stop) = serve(routes(builder.max_tls_handshakes(4))).await;
    let _peers = stall(addr, 4, &client_hello(&connector)).await;

    let started = Instant::now();
    let answer = get(&connector, addr, Duration::from_secs(3)).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
    // Not sooner: a handshake younger than a second keeps its slot.
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(700), "{waited:?}");
}

#[tokio::test]
async fn a_burst_larger_than_the_handshake_budget_is_queued_not_aborted() {
    let (builder, connector) = tls("burst");
    let (addr, _stop) = serve(routes(builder.max_tls_handshakes(2))).await;

    let clients: Vec<_> = (0..64)
        .map(|_| {
            let connector = connector.clone();
            tokio::spawn(async move { get(&connector, addr, Duration::from_secs(5)).await })
        })
        .collect();
    for client in clients {
        let answer = client.await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
    }
}
