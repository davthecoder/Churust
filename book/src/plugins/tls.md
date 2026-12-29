# TLS

<span class="feature-tag">feature: tls</span>

## Enable

```toml
churust = { version = "0.7", features = ["tls"] }
```

## Config file

```toml
# churust.toml
[tls]
cert = "cert.pem"
key  = "key.pem"
```

```rust,ignore
Churust::from_config()
    .routing(|r| { /* ... */ })
    .start()
    .await
```

## Programmatic

Point the builder’s TLS setter, or the `[tls]` table, at a PEM certificate
chain and private key.

## Your own rustls config

For rotation, several certificates by SNI, mutual TLS or any other rustls
setting, pass a `rustls::ServerConfig` to `tls_config`. Use the `rustls` that
Churust re-exports, so the versions match. Every TCP entry point uses it.
**HTTP/3 does not**: it takes its own certificate and key paths.

- An empty `alpn_protocols` becomes `h2`, `http/1.1`. A non-empty list is kept.
- Serving fails if the list names another protocol, if early data is enabled, or
  if `.tls(..)` or `[tls]` is also set.
- Handlers cannot read which client certificate was presented.

### Certificate rotation

The resolver is asked on each new handshake; open connections keep the
certificate they began with. It can also choose by `ClientHello::server_name`.

```rust
use churust_core::rustls::{self, server, sign::CertifiedKey};
use churust_core::{App, Churust};
use std::sync::{Arc, RwLock};

#[derive(Debug)]
pub struct Rotating(RwLock<Arc<CertifiedKey>>);

impl Rotating {
    /// Call this when the certificate on disk has been renewed.
    pub fn replace(&self, key: Arc<CertifiedKey>) {
        *self.0.write().unwrap() = key;
    }
}

impl server::ResolvesServerCert for Rotating {
    fn resolve(&self, _: server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.read().unwrap().clone())
    }
}

pub fn app(first: Arc<CertifiedKey>) -> Result<(App, Arc<Rotating>), rustls::Error> {
    let certs = Arc::new(Rotating(RwLock::new(first)));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(certs.clone());
    let app = Churust::server().tls_config(Arc::new(config)).build();
    Ok((app, certs))
}
```

`CertifiedKey::from_der(chain, key, &provider)` builds one, and rejects a key
that does not match the chain.

### Mutual TLS

A client without a certificate signed by one of `client_cas` fails the
handshake.

```rust
use churust_core::rustls::{self, pki_types, server::WebPkiClientVerifier};
use churust_core::{App, Churust};
use std::sync::Arc;

pub fn app(
    client_cas: rustls::RootCertStore,
    chain: Vec<pki_types::CertificateDer<'static>>,
    key: pki_types::PrivateKeyDer<'static>,
) -> Result<App, Box<dyn std::error::Error>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(client_cas), provider.clone())
            .build()?;
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)?;
    Ok(Churust::server().tls_config(Arc::new(config)).build())
}
```

## Knobs

| Setting | Meaning |
| --- | --- |
| `max_tls_handshakes` | Concurrent handshakes (asymmetric work). Taken once the `ClientHello` is complete; one held over 1 s is aborted if another is waiting |
| `tls_handshake_timeout_ms` | Bounds queueing **and** the handshake itself |

Both also bound QUIC handshakes when the `http3` feature is on: a QUIC handshake
is a TLS 1.3 handshake, asymmetric in the same way.

HTTP/2 over TLS is negotiated via ALPN. Plaintext h2c uses prior knowledge.

## Production tips

- Prefer a reverse proxy (Caddy, nginx, Traefik) for cert automation when that
  fits your deploy model — or terminate TLS in-process with rustls when you
  need end-to-end in one binary.
- Never enable HTTP Basic auth without TLS.

## Related

- [HTTP/3](http3.md) (requires TLS material for QUIC)
- [Deployment](../recipes/deployment.md)
