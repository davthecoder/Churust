//! A browser sends cookies with a cross-site WebSocket handshake, so the
//! `Origin` header is the only thing standing between another site and the
//! visitor's socket.
#![cfg(feature = "ws")]

use churust_core::ws::{AllowedOrigins, WebSocketUpgrade};
use churust_core::{Churust, TestClient};

/// `TestClient` has no connection to upgrade, so a handshake that gets past the
/// origin check answers `426`; a refused one answers `403`.
const PASSED: u16 = 426;
const REFUSED: u16 = 403;

async fn status(allowed: &[&str], target: &str, host: Option<&str>, origins: &[&str]) -> u16 {
    let app = Churust::server()
        .state(AllowedOrigins::new(allowed.iter().copied()))
        .routing(|r| {
            r.get("/ws", |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|_sock| async {})
            });
        })
        .build();
    let client = TestClient::new(app);
    let mut req = client
        .get(target)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(host) = host {
        req = req.header("host", host);
    }
    for origin in origins {
        req = req.header("origin", origin);
    }
    req.send().await.status().as_u16()
}

#[tokio::test]
async fn no_origin_is_accepted() {
    assert_eq!(status(&[], "/ws", Some("example.com"), &[]).await, PASSED);
}

#[tokio::test]
async fn the_requests_own_origin_is_accepted() {
    for (origin, host) in [
        ("https://example.com", "example.com"),
        ("http://example.com", "example.com"),
        ("https://example.com", "example.com:443"),
        ("http://example.com", "example.com:80"),
        ("https://EXAMPLE.com", "example.com."),
        ("http://localhost:3000", "localhost:3000"),
        ("https://[::1]:8443", "[::1]:8443"),
    ] {
        assert_eq!(
            status(&[], "/ws", Some(host), &[origin]).await,
            PASSED,
            "{origin} against {host}"
        );
    }
    // HTTP/2 carries the authority in the target, and it wins over `Host`.
    assert_eq!(
        status(
            &[],
            "https://example.com/ws",
            None,
            &["https://example.com"]
        )
        .await,
        PASSED
    );
}

#[tokio::test]
async fn another_origin_is_refused() {
    for (origin, host) in [
        ("https://evil.example", "example.com"),
        ("https://sub.example.com", "example.com"),
        ("https://example.com.evil.example", "example.com"),
        ("https://example.com:8443", "example.com"),
        ("https://example.com", "example.com:80"),
        ("http://localhost:3000", "localhost:8080"),
        ("null", "example.com"),
        ("example.com", "example.com"),
        ("https://user@example.com", "example.com"),
        ("https://example.com/", "example.com"),
        ("chrome-extension://example.com", "example.com"),
        ("", "example.com"),
    ] {
        assert_eq!(
            status(&[], "/ws", Some(host), &[origin]).await,
            REFUSED,
            "{origin:?} against {host}"
        );
    }
    // No authority to compare with, and two answers to choose between.
    assert_eq!(
        status(&[], "/ws", None, &["https://example.com"]).await,
        REFUSED
    );
    assert_eq!(
        status(
            &[],
            "/ws",
            Some("example.com"),
            &["https://example.com", "https://evil.example"]
        )
        .await,
        REFUSED
    );
}

#[tokio::test]
async fn a_listed_origin_is_accepted_and_compared_in_full() {
    let allowed = ["https://app.example.com", "chrome-extension://abcdef"];
    for (origin, want) in [
        ("https://app.example.com", PASSED),
        ("HTTPS://App.Example.com:443", PASSED),
        ("chrome-extension://abcdef", PASSED),
        ("http://app.example.com", REFUSED),
        ("https://app.example.com:8443", REFUSED),
        ("https://other.example.com", REFUSED),
    ] {
        assert_eq!(
            status(&allowed, "/ws", Some("api.internal:8080"), &[origin]).await,
            want,
            "{origin}"
        );
    }
}

#[test]
#[should_panic(expected = "not an origin")]
fn a_wildcard_is_not_an_origin() {
    let _ = AllowedOrigins::new(["*"]);
}
