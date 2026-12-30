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
**HTTP/3 does not**: give it the same settings through
`http3::server_config_from_rustls`. Its entry points that take certificate paths
refuse such an app: see [HTTP/3](http3.md#tls).

- An empty `alpn_protocols` becomes `h2`, `http/1.1`. A non-empty list is kept.
- Serving fails if the list names another protocol, if early data is enabled, or
  if `.tls(..)` or `[tls]` is also set.
- Session resumption is off: see below.

### Session resumption

A resumed TLS session skips the client verifier and reports the original client
chain, so a revoked or expired client could reconnect until the ticket or cache
entry expires. The engine cannot see whether your config verifies clients, so
every `tls_config` server does full handshakes: on its own copy of the config it
drops session storage, TLS 1.3 tickets and the ticketer. `.tls(..)` and `[tls]`
servers, which never verify clients, are unaffected.

`allow_tls_resumption()` keeps your config's resumption settings. It saves
handshake work; with a client verifier, you accept that revocation and expiry
take effect only once the ticket or cache entry has expired.

### Who connected

With a client verifier, `call.peer_certificates()` returns the chain the client
presented: DER, leaf first, the same for every request on the connection. It is
`None` without a certificate, over plain TCP, over HTTP/3 and for a
`TestClient` request. No header can set it. Nothing is parsed; compare the DER,
or parse it with the X.509 library of your choice.

Know what it proves:

- It is only as trustworthy as your verifier. An accept-all verifier reports
  identities nobody has proved. With `allow_unauthenticated()`, anonymous
  clients are served too, so refuse `None` wherever identity matters.
- It reflects the handshake. Revoking or rotating a certificate does not affect
  open connections. With `allow_tls_resumption()`, a resumed session reports
  the chain from its original handshake and does not run the verifier again.

```rust
use async_trait::async_trait;
use churust_core::rustls::pki_types::CertificateDer;
use churust_core::{rustls, App, Call, Churust, Middleware, Next, Response};
use http::StatusCode;
use std::sync::Arc;

/// Admits the listed client certificates and nobody else.
pub struct Only(pub Vec<CertificateDer<'static>>);

#[async_trait]
impl Middleware for Only {
    async fn handle(&self, call: Call, next: Next) -> Response {
        match call.peer_certificates().and_then(<[_]>::first) {
            Some(leaf) if self.0.contains(leaf) => next.run(call).await,
            _ => Response::text("forbidden").with_status(StatusCode::FORBIDDEN),
        }
    }
}

pub fn app(config: rustls::ServerConfig, payers: Vec<CertificateDer<'static>>) -> App {
    Churust::server()
        .tls_config(Arc::new(config))
        .routing(|r| {
            r.route("/payments", |r| {
                r.intercept(Only(payers));
                r.post("/", |_c: Call| async { "accepted" });
            });
        })
        .build()
}
```

In a test, supply a chain by putting a `PeerCertificates` in the extensions
given to `App::process_with_extensions`.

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
is a TLS 1.3 handshake, asymmetric in the same way. Stalled ones are aborted for
waiting ones there too.

HTTP/2 over TLS is negotiated via ALPN. Plaintext h2c uses prior knowledge.

## Production tips

- Prefer a reverse proxy (Caddy, nginx, Traefik) for cert automation when that
  fits your deploy model — or terminate TLS in-process with rustls when you
  need end-to-end in one binary.
- Never enable HTTP Basic auth without TLS.

## Related

- [HTTP/3](http3.md) (requires TLS material for QUIC)
- [Deployment](../recipes/deployment.md)
