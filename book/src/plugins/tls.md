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

```rust
Churust::from_config()
    .routing(|r| { /* ... */ })
    .start()
    .await
```

## Programmatic

Point the builder’s TLS setter, or the `[tls]` table, at a PEM certificate
chain and private key.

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
