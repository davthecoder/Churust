//! TLS support (feature `tls`). Loads a PEM cert chain + private key and builds
//! a `tokio_rustls::TlsAcceptor` with rustls' safe defaults.
//!
//! ```compile_fail
//! use churust_core::tls::acceptor_from_pem;
//! ```

#![cfg(feature = "tls")]

use crate::pem::{load_certs, load_key};
use crate::App;
use std::io;
use std::sync::Arc;
use tokio_rustls::rustls::crypto::{aws_lc_rs, CryptoProvider};
use tokio_rustls::rustls::server::{NoServerSessionStorage, ProducesTickets};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

/// The provider the application installed for the process, or else `aws-lc-rs`.
pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
    CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(aws_lc_rs::default_provider()))
}

/// The acceptor the TCP transports serve `app` with, or `None` for plaintext.
pub(crate) fn acceptor(app: &App) -> io::Result<Option<TlsAcceptor>> {
    let invalid = |why: String| Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    let Some(custom) = app.tls_config() else {
        let paths = app.config().tls.as_ref();
        return paths
            .map(|t| acceptor_from_pem(&t.cert, &t.key))
            .transpose();
    };
    if app.config().tls.is_some() {
        return invalid(
            "both `tls_config` and certificate paths (`tls(..)` or `[tls]`) are set; \
             keep one"
                .into(),
        );
    }
    // Negotiating it and then speaking HTTP is protocol confusion.
    if let Some(other) = custom
        .alpn_protocols
        .iter()
        .find(|p| ![&b"h2"[..], b"http/1.1", b"http/1.0"].contains(&p.as_slice()))
    {
        return invalid(format!(
            "`tls_config` offers ALPN protocol {:?}, which the engine cannot serve",
            String::from_utf8_lossy(other)
        ));
    }
    if custom.max_early_data_size != 0 {
        return invalid("`tls_config` enables early data, which can be replayed".into());
    }
    let mut config = custom.clone();
    if config.alpn_protocols.is_empty() {
        Arc::make_mut(&mut config).alpn_protocols = default_alpn();
    }
    // A resumed session skips the client verifier, and the engine cannot see
    // whether there is one.
    if !app.tls_resumption() {
        disable_resumption(Arc::make_mut(&mut config));
    }
    Ok(Some(TlsAcceptor::from(config)))
}

/// No session can be resumed, so every handshake runs the client verifier.
pub(crate) fn disable_resumption(config: &mut ServerConfig) {
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.ticketer = Arc::new(NoTickets);
    config.send_tls13_tickets = 0;
}

/// rustls' own "never" ticketer is private.
#[derive(Debug)]
struct NoTickets;

impl ProducesTickets for NoTickets {
    fn enabled(&self) -> bool {
        false
    }
    fn lifetime(&self) -> u32 {
        0
    }
    fn encrypt(&self, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
    fn decrypt(&self, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

/// HTTP/2 first, then HTTP/1.1; the order is the server's preference. Without
/// ALPN a client that supports HTTP/2 still falls back to HTTP/1.1.
fn default_alpn() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

/// The client's verified chain, copied once so its requests can share it.
pub(crate) fn peer_chain<S>(
    stream: &tokio_rustls::server::TlsStream<S>,
) -> Option<crate::call::PeerCertificates> {
    let chain = stream.get_ref().1.peer_certificates()?;
    Some(crate::call::PeerCertificates(chain.into()))
}

/// Build a [`TlsAcceptor`] from a PEM certificate chain and private key on disk.
///
/// Reads the certificate chain from `cert_path` and the private key from
/// `key_path`, then assembles a rustls [`ServerConfig`] with no client auth and
/// rustls' safe defaults. Used by the serving engine when TLS is configured via
/// [`AppBuilder::tls`](crate::AppBuilder::tls); call it directly only for custom
/// serving setups.
///
/// # Errors
///
/// Returns an [`io::Error`] if either file is missing or unreadable, if no
/// private key is found in the key file, or if the certificate/key pair is
/// rejected by rustls.
///
/// Available only when the `tls` feature is enabled.
pub(crate) fn acceptor_from_pem(cert_path: &str, key_path: &str) -> io::Result<TlsAcceptor> {
    let certs = load_certs(cert_path)?;
    let key = load_key(key_path)?;
    let mut config = ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    config.alpn_protocols = default_alpn();

    Ok(TlsAcceptor::from(Arc::new(config)))
}

#[cfg(all(test, feature = "tls"))]
mod tests {
    use super::*;

    #[test]
    fn missing_files_error_cleanly() {
        // `TlsAcceptor` is not `Debug` in tokio-rustls 0.26, so we cannot use
        // `unwrap_err()`; match on the `Err` arm instead.
        match acceptor_from_pem("/nonexistent/cert.pem", "/nonexistent/key.pem") {
            Ok(_) => panic!("expected an error for nonexistent cert/key files"),
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::NotFound),
        }
    }
}
