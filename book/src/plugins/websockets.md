# WebSockets

<span class="feature-tag">feature: ws</span>

## Enable

```toml
churust = { version = "0.7", features = ["ws"] }
```

## Upgrade

A handler takes `WebSocketUpgrade` and calls `on_upgrade`. A plain GET to the
route is rejected with **`426 Upgrade Required`**.

```rust
use churust::prelude::*;
use churust::ws::{Message, WebSocketUpgrade};

r.get("/echo", |ws: WebSocketUpgrade| async move {
    ws.on_upgrade(|mut sock| async move {
        while let Some(Ok(msg)) = sock.recv().await {
            if matches!(msg, Message::Close) || sock.send(msg).await.is_err() {
                break;
            }
        }
    })
});
```

## Origin check

A browser sends the visitor's cookies with a WebSocket handshake from any site,
so a handshake with an `Origin` that is not the request's own gets
**`403 Forbidden`**. Host and port are compared with the URI authority, else
`Host`; a port left out is the origin scheme's default (`80` or `443`). The
scheme itself is not compared, so a TLS-terminating proxy works, as long as it
preserves `Host`. Requests without `Origin` (non-browser clients) are accepted:
authenticate them.

To accept other origins, each compared by scheme, host and port:

```rust
use churust::ws::AllowedOrigins;

Churust::server().state(AllowedOrigins::new(["https://app.example.com"]));
```

## Broadcast room

Hold a `broadcast` channel in app state and `select!` between socket reads and
channel receives. See the full example:

- Source: [`examples/chat`](https://github.com/davthecoder/Churust/tree/main/examples/chat)
- Recipe: [Chat room](../recipes/chat-room.md)

```bash
cargo run -p chat
websocat ws://localhost:8080/echo
websocat ws://localhost:8080/room
```

Use `churust::tokio` for `broadcast` and `select!` — no separate tokio
dependency required.

## Limits

WebSocket frame and message caps are part of the secure defaults. WebSockets
over HTTP/3 (Extended CONNECT) are **not** supported yet — see
[What is not supported](../reference/non-goals.md).

## API reference

- [docs.rs/churust](https://docs.rs/churust) (`ws` module when feature is enabled)
