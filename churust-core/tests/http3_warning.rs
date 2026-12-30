//! An app `tls_config` that HTTP/3 will not use is logged.
//!
//! A binary of its own: a test without a subscriber, run beside it, can have the
//! warning's call site cached as unwanted.

#![cfg(feature = "http3")]

#[path = "support/raw_h3.rs"]
mod raw_h3;

use churust_core::{http3::Http3Server, rustls, Churust};
use std::sync::{Arc, Mutex};

/// Collects the message of every warning.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for &Warnings {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut &*self);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_tls_config_that_http3_will_not_use_is_warned_about() {
    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let pki = raw_h3::pki();
    let tls = rustls::ServerConfig::builder_with_provider(raw_h3::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![pki.cert.clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(pki.key.clone().into()),
        )
        .unwrap();
    let app = Churust::server().tls_config(Arc::new(tls)).build();
    let server =
        Http3Server::bind("127.0.0.1:0".parse().unwrap(), raw_h3::quic_config(&pki)).unwrap();
    server.serve_with_shutdown(app, async {}).await;
    let seen = warnings.0.lock().unwrap();
    assert!(seen.iter().any(|w| w.contains("tls_config")), "{seen:?}");
}
