//! HTTP/3 with a QUIC config built from your own rustls settings.

#![cfg(feature = "http3")]

#[path = "support/raw_h3.rs"]
mod raw_h3;

use churust_core::{http3, App, Call, Churust};
use raw_h3::{pki, provider, Pki};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::WebPkiClientVerifier;
use rustls::{pki_types, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Counts how often a client certificate is actually verified.
#[derive(Debug)]
struct Counting(Arc<dyn ClientCertVerifier>, AtomicUsize);

impl ClientCertVerifier for Counting {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.0.root_hint_subjects()
    }
    fn verify_client_cert(
        &self,
        leaf: &pki_types::CertificateDer<'_>,
        rest: &[pki_types::CertificateDer<'_>],
        now: pki_types::UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.1.fetch_add(1, SeqCst);
        self.0.verify_client_cert(leaf, rest, now)
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &pki_types::CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, signed)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &pki_types::CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, signed)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// An mTLS server config, its verifier, and a client config it accepts.
fn mtls(pki: &Pki) -> (rustls::ServerConfig, Arc<Counting>, rustls::ClientConfig) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["client".to_string()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert.der().clone()).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .unwrap();
    let verifier = Arc::new(Counting(verifier, AtomicUsize::new(0)));
    let server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier.clone())
        .with_single_cert(
            vec![pki.cert.clone()],
            pki_types::PrivateKeyDer::Pkcs8(pki.key.clone().into()),
        )
        .unwrap();

    let mut trusted = rustls::RootCertStore::empty();
    trusted.add(pki.cert.clone()).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(trusted)
        .with_client_auth_cert(
            vec![leaf.der().clone()],
            pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap();
    (server, verifier, client)
}

fn app(builder: churust_core::AppBuilder) -> App {
    builder
        .routing(|r| {
            r.get("/", |_c: Call| async { "hi" });
        })
        .build()
}

fn h3_endpoint(mut tls: rustls::ClientConfig) -> quinn::Endpoint {
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));
    endpoint
}

/// Connect, and stay until the server's settings (and any ticket) have arrived.
async fn visit(endpoint: &quinn::Endpoint, addr: SocketAddr) {
    let connection = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let _control = connection.accept_uni().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    connection.close(0u32.into(), b"");
}

async fn verifications_over_three_connections(allow_resumption: bool) -> usize {
    let pki = pki();
    let (server, verifier, client) = mtls(&pki);
    let mut builder = Churust::server();
    if allow_resumption {
        builder = builder.allow_tls_resumption();
    }
    let app = app(builder);
    let config = http3::server_config_from_rustls(&app, Arc::new(server)).unwrap();
    let server = raw_h3::start(app, config);
    let endpoint = h3_endpoint(client);
    for _ in 0..3 {
        visit(&endpoint, server.addr).await;
    }
    verifier.1.load(SeqCst)
}

#[tokio::test]
async fn every_http3_connection_runs_the_client_verifier() {
    assert_eq!(verifications_over_three_connections(false).await, 3);
}

#[tokio::test]
async fn resumption_is_there_for_whoever_asks_for_it() {
    assert_eq!(verifications_over_three_connections(true).await, 1);
}

#[tokio::test]
async fn early_data_is_refused() {
    let (mut server, _, _) = mtls(&pki());
    server.max_early_data_size = u32::MAX;
    let made = http3::server_config_from_rustls(&app(Churust::server()), Arc::new(server));
    assert_eq!(made.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn tcp_and_http3_share_the_client_verifier_and_the_shutdown() {
    let pki = pki();
    let (server, verifier, client) = mtls(&pki);
    let server = Arc::new(server);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let app = app(Churust::server().port(port).tls_config(server.clone()));
    let config = http3::server_config_from_rustls(&app, server).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let done = tokio::spawn(
        app.start_with_http3_config_and_shutdown(udp, config, async move {
            let _ = stopped.await;
        }),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;

    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut tcp = tokio_rustls::TlsConnector::from(Arc::new(client.clone()))
        .connect("localhost".try_into().unwrap(), tcp)
        .await
        .unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).await.unwrap();
    assert!(answer.ends_with("hi"), "{answer}");
    visit(&h3_endpoint(client), udp).await;
    assert_eq!(verifier.1.load(SeqCst), 2);

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), done)
        .await
        .expect("both transports to stop")
        .unwrap()
        .unwrap();
}
