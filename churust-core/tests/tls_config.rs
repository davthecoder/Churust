#![cfg(feature = "tls")]
//! `AppBuilder::tls_config`: a caller's own rustls `ServerConfig`, over real TCP.

use churust_core::rustls::{self, crypto::CryptoProvider, pki_types, server, sign};
use churust_core::{engine, App, AppBuilder, Call, Churust};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{client::TlsStream, TlsConnector};

type Cert = pki_types::CertificateDer<'static>;
type Key = pki_types::PrivateKeyDer<'static>;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn self_signed() -> (Cert, Key) {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let key = pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    (made.cert.der().clone(), key.into())
}

fn certified((cert, key): (Cert, Key)) -> Arc<sign::CertifiedKey> {
    Arc::new(sign::CertifiedKey::from_der(vec![cert], key, &provider()).unwrap())
}

fn server_builder() -> rustls::ConfigBuilder<rustls::ServerConfig, rustls::WantsVerifier> {
    rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
}

fn server_config((cert, key): (Cert, Key)) -> rustls::ServerConfig {
    server_builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap()
}

/// Accepts any server certificate chain that leads to `server`.
fn client_config(
    server: &Cert,
) -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(server.clone()).unwrap();
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
}

fn app() -> AppBuilder {
    Churust::server().host("127.0.0.1").routing(|r| {
        r.get("/", |_c: Call| async { "secret" });
    })
}

fn tls_app(config: rustls::ServerConfig) -> App {
    app().tls_config(Arc::new(config)).build()
}

async fn start(app: App) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(engine::serve_on(app, listener, std::future::pending()));
    addr
}

fn free_port() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn connect(
    addr: SocketAddr,
    config: rustls::ClientConfig,
) -> std::io::Result<TlsStream<TcpStream>> {
    let mut tcp = TcpStream::connect(addr).await;
    for _ in 0..200 {
        if tcp.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        tcp = TcpStream::connect(addr).await;
    }
    let name = pki_types::ServerName::try_from("localhost").unwrap();
    let handshake = TlsConnector::from(Arc::new(config)).connect(name, tcp?);
    tokio::time::timeout(Duration::from_secs(5), handshake)
        .await
        .expect("handshake hung")
}

/// The HTTP/1.1 response, or an error if the server refused the connection.
async fn get(addr: SocketAddr, config: rustls::ClientConfig) -> std::io::Result<String> {
    let mut tls = connect(addr, config).await?;
    tls.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut out = String::new();
    tls.read_to_string(&mut out).await?;
    Ok(out)
}

async fn negotiated(addr: SocketAddr, server: &Cert, offered: &[&str]) -> Option<Vec<u8>> {
    let mut config = client_config(server).with_no_client_auth();
    config.alpn_protocols = offered.iter().map(|p| p.as_bytes().to_vec()).collect();
    let tls = connect(addr, config).await.unwrap();
    tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec)
}

#[derive(Debug)]
struct Rotating(RwLock<Arc<sign::CertifiedKey>>);

impl server::ResolvesServerCert for Rotating {
    fn resolve(&self, _: server::ClientHello<'_>) -> Option<Arc<sign::CertifiedKey>> {
        Some(self.0.read().unwrap().clone())
    }
}

#[tokio::test]
async fn a_certificate_rotates_without_a_restart() {
    let (old, new) = (self_signed(), self_signed());
    let (old_cert, new_cert) = (old.0.clone(), new.0.clone());
    let resolver = Arc::new(Rotating(RwLock::new(certified(old))));
    let config = server_builder()
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());
    let addr = start(tls_app(config)).await;
    let ask = |cert: &Cert| get(addr, client_config(cert).with_no_client_auth());

    assert!(ask(&old_cert).await.unwrap().ends_with("secret"));
    assert!(ask(&new_cert).await.is_err());

    *resolver.0.write().unwrap() = certified(new);

    assert!(ask(&new_cert).await.unwrap().ends_with("secret"));
    assert!(ask(&old_cert).await.is_err());
}

#[tokio::test]
async fn mutual_tls_admits_only_a_client_with_a_certificate() {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    let client_key = KeyPair::generate().unwrap();
    let client_cert = CertificateParams::new(vec!["client".to_string()])
        .unwrap()
        .signed_by(&client_key, &issuer)
        .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert.der().clone()).unwrap();
    let verifier = server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .unwrap();
    let (cert, key) = self_signed();
    let config = server_builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    let addr = start(tls_app(config)).await;

    let anonymous = get(addr, client_config(&cert).with_no_client_auth()).await;
    assert!(
        !anonymous.as_deref().unwrap_or("").contains("secret"),
        "served a client with no certificate: {anonymous:?}"
    );

    let stranger = client_config(&cert);
    let (other, other_key) = self_signed();
    let stranger = stranger
        .with_client_auth_cert(vec![other], other_key)
        .unwrap();
    let stranger = get(addr, stranger).await;
    assert!(!stranger.as_deref().unwrap_or("").contains("secret"));

    let der = pki_types::PrivatePkcs8KeyDer::from(client_key.serialize_der());
    let known = client_config(&cert)
        .with_client_auth_cert(vec![client_cert.der().clone()], der.into())
        .unwrap();
    assert!(get(addr, known).await.unwrap().ends_with("secret"));
}

#[tokio::test]
async fn an_empty_alpn_list_offers_h2_then_http11() {
    let (cert, key) = self_signed();
    let addr = start(tls_app(server_config((cert.clone(), key)))).await;

    let h2 = negotiated(addr, &cert, &["http/1.1", "h2"]).await;
    assert_eq!(h2.as_deref(), Some(&b"h2"[..]));
    let h1 = negotiated(addr, &cert, &["http/1.1"]).await;
    assert_eq!(h1.as_deref(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn a_non_empty_alpn_list_is_respected() {
    let (cert, key) = self_signed();
    let mut config = server_config((cert.clone(), key));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let addr = start(tls_app(config)).await;

    let chosen = negotiated(addr, &cert, &["h2", "http/1.1"]).await;
    assert_eq!(chosen.as_deref(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn hsts_is_sent_over_a_custom_config() {
    let (cert, key) = self_signed();
    let addr = start(tls_app(server_config((cert.clone(), key)))).await;
    let res = get(addr, client_config(&cert).with_no_client_auth())
        .await
        .unwrap();
    assert!(res.contains("strict-transport-security"), "{res}");
}

#[tokio::test]
async fn the_handshake_deadline_applies() {
    let app = app()
        .tls_config(Arc::new(server_config(self_signed())))
        .tls_handshake_timeout_ms(300)
        .build();
    let addr = start(app).await;
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(&[0x16, 0x03, 0x01, 0x00, 0xff])
        .await
        .unwrap();
    let read = tokio::time::timeout(Duration::from_secs(3), tcp.read(&mut [0; 64])).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
}

/// Ask `addr` in both TLS and plaintext.
async fn assert_tls_only(addr: SocketAddr, cert: &Cert) {
    let res = get(addr, client_config(cert).with_no_client_auth()).await;
    assert!(res.unwrap().ends_with("secret"));

    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut out = Vec::new();
    let _ = tcp.read_to_end(&mut out).await;
    assert!(!out.starts_with(b"HTTP/"), "answered in plaintext");
}

#[tokio::test]
async fn serve_and_serve_many_use_it() {
    let (cert, key) = self_signed();
    let app = tls_app(server_config((cert.clone(), key)));

    let addr = free_port();
    tokio::spawn(engine::serve(app.clone(), addr, std::future::pending()));
    assert_tls_only(addr, &cert).await;

    let addr = free_port();
    tokio::spawn(engine::serve_many(app, vec![addr], std::future::pending()));
    assert_tls_only(addr, &cert).await;
}

#[tokio::test]
async fn start_uses_it() {
    let (cert, key) = self_signed();
    let addr = free_port();
    let builder = app()
        .port(addr.port())
        .tls_config(Arc::new(server_config((cert.clone(), key))));
    tokio::spawn(builder.start());
    assert_tls_only(addr, &cert).await;
}

#[tokio::test]
async fn serve_sharded_uses_it() {
    let (cert, key) = self_signed();
    // Above and below the worker count: on Linux, the two sharded modes.
    for cap in [0, 1] {
        let app = app()
            .tls_config(Arc::new(server_config((cert.clone(), key.clone_key()))))
            .max_connections(cap)
            .build();
        let addr = free_port();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = std::thread::spawn(move || {
            engine::serve_sharded(app, vec![addr], 2, async move {
                let _ = stopped.await;
            })
        });
        assert_tls_only(addr, &cert).await;
        stop.send(()).unwrap();
        server.join().unwrap().unwrap();
    }
}

/// Every TCP entry point must refuse `app` with `InvalidInput`.
async fn assert_refused(app: App, says: &str) {
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let within = Duration::from_secs(5);
    let listener = TcpListener::bind(addr).await.unwrap();
    let sharded = app.clone();
    let sharded = tokio::task::spawn_blocking(move || {
        engine::serve_sharded(sharded, vec![addr], 2, std::future::pending())
    });
    let outcomes = [
        tokio::time::timeout(
            within,
            engine::serve(app.clone(), addr, std::future::pending()),
        )
        .await,
        tokio::time::timeout(
            within,
            engine::serve_on(app.clone(), listener, std::future::pending()),
        )
        .await,
        tokio::time::timeout(
            within,
            engine::serve_many(app, vec![addr], std::future::pending()),
        )
        .await,
        tokio::time::timeout(within, async { sharded.await.unwrap() }).await,
    ];
    for outcome in outcomes {
        let err = outcome.expect("served").expect_err("served");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains(says), "{err}");
    }
}

#[tokio::test]
async fn certificate_paths_and_a_config_together_are_refused() {
    let app = app()
        .tls("/nonexistent/cert.pem", "/nonexistent/key.pem")
        .tls_config(Arc::new(server_config(self_signed())))
        .build();
    assert_refused(app, "tls_config").await;
}

#[tokio::test]
async fn a_protocol_the_engine_cannot_serve_is_refused() {
    let mut config = server_config(self_signed());
    config.alpn_protocols = vec![b"h2".to_vec(), b"h3".to_vec()];
    assert_refused(tls_app(config), "h3").await;
}

#[tokio::test]
async fn early_data_is_refused() {
    let mut config = server_config(self_signed());
    config.max_early_data_size = 16 * 1024;
    assert_refused(tls_app(config), "early data").await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_unix_socket_refuses_it() {
    let path = std::env::temp_dir().join(format!("churust-tlscfg-{}.sock", std::process::id()));
    let err = engine::serve_unix(
        tls_app(server_config(self_signed())),
        &path,
        std::future::ready(()),
    )
    .await
    .expect_err("served TLS config in cleartext");
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!path.exists());
}
