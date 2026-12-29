# Compression

<span class="feature-tag">feature: compression</span>

## Enable

```toml
churust = { version = "0.7", features = ["compression"] }
```

## Install

Negotiates `Accept-Encoding` and compresses response bodies (including streams)
with brotli, gzip, and/or deflate:

```rust
.install(
    Compression::new()
        .min_size(1024)
        .level(Level::Default)
)
```

## Options

| Method | Purpose |
| --- | --- |
| `.min_size(bytes)` | Skip small responses |
| `.level(Level)` | `Fastest`, `Default` (brotli quality 5) or `Best` (brotli 11: for payloads compressed once) |
| `.encodings([...])` | Restrict encodings |
| `.compressible(f)` | Custom content-type predicate |

`compressible_by_default(content_type)` documents which media types compress by
default.

## Secrets and compression (BREACH)

If a compressed body holds a secret and also echoes attacker-chosen input, the
response size leaks the secret, even over TLS. The plugin skips responses with
`Set-Cookie` or `Cache-Control: private` / `no-store`. To opt out one response,
send `Cache-Control: no-transform`.

These measures **reduce the risk and do not remove it**. A page built from an
unchanged session or an `Authorization` header carries none of those headers:
mark it yourself.

The plugin sees only what is inside it. A `Set-Cookie` (or `Cache-Control`)
added on the way out by a `Phase::Setup` layer, or by a `Phase::Monitoring`
layer installed before this plugin, is not seen and the response is compressed.
Set such cookies from `Phase::Plugins` or later (where `Sessions` runs), or from
a `Monitoring` layer installed after it. With route-level `intercept`, a cookie
added by app-wide middleware is not seen either.

## API reference

- [docs.rs/churust-compression](https://docs.rs/churust-compression)
