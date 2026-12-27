# Migrating from 0.4 to 1.0

Raise the version of every `churust*` dependency together, then follow each
section that applies. `churust-lab` has its own version.

The first four sections are compile errors. The last three are not, so read them.

## Structs can no longer be written as literals

`Config`, `ServerSection`, `ServerConfig`, `TlsSection`, `WsLimits`, `Response`,
`Part` and `RequestId` are `#[non_exhaustive]`.

```rust,ignore
// 0.4
let tls = TlsSection { cert: cert.clone(), key: key.clone() };
let server = ServerSection { port: 9000, ..Default::default() };
let config = Config { server, tls: Some(tls) };
let limits = WsLimits { max_frame_bytes: 1, max_message_bytes: 2 };
let part = Part { name: "n".into(), filename: None, content_type: None, bytes: "x".into() };
let id = RequestId { request_id: "r".into(), trace_id: "t".into() };
let response = Response { status, headers: Default::default(), body: "x".into() };
```

```rust,ignore
// 1.0
let tls = TlsSection::new(cert, key);
let mut config = Config::default();
config.server.port = 9000;
config.tls = Some(tls);
let limits = WsLimits::new(1, 2);
let part = Part::new("n", "x"); // set `filename` and `content_type` afterwards
let id = RequestId::new("r", "t");
let mut response = Response::new(status);
response.body = "x".into();
```

`ServerSection` and `ServerConfig` take `Default` and field assignment. A
pattern that destructures any of these needs `..`:

```rust,ignore
let WsLimits { max_frame_bytes, max_message_bytes, .. } = limits;
```

## `match` needs a `_` arm

`ClientError`, `TemplateSetupError`, `ws::Message`, `Encoding`, `Level`,
`PathPolicy` and `Phase` are `#[non_exhaustive]`.

```rust,ignore
match level {
    Level::Fastest => fastest(),
    Level::Best => best(),
    _ => default(),
}
```

## The `tls` module is private

Configure TLS on the builder, or with a `[tls]` table in `churust.toml`. The
certificate and key are loaded when the server starts.

```rust,ignore
let app = Churust::server().tls("cert.pem", "key.pem");
```

`ws::OnUpgradeHandle` is private too. Nothing replaces it.

## WebSocket messages no longer convert to `tungstenite`

`ws::Message` has no `From` impl to or from `tungstenite::Message`. Match on the
variants:

```rust,ignore
let wire = match message {
    Message::Text(text) => tungstenite::Message::text(text),
    Message::Binary(data) => tungstenite::Message::binary(data),
    Message::Ping(data) => tungstenite::Message::Ping(data.into()),
    Message::Pong(data) => tungstenite::Message::Pong(data.into()),
    Message::Close => tungstenite::Message::Close(None),
    other => unimplemented!("{other:?}"),
};
```

## Multipart bodies that are now refused

`MultipartStream` no longer accepts a part whose header block runs past a
boundary delimiter. Such a body is `400`, as it already was with `Multipart`.

## `If-Range` with non-ASCII bytes

`StaticFiles` sends the whole file (`200`) instead of a range (`206`).

## The `tls` feature parses PEM with `rustls`

`rustls-pemfile` is no longer a dependency. If your own code used it through
Churust's dependency tree, depend on it directly or use `rustls::pki_types::pem`.
