//! SIGTERM drains HTTP/3 the way it drains TCP: nothing exits with a handler
//! half done.
//!
//! One test, alone in its own binary: the signal goes to the whole process.

#![cfg(all(feature = "http3", unix))]

use bytes::Buf;
use churust_core::{App, Call, Churust};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

fn app(port: u16, started: &Arc<Semaphore>, release: &Arc<Semaphore>) -> App {
    let (started, release) = (started.clone(), release.clone());
    Churust::server()
        .host("127.0.0.1")
        .port(port)
        .routing(move |r| {
            r.get("/slow", move |_c: Call| {
                let (started, release) = (started.clone(), release.clone());
                async move {
                    started.add_permits(1);
                    let _release = release.acquire().await;
                    "done"
                }
            });
        })
        .build()
}

fn free_udp() -> SocketAddr {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `GET /slow` over HTTP/3, answered in full.
async fn get_slow(addr: SocketAddr, root: rustls::pki_types::CertificateDer<'static>) -> String {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(root).unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));
    let connection = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(connection))
        .await
        .unwrap();
    tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    let request = http::Request::get("https://localhost/slow")
        .body(())
        .unwrap();
    let mut stream = send.send_request(request).await.unwrap();
    stream.finish().await.unwrap();
    assert_eq!(stream.recv_response().await.unwrap().status(), 200);
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.unwrap() {
        body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }
    String::from_utf8(body).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_drains_http3_beside_tcp() {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("churust-h3-sigterm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cert = dir.join("cert.pem").to_str().unwrap().to_string();
    let key = dir.join("key.pem").to_str().unwrap().to_string();
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();

    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let both_addr = free_udp();
    let both = tokio::spawn({
        let app = app(free_port(), &started, &release);
        let (cert, key) = (cert.clone(), key.clone());
        async move { app.start_with_http3(both_addr, &cert, &key).await }
    });
    let alone_addr = free_udp();
    let alone = tokio::spawn({
        let app = app(free_port(), &started, &release);
        let (cert, key) = (cert.clone(), key.clone());
        async move { churust_core::http3::serve(app, alone_addr, &cert, &key).await }
    });

    let clients =
        [both_addr, alone_addr].map(|addr| tokio::spawn(get_slow(addr, made.cert.der().clone())));
    tokio::time::timeout(Duration::from_secs(10), started.acquire_many(2))
        .await
        .expect("both handlers running")
        .unwrap()
        .forget();

    let killed = std::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!both.is_finished(), "returned with a handler running");
    assert!(!alone.is_finished(), "returned with a handler running");
    release.add_permits(2);

    let finish = async {
        for client in clients {
            assert_eq!(client.await.unwrap(), "done");
        }
        both.await.unwrap().unwrap();
        alone.await.unwrap().unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), finish)
        .await
        .expect("both servers to drain and return");
    let _ = std::fs::remove_dir_all(dir);
}
