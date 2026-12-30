//! A client that writes HTTP/3 bytes by hand, for what a well-behaved client
//! library will not send and does not show.
// Shared by several test binaries, none of which uses all of it.
#![allow(dead_code)]

use churust_core::{http3::Http3Server, App};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub const REJECTED: u64 = 0x10b;

pub struct Pki {
    pub cert: rustls::pki_types::CertificateDer<'static>,
    pub key: Vec<u8>,
}

pub fn pki() -> Pki {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    Pki {
        cert: made.cert.der().clone(),
        key: made.signing_key.serialize_der(),
    }
}

pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn quic_config(pki: &Pki) -> quinn::ServerConfig {
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(pki.key.clone().into());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pki.cert.clone()], key)
        .unwrap();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    quinn::ServerConfig::with_crypto(Arc::new(quic))
}

pub struct Server {
    pub addr: SocketAddr,
    pub stop: oneshot::Sender<()>,
    pub done: tokio::task::JoinHandle<()>,
}

pub fn start(app: App, config: quinn::ServerConfig) -> Server {
    let server = Http3Server::bind("127.0.0.1:0".parse().unwrap(), config).unwrap();
    let addr = server.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let done = tokio::spawn(server.serve_with_shutdown(app, async move {
        let _ = stopped.await;
    }));
    Server { addr, stop, done }
}

pub struct Client {
    _endpoint: quinn::Endpoint,
    pub quic: quinn::Connection,
    pub control: quinn::SendStream,
    /// Every GOAWAY id the server has sent, in order.
    pub goaway: mpsc::UnboundedReceiver<u64>,
}

pub async fn connect(addr: SocketAddr, pki: &Pki, uni_streams: u32) -> Client {
    connect_window(addr, pki, uni_streams, 1 << 20).await
}

/// [`connect`], taking only `window` bytes of a response until it is read.
pub async fn connect_window(addr: SocketAddr, pki: &Pki, uni_streams: u32, window: u32) -> Client {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(pki.cert.clone()).unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let mut config = quinn::ClientConfig::new(Arc::new(quic));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(uni_streams.into());
    transport.stream_receive_window(window.into());
    config.transport_config(Arc::new(transport));
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(config);
    let quic = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let mut control = quic.open_uni().await.unwrap();
    // Control stream type, then an empty SETTINGS.
    control.write_all(&[0x00, 0x04, 0x00]).await.unwrap();
    let (seen, goaway) = mpsc::unbounded_channel();
    let accept = quic.clone();
    tokio::spawn(async move {
        while let Ok(stream) = accept.accept_uni().await {
            tokio::spawn(read_control(stream, seen.clone()));
        }
    });
    Client {
        _endpoint: endpoint,
        quic,
        control,
        goaway,
    }
}

fn read_varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let len = 1 << (bytes.first()? >> 6);
    let rest = bytes.get(1..len)?;
    let first = u64::from(bytes[0] & 0x3f);
    Some((rest.iter().fold(first, |v, b| v << 8 | u64::from(*b)), len))
}

async fn read_control(mut stream: quinn::RecvStream, goaway: mpsc::UnboundedSender<u64>) {
    let mut all = Vec::new();
    let mut at = 1;
    while let Ok(Some(chunk)) = stream.read_chunk(4096, true).await {
        all.extend_from_slice(&chunk.bytes);
        if all[0] != 0 {
            continue;
        }
        while let Some((ty, a)) = read_varint(&all[at..]) {
            let Some((len, b)) = read_varint(&all[at + a..]) else {
                break;
            };
            let start = at + a + b;
            let Some(payload) = all.get(start..start + len as usize) else {
                break;
            };
            if ty == 7 {
                let _ = goaway.send(read_varint(payload).unwrap().0);
            }
            at = start + len as usize;
        }
    }
}

pub fn varint(value: u64, out: &mut Vec<u8>) {
    out.extend_from_slice(&(value as u32 | 0x8000_0000).to_be_bytes());
}

pub fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![ty];
    varint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

/// A field with a static-table name reference.
fn literal(out: &mut Vec<u8>, name: u8, value: &str) {
    if name < 15 {
        out.push(0x50 | name);
    } else {
        out.extend_from_slice(&[0x5f, name - 15]);
    }
    assert!(value.len() < 127);
    out.push(value.len() as u8);
    out.extend_from_slice(value.as_bytes());
}

/// The HEADERS frame of a request to `localhost`.
pub fn head(post: bool, path: &str, content_lengths: &[&str]) -> Vec<u8> {
    let mut block = vec![0, 0, if post { 0xd4 } else { 0xd1 }, 0xd7];
    literal(&mut block, 0, "localhost");
    literal(&mut block, 1, path);
    for value in content_lengths {
        literal(&mut block, 4, value);
    }
    frame(1, &block)
}

/// What became of a request stream.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Answered(Vec<u8>),
    Reset(u64),
    Lost(String),
}

pub async fn outcome(mut recv: quinn::RecvStream) -> Outcome {
    let read = tokio::time::timeout(Duration::from_secs(8), recv.read_to_end(1 << 24));
    match read.await.expect("the stream to end") {
        Ok(bytes) => Outcome::Answered(bytes),
        Err(quinn::ReadToEndError::Read(quinn::ReadError::Reset(code))) => {
            Outcome::Reset(code.into_inner())
        }
        Err(e) => Outcome::Lost(e.to_string()),
    }
}

/// Open a request stream and write `bytes` to it, leaving it open.
pub async fn open(client: &Client, bytes: &[u8]) -> (quinn::SendStream, quinn::RecvStream) {
    let (mut send, recv) = client.quic.open_bi().await.unwrap();
    send.write_all(bytes).await.unwrap();
    (send, recv)
}

/// A complete `GET`.
pub async fn get(client: &Client, path: &str) -> quinn::RecvStream {
    let (mut send, recv) = open(client, &head(false, path, &[])).await;
    send.finish().unwrap();
    recv
}

/// Whether the response is a `200` with `body`.
pub fn is_ok(outcome: &Outcome, body: &str) -> bool {
    matches!(outcome, Outcome::Answered(bytes)
        if bytes.contains(&0xd9) && bytes.windows(body.len()).any(|w| w == body.as_bytes()))
}
