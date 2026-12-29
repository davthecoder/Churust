//! HTTP/3 end to end: a real QUIC client against a real QUIC listener.
//!
//! The unit tests cover the pieces in isolation. This file is the one that
//! would notice if the transport did not actually carry a request.

#![cfg(feature = "http3")]

use bytes::{Buf, Bytes};
use churust_core::{Body, Call, Churust, Response, TestClient};
use http::StatusCode;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// A self-signed certificate, generated in process so no key material is
/// checked into the repository.
struct Cert {
    chain: Vec<rustls::pki_types::CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
}

fn self_signed() -> Cert {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("a self-signed certificate for localhost");
    Cert {
        chain: vec![generated.cert.der().clone()],
        key: rustls::pki_types::PrivateKeyDer::Pkcs8(generated.signing_key.serialize_der().into()),
    }
}

/// Start the library's own h3 listener for `app` and return the address it
/// bound.
///
/// This deliberately goes through `Http3Server` rather than driving quinn and
/// h3 directly: a harness that reimplemented the serving loop would prove that
/// quinn works, not that this crate does.
async fn serve(app: churust_core::App, cert: &Cert) -> SocketAddr {
    let mut tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(cert.chain.clone(), cert.key.clone_key())
    .expect("the generated pair should be accepted");
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls).expect("quic config");
    let config = quinn::ServerConfig::with_crypto(Arc::new(quic));

    let server = churust_core::http3::Http3Server::bind("127.0.0.1:0".parse().unwrap(), config)
        .expect("a UDP socket");
    let addr = server.local_addr().expect("a local address");
    tokio::spawn(server.serve(app));
    addr
}

/// Complete a QUIC handshake and hand the connection back still open.
///
/// The h3 layer is deliberately not built on top: what this establishes is the
/// state *just after* the handshake the budget guards, which is what a test of
/// that budget needs to hold open.
async fn connect_only(addr: SocketAddr, cert: &Cert) -> quinn::Connection {
    let mut roots = rustls::RootCertStore::empty();
    for der in &cert.chain {
        roots.add(der.clone()).expect("trust the test certificate");
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic client config");
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("a client socket");
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));

    endpoint
        .connect(addr, "localhost")
        .expect("a connect attempt")
        .await
        .expect("a completed handshake")
}

/// Send one h3 request and return the status and body.
async fn request(
    addr: SocketAddr,
    cert: &Cert,
    method: http::Method,
    path: &str,
    body: Option<Bytes>,
) -> (StatusCode, String) {
    let (head, body) = request_head(addr, cert, method, path, body).await;
    (head.status(), body)
}

/// As [`request`], but hands back the whole response head.
///
/// Most tests here care only about the status and the body; the ones that check
/// what a response is *decorated* with need the header map, and reading it off
/// a discarded head is not possible.
async fn request_head(
    addr: SocketAddr,
    cert: &Cert,
    method: http::Method,
    path: &str,
    body: Option<Bytes>,
) -> (http::Response<()>, String) {
    request_head_with_headers(addr, cert, method, path, &[], body).await
}

/// As [`request_head`], but with request headers of your own.
///
/// Separate because one thing a test needs to be able to say is what the client
/// *claimed* about its body, which is not always what it then sent.
async fn request_head_with_headers(
    addr: SocketAddr,
    cert: &Cert,
    method: http::Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Bytes>,
) -> (http::Response<()>, String) {
    let mut roots = rustls::RootCertStore::empty();
    for der in &cert.chain {
        roots.add(der.clone()).expect("trust the test certificate");
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic client config");
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("a client socket");
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));

    let connection = endpoint
        .connect(addr, "localhost")
        .expect("a connect attempt")
        .await
        .expect("a completed handshake");

    let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(connection))
        .await
        .expect("an h3 client");

    // The driver has to be polled for the connection to make progress, and it
    // only finishes when the connection does, so it runs alongside.
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    // A full URI is sent as is, for tests that choose the `:authority`.
    let uri: http::Uri = match path.starts_with("https://") {
        true => path.to_string(),
        false => format!("https://localhost{path}"),
    }
    .parse()
    .unwrap();
    let mut builder = http::Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let req = builder.body(()).unwrap();

    let mut stream = send.send_request(req).await.expect("a request stream");
    if let Some(body) = body {
        stream.send_data(body).await.expect("send the body");
    }
    stream.finish().await.expect("finish the request");

    let response = stream.recv_response().await.expect("a response");
    let mut out = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.expect("a body chunk") {
        out.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }

    drop(send);
    let _ = drive.await;

    (response, String::from_utf8(out).expect("a utf-8 body"))
}

fn app() -> churust_core::App {
    Churust::server()
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
            r.get("/users/{id}", |churust_core::Path(id): churust_core::Path<u64>| async move {
                format!("user #{id}")
            });
            r.post("/echo", |body: String| async move { body });
            r.get("/missing-on-purpose", |_c: Call| async {
                (StatusCode::NOT_FOUND, "nope")
            });
            r.get("/whoami", |c: Call| async move {
                match c.peer_addr() {
                    Some(a) => format!("peer {}", a.ip()),
                    None => "peer unknown".to_string(),
                }
            });
            r.get("/streamed", |_c: Call| async {
                let chunks = futures_util::stream::iter(
                    (0..4).map(|i| Ok::<_, std::io::Error>(Bytes::from(format!("part{i} ")))),
                );
                Response::stream("text/plain", Body::from_stream(chunks))
            });
            // A body that dies partway, the way a database cursor does: the
            // status line has long since gone out, so the only way to say so
            // is to leave the stream unfinished.
            r.get("/truncated", |_c: Call| async {
                let chunks = futures_util::stream::iter(vec![
                    Ok::<_, std::io::Error>(Bytes::from_static(b"part0 ")),
                    Err(std::io::Error::other("the cursor died")),
                ]);
                Response::stream("text/plain", Body::from_stream(chunks))
            });
        })
        .build()
}

/// The handshake budget releases its slot once the handshake is done, rather
/// than holding it for as long as the connection lives.
///
/// With a cap of one, an unreleased slot would mean the first connection had to
/// *end* before a second could shake hands. That is the failure this guards:
/// the slot is scoped to the handshake, and `max_connections` is the bound that
/// takes over afterwards.
#[tokio::test]
async fn a_completed_handshake_releases_its_slot_in_the_budget() {
    let cert = self_signed();
    let app = Churust::server()
        .max_tls_handshakes(1)
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let addr = serve(app, &cert).await;

    // Held open for the rest of the test, so its handshake slot would still be
    // taken if the slot outlived the handshake.
    let held = connect_only(addr, &cert).await;

    let answered = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        request(addr, &cert, http::Method::GET, "/hello", None),
    )
    .await
    .expect("a second handshake should not have to wait for the first connection to close");

    assert_eq!(answered.0, StatusCode::OK);
    assert_eq!(answered.1, "hello over quic");
    drop(held);
}

/// The target authority reaches the handler over h3, so `Call::host` works.
///
/// HTTP/3 carries the authority in `:authority`, which lands in the URI, and
/// there is no `Host` field beside it. Normalising the target to origin form
/// dropped the authority, and with it the only signal `Call::host` had.
#[tokio::test]
async fn the_target_host_reaches_the_handler_over_h3() {
    let cert = self_signed();
    let app = Churust::server()
        .routing(|r| {
            r.get("/whoishost", |c: Call| async move {
                match c.host() {
                    Some(h) => format!("host {h}"),
                    None => "host unknown".to_string(),
                }
            });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/whoishost", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body, "host localhost",
        "the `:authority` should survive into `Call::host`"
    );
}

/// A host guard selects the right handler over h3.
///
/// The dangerous shape, and the reason this is not merely a missing `404`: a
/// host-scoped route with an unguarded sibling on the same method and path is
/// the ordinary virtual-host arrangement. With no authority to match on, the
/// guard failed and the fallback answered — the wrong tenant's handler, with a
/// `200`.
#[tokio::test]
async fn a_malformed_authority_is_refused_over_h3() {
    let cert = self_signed();
    let addr = serve(app(), &cert).await;
    let uri = "https://evil.com@localhost/hello";

    let (status, _) = request(addr, &cert, http::Method::GET, uri, None).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_host_guarded_route_wins_over_its_fallback_on_h3() {
    let cert = self_signed();
    let app = Churust::server()
        .routing(|r| {
            r.get("/tenant", |_c: Call| async { "the localhost tenant" });
            r.guard(churust_core::guard::host("localhost"));
            r.get("/tenant", |_c: Call| async { "public fallback" });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/tenant", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body, "the localhost tenant",
        "the host-guarded route should have matched, not the fallback"
    );
}

/// A guard for a host this request is not for still does not match.
///
/// The companion to the test above: seeding the `Host` field must not make every
/// host guard pass.
#[tokio::test]
async fn a_guard_for_another_host_does_not_match_on_h3() {
    let cert = self_signed();
    let app = Churust::server()
        .routing(|r| {
            r.get("/tenant", |_c: Call| async { "someone else's tenant" });
            r.guard(churust_core::guard::host("elsewhere.example"));
        })
        .build();
    let addr = serve(app, &cert).await;

    let (status, _) = request(addr, &cert, http::Method::GET, "/tenant", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a guard naming another host must not match this request"
    );
}

/// A body the client declares too large is refused before any of it is read.
///
/// The discriminating case is a declaration with nothing behind it: counting
/// chunks as they arrive never sees a byte, so `read_body` alone would hand the
/// handler an empty body and answer `200` for a request the server had already
/// said it would refuse. The TCP path makes the same check for the same reason.
#[tokio::test]
async fn a_declared_oversized_body_is_refused_without_being_read() {
    let cert = self_signed();
    let app = Churust::server()
        .max_body_bytes(16)
        .routing(|r| {
            r.post("/echo", |body: String| async move { body });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (head, _) = request_head_with_headers(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        &[("content-length", "4096")],
        // Nothing sent: the declaration is the whole of what the server has to
        // go on, which is the point.
        None,
    )
    .await;

    assert_eq!(head.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// A request carrying a connection-specific field is refused.
///
/// RFC 9114 §4.2 requires an endpoint to treat such a message as malformed. The
/// response path already stripped these on the way out; nothing checked them on
/// the way in, so a `Transfer-Encoding` — a framing claim on a transport that
/// frames the body itself — was accepted and ignored. That is how the same bytes
/// come to mean two things to a proxy in front and this server behind, which is
/// the disagreement the TCP path refuses outright in its HTTP/1.1 form.
#[tokio::test]
async fn a_request_with_a_connection_specific_field_is_refused_over_h3() {
    let cert = self_signed();
    for field in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
    ] {
        let app = Churust::server()
            .routing(|r| {
                r.get("/hello", |_c: Call| async { "hello over quic" });
            })
            .build();
        let addr = serve(app, &cert).await;

        let (head, _) = request_head_with_headers(
            addr,
            &cert,
            http::Method::GET,
            "/hello",
            &[(field, "whatever")],
            None,
        )
        .await;
        assert_eq!(
            head.status(),
            StatusCode::BAD_REQUEST,
            "`{field}` should make the message malformed"
        );
    }
}

/// `TE: trailers` is the one allowance §4.2 makes, and it must survive.
///
/// The guard against banning the whole list blindly: `TE` is permitted when its
/// value is exactly `trailers`, and refused otherwise.
#[tokio::test]
async fn te_trailers_is_allowed_over_h3_but_other_te_values_are_not() {
    let cert = self_signed();

    let app = Churust::server()
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let addr = serve(app, &cert).await;
    let (head, body) = request_head_with_headers(
        addr,
        &cert,
        http::Method::GET,
        "/hello",
        &[("te", "trailers")],
        None,
    )
    .await;
    assert_eq!(head.status(), StatusCode::OK, "`TE: trailers` is permitted");
    assert_eq!(body, "hello over quic");

    let app = Churust::server()
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let addr = serve(app, &cert).await;
    let (head, _) = request_head_with_headers(
        addr,
        &cert,
        http::Method::GET,
        "/hello",
        &[("te", "gzip")],
        None,
    )
    .await;
    assert_eq!(
        head.status(),
        StatusCode::BAD_REQUEST,
        "any other `TE` value is malformed"
    );
}

/// A body that ends cleanly short of its `Content-Length` is not served.
///
/// The FIN half of `a_request_body_cut_short_by_a_reset_is_not_served_as_complete`.
/// That test covers a peer that resets; this one covers a peer that finishes its
/// side deliberately having sent less than it announced. `read_body` treated a
/// clean end as proof the body was whole, so the fragment was dispatched and the
/// handler answered `200` — the exact failure the module's own comments say
/// buffering exists to prevent, arriving by the one route they did not check.
/// HTTP/1.1 answers `400` for the same request.
#[tokio::test]
async fn a_request_body_short_of_its_content_length_is_not_served() {
    let cert = self_signed();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    let app = Churust::server()
        .routing(move |r| {
            r.post("/echo", move |body: String| {
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    format!("saw {}", body.len())
                }
            });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (head, _) = request_head_with_headers(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        &[("content-length", "5000")],
        // Far less than declared, then a clean finish.
        Some(Bytes::from(vec![b'x'; 1200])),
    )
    .await;

    assert_eq!(head.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "the handler ran on a fragment: refusing after dispatch is not refusing"
    );
}

/// A body longer than its `Content-Length` is refused too.
///
/// The other side of the disagreement. Whichever number is wrong, the two cannot
/// both be believed, and taking the body's word for it is how a proxy in front
/// and this server behind end up framing one byte stream differently.
#[tokio::test]
async fn a_request_body_longer_than_its_content_length_is_not_served() {
    let cert = self_signed();
    let app = Churust::server()
        .routing(|r| {
            r.post("/echo", |body: String| async move {
                format!("saw {}", body.len())
            });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (head, _) = request_head_with_headers(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        &[("content-length", "5")],
        Some(Bytes::from_static(b"much longer than five")),
    )
    .await;

    assert_eq!(head.status(), StatusCode::BAD_REQUEST);
}

/// A body that matches its declaration exactly is served.
///
/// The guard against refusing everything: the check has to compare, not reject.
#[tokio::test]
async fn a_request_body_matching_its_content_length_is_served() {
    let cert = self_signed();
    let app = Churust::server()
        .routing(|r| {
            r.post("/echo", |body: String| async move { body });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (head, body) = request_head_with_headers(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        &[("content-length", "5")],
        Some(Bytes::from_static(b"hello")),
    )
    .await;

    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(body, "hello");
}

/// A declared body within the cap is served normally.
#[tokio::test]
async fn a_declared_body_within_the_cap_is_served() {
    let cert = self_signed();
    let app = Churust::server()
        .max_body_bytes(4096)
        .routing(|r| {
            r.post("/echo", |body: String| async move { body });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (head, body) = request_head_with_headers(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        &[("content-length", "5")],
        Some(Bytes::from_static(b"hello")),
    )
    .await;

    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(body, "hello");
}

/// A handshake budget of `0` means unlimited, as it does on TCP.
#[tokio::test]
async fn a_zero_handshake_budget_does_not_refuse_the_handshake() {
    let cert = self_signed();
    let app = Churust::server()
        .max_tls_handshakes(0)
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/hello", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "hello over quic");
}

/// A handshake deadline that is set does not cut short a handshake that
/// completes well inside it.
#[tokio::test]
async fn a_handshake_inside_the_deadline_is_served() {
    let cert = self_signed();
    let app = Churust::server()
        .tls_handshake_timeout_ms(10_000)
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/hello", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "hello over quic");
}

/// A disabled handshake deadline leaves the handshake unbounded rather than
/// expiring it immediately.
#[tokio::test]
async fn a_zero_handshake_deadline_does_not_expire_the_handshake() {
    let cert = self_signed();
    let app = Churust::server()
        .tls_handshake_timeout_ms(0)
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let addr = serve(app, &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/hello", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "hello over quic");
}

#[tokio::test]
async fn a_get_is_answered_over_quic() {
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/hello", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "hello over quic");
}

#[tokio::test]
async fn routing_and_extractors_work_the_same_over_h3() {
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/users/42", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body, "user #42",
        "a handler must not be able to tell which transport it answered"
    );
}

#[tokio::test]
async fn a_request_body_arrives() {
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let (status, body) = request(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        Some(Bytes::from("sent over quic")),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "sent over quic");
}

#[tokio::test]
async fn a_status_other_than_200_survives_the_transport() {
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/missing-on-purpose", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, "nope");
}

#[tokio::test]
async fn a_streamed_response_arrives_whole() {
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let (status, body) = request(addr, &cert, http::Method::GET, "/streamed", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "part0 part1 part2 part3 ");
}

#[tokio::test]
async fn a_missing_certificate_file_is_an_error_not_a_panic() {
    let err = churust_core::http3::server_config_from_pem("/nope/cert.pem", "/nope/key.pem")
        .expect_err("missing files must not build a config");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[tokio::test]
async fn alt_svc_points_tcp_clients_at_h3() {
    let app = Churust::server()
        .advertise_http3(8443)
        .routing(|r| {
            r.get("/", |_c: Call| async { "ok" });
            r.get("/missing", |_c: Call| async { StatusCode::NOT_FOUND });
        })
        .build();
    let client = TestClient::new(app);

    assert_eq!(
        client.get("/").send().await.header("alt-svc"),
        Some("h3=\":8443\"; ma=86400")
    );
    assert_eq!(
        client.get("/missing").send().await.header("alt-svc"),
        Some("h3=\":8443\"; ma=86400"),
        "a client that only ever sees an error should still learn about h3"
    );
}

#[tokio::test]
async fn the_peer_address_reaches_the_handler_over_h3() {
    // The h3 path passed an empty extension map, so `Call::peer_addr` was
    // always `None` — per-IP rate limiting keyed every h3 request as one
    // client, and audit logs recorded nothing, while the same request over TCP
    // carried the address. `advertise_http3` steers clients here, so the gap
    // widened as h3 adoption grew.
    let cert = self_signed();
    let addr = serve(app(), &cert).await;
    let (status, body) = request(addr, &cert, http::Method::GET, "/whoami", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.starts_with("peer 127.0.0.1"),
        "the peer address did not reach the handler: {body}"
    );
}

#[tokio::test]
async fn a_stream_that_never_sends_headers_does_not_kill_the_connection() {
    // h3 multiplexes every request of a connection onto that one QUIC
    // connection, so the blast radius of a per-stream failure is the whole
    // client. `resolve_request` reports a *stream* error — a header block over
    // `max_field_section_size`, or a stream that ends before its headers ever
    // arrive — and propagating it out of the accept loop dropped the
    // `h3::server::Connection`, whose `Drop` closes the QUIC connection with
    // H3_NO_ERROR. One malformed stream took every sibling request with it.
    //
    // The trigger here is a raw bidi stream opened and finished without a byte
    // on it, which h3 surfaces as `StreamError::StreamError` with
    // H3_REQUEST_INCOMPLETE.
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let mut roots = rustls::RootCertStore::empty();
    for der in &cert.chain {
        roots.add(der.clone()).expect("trust the test certificate");
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic client config");
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("a client socket");
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));

    let connection = endpoint
        .connect(addr, "localhost")
        .expect("a connect attempt")
        .await
        .expect("a completed handshake");

    // Kept before h3 takes its own clone, so the raw QUIC connection can be
    // used as a side channel and inspected afterwards. Both halves are the
    // same connection, which is the whole point of the test.
    let raw = connection.clone();

    let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(connection))
        .await
        .expect("an h3 client");
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    // The failing stream goes first, so the server has already handled it by
    // the time the real request arrives. A sibling still in flight would hold
    // the connection open on its own and could mask the defect.
    let (mut doomed, _recv) = raw.open_bi().await.expect("a raw bidi stream");
    doomed.finish().expect("finish it empty");

    // The sibling request: this is what must still be served.
    let uri: http::Uri = "https://localhost/hello".parse().unwrap();
    let req = http::Request::builder()
        .method(http::Method::GET)
        .uri(uri)
        .body(())
        .unwrap();
    let mut stream = send
        .send_request(req)
        .await
        .expect("the connection was torn down by the empty stream");
    stream.finish().await.expect("finish the request");
    let response = stream
        .recv_response()
        .await
        .expect("no response: the empty stream killed the connection");
    let mut out = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.expect("a body chunk") {
        out.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
    }

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        String::from_utf8(out).expect("a utf-8 body"),
        "hello over quic"
    );
    // Names the defect directly: the server must not have closed the QUIC
    // connection over one unusable stream.
    assert!(
        raw.close_reason().is_none(),
        "the connection was closed: {:?}",
        raw.close_reason()
    );

    drop(send);
    let _ = drive.await;
}

#[tokio::test]
async fn a_request_body_cut_short_by_a_reset_is_not_served_as_complete() {
    // The mirror image of the response case below, and the more dangerous
    // direction: here the truncation is in what the *handler* is given. A
    // client announced 5000 bytes, sent 1200, and reset the stream. h3 reports
    // that as `StreamError::RemoteTerminate` from `recv_data`, but the read
    // loop was `while let Ok(Some(..))`, which cannot tell an error from the
    // clean `Ok(None)` end of body — both just end the loop. So the partial
    // payload was handed to the route as if it were the whole request, the
    // handler ran on it, and a 200 went back. Anything with a side effect —
    // an upload stored, a batch of records imported — committed 1200 bytes of
    // a 5000-byte body and told the client it had all arrived.
    //
    // A reset request cannot be answered with a 400 either: a client that
    // resets its request stream is cancelling, and the status would be thrown
    // away even if it arrived. The only report the peer can actually observe
    // is the server refusing to complete the stream, so that is what this
    // asserts, and it holds whether or not the 1200 bytes were delivered
    // before the reset overtook them.
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let mut roots = rustls::RootCertStore::empty();
    for der in &cert.chain {
        roots.add(der.clone()).expect("trust the test certificate");
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic client config");
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("a client socket");
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));

    let connection = endpoint
        .connect(addr, "localhost")
        .expect("a connect attempt")
        .await
        .expect("a completed handshake");

    let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(connection))
        .await
        .expect("an h3 client");
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    let uri: http::Uri = "https://localhost/echo".parse().unwrap();
    let req = http::Request::builder()
        .method(http::Method::POST)
        .uri(uri)
        .header("content-length", "5000")
        .body(())
        .unwrap();
    let mut stream = send.send_request(req).await.expect("a request stream");
    stream
        .send_data(Bytes::from(vec![b'x'; 1200]))
        .await
        .expect("send the first 1200 bytes");

    // Long enough for the 1200 bytes to be read on the far side, so the case
    // under test is the interesting one: a server that has real content in
    // hand and has to decide it is not a request.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Not `finish`: the remaining 3800 bytes are abandoned, which is
    // RESET_STREAM on the wire.
    stream.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);

    let answered = match stream.recv_response().await {
        // Refused before the head reached us.
        Err(_) => None,
        Ok(response) => {
            let mut out = Vec::new();
            loop {
                match stream.recv_data().await {
                    Ok(Some(mut chunk)) => {
                        out.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()))
                    }
                    // A complete-looking answer to an incomplete request.
                    Ok(None) => break Some((response.status(), out.len())),
                    // Refused mid-response, which is also a refusal.
                    Err(_) => break None,
                }
            }
        }
    };

    assert!(
        answered.is_none(),
        "a body cut short at 1200 of 5000 bytes was answered as a complete request: \
         status and echoed length were {answered:?}"
    );

    drop(send);
    let _ = drive.await;
}

#[tokio::test]
async fn a_streamed_body_that_fails_partway_does_not_look_complete() {
    // Once the head is on the wire the status cannot be taken back, so the
    // only honest report of a body that died partway is a stream the peer can
    // see was aborted. Returning early instead left the `RequestStream` to be
    // dropped, and quinn finishes a stream when it drops — so the client
    // received a well-formed 200 with a short body and no error at all, and
    // would store the truncated answer as the whole thing.
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let mut roots = rustls::RootCertStore::empty();
    for der in &cert.chain {
        roots.add(der.clone()).expect("trust the test certificate");
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic client config");
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("a client socket");
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));

    let connection = endpoint
        .connect(addr, "localhost")
        .expect("a connect attempt")
        .await
        .expect("a completed handshake");

    let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(connection))
        .await
        .expect("an h3 client");
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    let uri: http::Uri = "https://localhost/truncated".parse().unwrap();
    let req = http::Request::builder()
        .method(http::Method::GET)
        .uri(uri)
        .body(())
        .unwrap();
    let mut stream = send.send_request(req).await.expect("a request stream");
    stream.finish().await.expect("finish the request");

    // Where the abort surfaces depends on what has reached the wire when the
    // reset goes out. With a body this small nothing has been flushed, so the
    // reset takes the head with it and `recv_response` is what fails; with a
    // body large enough to have been sent, the head arrives and the failure
    // lands on a later `recv_data`. Both are correct — asserting one of them
    // would be asserting a flush timing. What must never happen is the third
    // outcome: a complete-looking response whose body is short.
    let mut out = Vec::new();
    let ended_cleanly = match stream.recv_response().await {
        // Aborted before the head reached us.
        Err(_) => false,
        Ok(response) => {
            assert_eq!(response.status(), StatusCode::OK);
            loop {
                match stream.recv_data().await {
                    Ok(Some(mut chunk)) => {
                        out.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()))
                    }
                    // A normal end of body: the client has no way to know it
                    // is short.
                    Ok(None) => break true,
                    // Aborted mid-body, which is the signal we want.
                    Err(_) => break false,
                }
            }
        }
    };

    assert!(
        !ended_cleanly,
        "a body that failed after {} byte(s) was reported as a complete response",
        out.len()
    );

    drop(send);
    let _ = drive.await;
}

#[tokio::test]
async fn a_response_over_h3_carries_hsts_without_a_tls_section() {
    // `SecurityHeaders` gates HSTS on whether the *builder* was given a
    // certificate, because over TCP that is the only way to know the client is
    // talking TLS to this process rather than plaintext to a proxy in front of
    // it. QUIC removes the doubt: there is no plaintext HTTP/3, and
    // `server_config_from_pem` pins TLS 1.3 outright — yet `http3::serve` takes
    // its cert and key as arguments and never touches `config.tls`, so the gate
    // read `false` and the one transport that *cannot* be plaintext was the one
    // that never announced HSTS. The module's own example builds the app with
    // no `AppBuilder::tls` call at all, so this was the documented way to use
    // it.
    let cert = self_signed();
    let addr = serve(app(), &cert).await;

    let (head, _) = request_head(addr, &cert, http::Method::GET, "/hello", None).await;
    assert_eq!(
        head.headers()
            .get("strict-transport-security")
            .map(|v| v.to_str().unwrap()),
        Some("max-age=31536000"),
        "an h3 response is TLS 1.3 by construction and must be pinned as such"
    );
}

#[tokio::test]
async fn a_server_that_disables_hsts_is_still_obeyed_over_h3() {
    // The other half of the one above: h3 knowing it is TLS must widen the
    // gate, not bypass the setting behind it.
    let app = Churust::server()
        .security_headers(churust_core::SecurityHeaders::new().hsts(None))
        .routing(|r| {
            r.get("/hello", |_c: Call| async { "hello over quic" });
        })
        .build();
    let cert = self_signed();
    let addr = serve(app, &cert).await;

    let (head, _) = request_head(addr, &cert, http::Method::GET, "/hello", None).await;
    assert!(
        head.headers().get("strict-transport-security").is_none(),
        "hsts(None) was overridden by the transport"
    );
}

#[tokio::test]
async fn a_refusal_before_dispatch_over_h3_carries_the_security_headers() {
    // The h3 mirror of the engine's
    // `a_refusal_before_dispatch_still_carries_the_security_headers`: an
    // oversized body is refused in `serve_request` before the pipeline runs, so
    // the middleware that adds these never saw the response.
    let app = Churust::server()
        .max_body_bytes(16)
        .routing(|r| {
            r.post("/echo", |body: String| async move { body });
        })
        .build();
    let cert = self_signed();
    let addr = serve(app, &cert).await;

    let (head, _) = request_head(
        addr,
        &cert,
        http::Method::POST,
        "/echo",
        Some(Bytes::from(vec![b'x'; 4096])),
    )
    .await;

    assert_eq!(head.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let headers = head.headers();
    assert_eq!(
        headers
            .get("x-content-type-options")
            .map(|v| v.to_str().unwrap()),
        Some("nosniff"),
        "the h3 refusal shipped bare"
    );
    assert_eq!(
        headers.get("x-frame-options").map(|v| v.to_str().unwrap()),
        Some("DENY")
    );
    assert_eq!(
        headers
            .get("strict-transport-security")
            .map(|v| v.to_str().unwrap()),
        Some("max-age=31536000")
    );
}

/// A spoofed source address must not be able to occupy a handshake slot, so an
/// unvalidated Initial is answered with a Retry rather than a handshake.
#[tokio::test]
async fn an_unvalidated_address_is_sent_a_retry() {
    let cert = self_signed();
    let server = serve(app(), &cert).await;

    // Capture a genuine Initial on a socket that never answers, then replay it.
    let sink = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = sink.local_addr().unwrap();
    let attempt = tokio::spawn({
        let cert = Cert {
            chain: cert.chain.clone(),
            key: cert.key.clone_key(),
        };
        async move { connect_only(sink_addr, &cert).await }
    });
    let mut initial = [0u8; 2048];
    let n = sink.recv(&mut initial).await.unwrap();
    attempt.abort();

    let probe = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    probe.send_to(&initial[..n], server).await.unwrap();
    let mut reply = [0u8; 2048];
    tokio::time::timeout(std::time::Duration::from_secs(5), probe.recv(&mut reply))
        .await
        .expect("a reply")
        .unwrap();
    // Long header, fixed bit, packet type 0b11: Retry in QUIC version 1.
    assert_eq!(reply[0] & 0xF0, 0xF0, "first byte {:#04x}", reply[0]);
}

/// A `/slow` handler that waits for a permit on `release`, counting the times
/// it started and finished.
#[derive(Clone)]
struct Slow {
    started: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
}

impl Slow {
    fn new() -> Self {
        Self {
            started: Arc::default(),
            finished: Arc::default(),
            release: Arc::new(Semaphore::new(0)),
        }
    }

    async fn serve(&self, builder: churust_core::AppBuilder, cert: &Cert) -> SocketAddr {
        let slow = self.clone();
        let app = builder
            .routing(move |r| {
                r.get("/slow", move |_c: Call| {
                    let slow = slow.clone();
                    async move {
                        slow.started.fetch_add(1, SeqCst);
                        let _release = slow.release.acquire().await;
                        slow.finished.fetch_add(1, SeqCst);
                        "done"
                    }
                });
            })
            .build();
        serve(app, cert).await
    }
}

async fn reaches(counter: &AtomicUsize, n: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while counter.load(SeqCst) < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the handler never got there");
}

/// An h3 client that stays open, so a test can abandon one of its requests.
async fn client(addr: SocketAddr, cert: &Cert) -> (quinn::Connection, H3Sender) {
    let connection = connect_only(addr, cert).await;
    let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(connection.clone()))
        .await
        .expect("an h3 client");
    tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    (connection, send)
}

type H3Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

fn get_slow() -> http::Request<()> {
    http::Request::get("https://localhost/slow")
        .body(())
        .unwrap()
}

#[tokio::test]
async fn a_timed_out_h3_handler_finishes() {
    let cert = self_signed();
    let slow = Slow::new();
    let builder = Churust::server().request_timeout_ms(200);
    let addr = slow.serve(builder, &cert).await;

    let (head, _) = request_head(addr, &cert, http::Method::GET, "/slow", None).await;
    assert_eq!(head.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(head.headers().contains_key("x-content-type-options"));

    slow.release.add_permits(1);
    reaches(&slow.finished, 1).await;
}

#[tokio::test]
async fn a_disconnected_h3_handler_finishes() {
    let cert = self_signed();
    let slow = Slow::new();
    let addr = slow.serve(Churust::server(), &cert).await;

    let (connection, mut send) = client(addr, &cert).await;
    let mut stream = send.send_request(get_slow()).await.expect("a stream");
    stream.finish().await.expect("finish the request");
    reaches(&slow.started, 1).await;
    connection.close(0u32.into(), b"gone");
    tokio::time::sleep(Duration::from_millis(100)).await;

    slow.release.add_permits(1);
    reaches(&slow.finished, 1).await;
}

#[tokio::test]
async fn a_full_h3_server_answers_503() {
    let cert = self_signed();
    let slow = Slow::new();
    let builder = Churust::server().max_in_flight_requests(1);
    let addr = slow.serve(builder, &cert).await;

    let (_connection, mut send) = client(addr, &cert).await;
    let mut stream = send.send_request(get_slow()).await.expect("a stream");
    stream.finish().await.expect("finish the request");
    reaches(&slow.started, 1).await;

    let (head, _) = tokio::time::timeout(
        Duration::from_secs(10),
        request_head(addr, &cert, http::Method::GET, "/slow", None),
    )
    .await
    .expect("a full server should answer at once");
    assert_eq!(head.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(head.headers().contains_key("x-content-type-options"));
    assert_eq!(slow.started.load(SeqCst), 1);

    slow.release.add_permits(1);
    reaches(&slow.finished, 1).await;
}

/// A client that cancels both halves of a stream gets its place in the stream
/// limit back, but the handler behind it is still running; the next request
/// waits for it, and is dropped if its client gives up first.
#[tokio::test]
async fn an_h3_request_abandoned_while_queued_never_starts() {
    let cert = self_signed();
    let slow = Slow::new();
    let builder = Churust::server().h2_max_concurrent_streams(1);
    let addr = slow.serve(builder, &cert).await;

    let (_connection, mut send) = client(addr, &cert).await;
    let mut first = send.send_request(get_slow()).await.expect("a stream");
    first.finish().await.expect("finish the request");
    reaches(&slow.started, 1).await;
    let cancelled = h3::error::Code::H3_REQUEST_CANCELLED;
    first.stop_stream(cancelled);
    first.stop_sending(cancelled);

    let mut queued = tokio::time::timeout(Duration::from_secs(10), send.send_request(get_slow()))
        .await
        .expect("a stream cancelled both ways should free its place in the stream limit")
        .expect("a stream");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(slow.started.load(SeqCst), 1, "over the per-connection cap");
    queued.stop_stream(cancelled);
    queued.stop_sending(cancelled);
    tokio::time::sleep(Duration::from_millis(100)).await;

    slow.release.add_permits(2);
    reaches(&slow.finished, 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(slow.started.load(SeqCst), 1, "started for a client gone");
}

#[tokio::test]
async fn an_h3_connection_never_runs_more_handlers_than_its_cap() {
    let cert = self_signed();
    let slow = Slow::new();
    let builder = Churust::server().h2_max_concurrent_streams(1);
    let addr = slow.serve(builder, &cert).await;

    let (_connection, mut send) = client(addr, &cert).await;
    let mut first = send.send_request(get_slow()).await.expect("a stream");
    first.finish().await.expect("finish the request");
    reaches(&slow.started, 1).await;
    let cancelled = h3::error::Code::H3_REQUEST_CANCELLED;
    first.stop_stream(cancelled);
    first.stop_sending(cancelled);

    let mut queued = tokio::time::timeout(Duration::from_secs(10), send.send_request(get_slow()))
        .await
        .expect("a stream cancelled both ways should free its place in the stream limit")
        .expect("a stream");
    queued.finish().await.expect("finish the request");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(slow.started.load(SeqCst), 1, "over the per-connection cap");

    slow.release.add_permits(2);
    reaches(&slow.finished, 2).await;
}

/// A request still queued when its connection closes has no one to answer, even
/// though all of it arrived.
#[tokio::test]
async fn an_h3_request_queued_on_a_closed_connection_never_starts() {
    let cert = self_signed();
    let slow = Slow::new();
    let builder = Churust::server().h2_max_concurrent_streams(1);
    let addr = slow.serve(builder.request_timeout_ms(2_000), &cert).await;

    let (connection, mut send) = client(addr, &cert).await;
    let mut first = send.send_request(get_slow()).await.expect("a stream");
    first.finish().await.expect("finish the request");
    reaches(&slow.started, 1).await;
    // The `408` releases the stream while its handler goes on, which is what
    // lets a second request in to queue.
    first.recv_response().await.expect("the 408");
    while first.recv_data().await.expect("a body chunk").is_some() {}

    let mut queued = tokio::time::timeout(Duration::from_secs(10), send.send_request(get_slow()))
        .await
        .expect("a free stream")
        .expect("a stream");
    queued.finish().await.expect("finish the request");
    tokio::time::sleep(Duration::from_millis(200)).await;
    connection.close(0u32.into(), b"gone");
    tokio::time::sleep(Duration::from_millis(100)).await;

    slow.release.add_permits(2);
    reaches(&slow.finished, 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(slow.started.load(SeqCst), 1, "started for a client gone");
}
