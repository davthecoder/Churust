#![cfg(feature = "tls")]
//! `Call::peer_certificates`: the verified mTLS client chain, over real TCP.

use async_trait::async_trait;
use bytes::Bytes;
use churust_core::rustls::{self, crypto::CryptoProvider, pki_types, server};
use churust_core::{
    engine, App, Call, Churust, Middleware, Next, PeerCertificates, Response, TestClient,
};
use http::{HeaderMap, Method, StatusCode};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{client::TlsStream, TlsConnector};

type Cert = pki_types::CertificateDer<'static>;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn key(pair: &KeyPair) -> pki_types::PrivateKeyDer<'static> {
    pki_types::PrivatePkcs8KeyDer::from(pair.serialize_der()).into()
}

/// A CA, the server certificate and the means to issue client chains.
struct Pki {
    ca: Cert,
    issuer: Issuer<'static, KeyPair>,
    server: Cert,
    server_key: KeyPair,
}

impl Pki {
    fn new() -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca.self_signed(&ca_key).unwrap().der().clone();
        let server = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        Self {
            ca: ca_cert,
            issuer: Issuer::new(ca, ca_key),
            server: server.cert.der().clone(),
            server_key: server.signing_key,
        }
    }

    /// A client chain, leaf first: `[leaf, ca]`.
    fn client(&self, name: &str) -> (Vec<Cert>, KeyPair) {
        let pair = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec![name.to_string()])
            .unwrap()
            .signed_by(&pair, &self.issuer)
            .unwrap();
        (vec![leaf.der().clone(), self.ca.clone()], pair)
    }

    fn server_config(&self, anonymous: bool) -> rustls::ServerConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.ca.clone()).unwrap();
        let mut verifier =
            server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider());
        if anonymous {
            verifier = verifier.allow_unauthenticated();
        }
        rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier.build().unwrap())
            .with_single_cert(vec![self.server.clone()], key(&self.server_key))
            .unwrap()
    }

    fn client_config(&self, client: Option<&(Vec<Cert>, KeyPair)>) -> rustls::ClientConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.server.clone()).unwrap();
        let builder = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        match client {
            Some((chain, pair)) => builder
                .with_client_auth_cert(chain.clone(), key(pair))
                .unwrap(),
            None => builder.with_no_client_auth(),
        }
    }
}

/// The body `/` answers for a chain: each certificate's DER in hex.
fn render(chain: Option<&[Cert]>) -> String {
    let hex = |c: &Cert| c.iter().map(|b| format!("{b:02x}")).collect::<String>();
    match chain {
        Some(chain) => chain.iter().map(hex).collect::<Vec<_>>().join(","),
        None => "none".to_string(),
    }
}

/// Admits one leaf certificate and no other.
struct Only(Cert);

#[async_trait]
impl Middleware for Only {
    async fn handle(&self, call: Call, next: Next) -> Response {
        match call.peer_certificates().and_then(<[_]>::first) {
            Some(leaf) if *leaf == self.0 => next.run(call).await,
            _ => Response::text("denied").with_status(StatusCode::FORBIDDEN),
        }
    }
}

fn app(admin: Cert) -> churust_core::AppBuilder {
    Churust::server().host("127.0.0.1").routing(move |r| {
        r.get("/", |c: Call| async move { render(c.peer_certificates()) });
        r.route("/admin", |r| {
            r.intercept(Only(admin));
            r.get("/x", |_c: Call| async { "admin" });
        });
    })
}

fn tls_app(pki: &Pki, anonymous: bool, admin: Cert) -> App {
    app(admin)
        .tls_config(Arc::new(pki.server_config(anonymous)))
        .build()
}

async fn start(app: App) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(engine::serve_on(app, listener, std::future::pending()));
    addr
}

async fn tcp(addr: SocketAddr) -> TcpStream {
    for _ in 0..200 {
        if let Ok(stream) = TcpStream::connect(addr).await {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("nothing listening on {addr}");
}

async fn connect(addr: SocketAddr, config: rustls::ClientConfig) -> TlsStream<TcpStream> {
    let name = pki_types::ServerName::try_from("localhost").unwrap();
    TlsConnector::from(Arc::new(config))
        .connect(name, tcp(addr).await)
        .await
        .unwrap()
}

/// One keep-alive request; the status and body.
async fn get<S>(stream: &mut S, path: &str, headers: &str) -> (u16, String)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("no response")
            .unwrap();
        assert!(n > 0, "closed early");
        got.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&got);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .expect("content-length")
            .parse()
            .unwrap();
        if body.len() >= length {
            return (head[9..12].parse().unwrap(), body.to_string());
        }
    }
}

#[tokio::test]
async fn h1_reports_the_chain_on_every_request_of_a_connection() {
    let pki = Pki::new();
    let alice = pki.client("alice");
    let addr = start(tls_app(&pki, false, alice.0[0].clone())).await;
    let mut tls = connect(addr, pki.client_config(Some(&alice))).await;
    let want = (200, render(Some(&alice.0)));
    assert_eq!(get(&mut tls, "/", "").await, want);
    assert_eq!(get(&mut tls, "/", "").await, want);
}

#[tokio::test]
async fn h2_reports_the_chain_on_every_stream() {
    let pki = Pki::new();
    let alice = pki.client("alice");
    let addr = start(tls_app(&pki, false, alice.0[0].clone())).await;
    let mut config = pki.client_config(Some(&alice));
    config.alpn_protocols = vec![b"h2".to_vec()];
    let (mut send, conn) = h2::client::handshake(connect(addr, config).await)
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut ask = || {
        let request = http::Request::get("https://localhost/").body(()).unwrap();
        send.send_request(request, true).unwrap().0
    };
    let (first, second) = (ask(), ask());
    for response in [first, second] {
        let mut body = response.await.unwrap().into_body();
        let mut got = Vec::new();
        while let Some(chunk) = body.data().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(String::from_utf8(got).unwrap(), render(Some(&alice.0)));
    }
}

#[tokio::test]
async fn each_client_sees_its_own_chain_and_keeps_it_on_resumption() {
    let pki = Pki::new();
    let (alice, bob) = (pki.client("alice"), pki.client("bob"));
    let addr = start(tls_app(&pki, false, alice.0[0].clone())).await;
    let alices = pki.client_config(Some(&alice));
    let mut first = connect(addr, alices.clone()).await;
    let mut other = connect(addr, pki.client_config(Some(&bob))).await;
    assert_eq!(get(&mut first, "/", "").await.1, render(Some(&alice.0)));
    assert_eq!(get(&mut other, "/", "").await.1, render(Some(&bob.0)));

    let mut again = connect(addr, alices).await;
    assert_eq!(get(&mut again, "/", "").await.1, render(Some(&alice.0)));
    assert_eq!(
        again.get_ref().1.handshake_kind(),
        Some(rustls::HandshakeKind::Resumed)
    );
}

#[tokio::test]
async fn no_certificate_means_none_whatever_the_headers_say() {
    let pki = Pki::new();
    let alice = pki.client("alice");
    let addr = start(tls_app(&pki, true, alice.0[0].clone())).await;
    let forged = format!(
        "X-Client-Cert: {0}\r\nX-Forwarded-Client-Cert: {0}\r\nPeerCertificates: {0}\r\n",
        render(Some(&alice.0))
    );
    let mut tls = connect(addr, pki.client_config(None)).await;
    assert_eq!(get(&mut tls, "/", &forged).await, (200, "none".to_string()));
    assert_eq!(get(&mut tls, "/admin/x", &forged).await.0, 403);
}

#[tokio::test]
async fn plain_tcp_has_none() {
    let pki = Pki::new();
    let addr = start(app(pki.client("alice").0[0].clone()).build()).await;
    let got = get(&mut tcp(addr).await, "/", "").await;
    assert_eq!(got, (200, "none".to_string()));
}

#[tokio::test]
async fn scoped_middleware_rejects_by_certificate() {
    let pki = Pki::new();
    let (alice, bob) = (pki.client("alice"), pki.client("bob"));
    let addr = start(tls_app(&pki, false, alice.0[0].clone())).await;
    let mut tls = connect(addr, pki.client_config(Some(&alice))).await;
    assert_eq!(
        get(&mut tls, "/admin/x", "").await,
        (200, "admin".to_string())
    );
    let mut tls = connect(addr, pki.client_config(Some(&bob))).await;
    assert_eq!(get(&mut tls, "/admin/x", "").await.0, 403);
}

#[tokio::test]
async fn serve_sharded_reports_it() {
    let pki = Pki::new();
    let alice = pki.client("alice");
    // Above and below the worker count: on Linux, the two sharded modes.
    for cap in [0, 1] {
        let app = app(alice.0[0].clone())
            .tls_config(Arc::new(pki.server_config(false)))
            .max_connections(cap)
            .build();
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = std::thread::spawn(move || {
            engine::serve_sharded(app, vec![addr], 2, async move {
                let _ = stopped.await;
            })
        });
        let mut tls = connect(addr, pki.client_config(Some(&alice))).await;
        assert_eq!(get(&mut tls, "/", "").await.1, render(Some(&alice.0)));
        drop(tls);
        stop.send(()).unwrap();
        server.join().unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_test_can_supply_the_chain_without_a_socket() {
    let leaf = Cert::from(vec![1, 2, 3]);
    let app = app(leaf.clone()).build();
    let mut extensions = http::Extensions::new();
    extensions.insert(PeerCertificates(vec![leaf].into()));
    let res = app
        .process_with_extensions(
            Method::GET,
            "/admin/x".parse().unwrap(),
            HeaderMap::new(),
            Bytes::new(),
            extensions,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let res = TestClient::new(app).get("/admin/x").send().await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}
