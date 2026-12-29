//! A malformed `Host` or `:authority` is answered `400` before any middleware.

use churust_core::{Call, Churust, TestClient};
use http::StatusCode;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BAD: &[&str] = &[
    "",
    "evil.com@admin.internal",
    "user:pw@example.com",
    "@example.com",
    "exa mple.com",
    "example.com/admin",
    "example.com\\admin",
    "example.com?x",
    "example.com#x",
    ":80",
    "example.com:http",
    "example.com:80:80",
    "example.com:65536",
    "example.com:-1",
    "[::1]junk",
    "[::1]:80junk",
    "[::1",
    "::1",
    "[not-v6]",
    "a%zz",
    "exämple.com",
];

const GOOD: &[&str] = &[
    "example.com",
    "example.com.",
    "example.com.:8443",
    "my_service-1.internal:8080",
    "127.0.0.1",
    "127.0.0.1:80",
    "[::1]",
    "[2001:db8::1]:8443",
    "[::ffff:192.0.2.1]",
    "xn--exmple-cua.com",
    "example.com:",
];

fn app() -> churust_core::App {
    Churust::server()
        .routing(|r| {
            r.get("/", |_c: Call| async { "ok" });
        })
        .build()
}

#[tokio::test]
async fn host_values_are_validated() {
    let client = TestClient::new(app());
    for (hosts, status) in [(BAD, StatusCode::BAD_REQUEST), (GOOD, StatusCode::OK)] {
        for host in hosts {
            let value = http::HeaderValue::from_bytes(host.as_bytes()).unwrap();
            let res = app()
                .process(
                    http::Method::GET,
                    "/".parse().unwrap(),
                    http::HeaderMap::from_iter([(http::header::HOST, value)]),
                    Default::default(),
                )
                .await;
            assert_eq!(res.status, status, "{host:?}");
        }
    }
    assert_eq!(client.get("/").send().await.status(), StatusCode::OK);
}

#[tokio::test]
async fn tcp_refuses_a_bad_host_and_a_bad_h2_authority() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(app().start_on(listener, async move {
        let _ = rx.await;
    }));
    tokio::time::sleep(Duration::from_millis(100)).await;

    for head in [
        "GET / HTTP/1.1\r\nHost: evil.com@admin.internal\r\n",
        "GET http://evil.com@admin.internal/ HTTP/1.1\r\nHost: admin.internal\r\n",
    ] {
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.write_all(format!("{head}Connection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 400"), "{head:?}: {text}");
        assert!(text.contains("x-content-type-options"), "{text}");
    }

    for (uri, status) in [
        ("http://evil.com@admin.internal/", StatusCode::BAD_REQUEST),
        ("http://admin.internal/", StatusCode::OK),
    ] {
        let sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (client, connection) = h2::client::handshake(sock).await.unwrap();
        tokio::spawn(connection);
        let mut client = client.ready().await.unwrap();
        let req = http::Request::get(uri).body(()).unwrap();
        let (response, _) = client.send_request(req, true).unwrap();
        assert_eq!(response.await.unwrap().status(), status, "{uri}");
    }

    let _ = tx.send(());
    server.await.unwrap().unwrap();
}
