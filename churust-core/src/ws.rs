//! WebSocket support (feature `ws`).
//!
//! A handler upgrades a request by taking the [`WebSocketUpgrade`] extractor and
//! calling [`WebSocketUpgrade::on_upgrade`]:
//!
//! ```no_run
//! use churust_core::Churust;
//! use churust_core::ws::WebSocketUpgrade;
//!
//! # fn build() {
//! Churust::server().routing(|r| {
//!     r.get("/echo", |ws: WebSocketUpgrade| async move {
//!         ws.on_upgrade(|mut sock| async move {
//!             while let Some(Ok(msg)) = sock.recv().await {
//!                 if sock.send(msg).await.is_err() { break; }
//!             }
//!         })
//!     });
//! });
//! # }
//! ```
//!
//! # Cross-site handshakes
//!
//! A browser attaches the visitor's cookies to a WebSocket handshake started by
//! any site, and CORS does not apply to it. So a handshake carrying an `Origin`
//! is refused with `403` unless that origin names the request's own host and
//! port (the URI authority, else `Host`) or is listed in [`AllowedOrigins`].
//! A request without `Origin` is not from a browser page and is accepted, so
//! this is no substitute for authentication.
//!
//! The scheme is **not** compared for the request's own origin: behind a
//! TLS-terminating proxy the server sees plain HTTP while the page is `https`.
//! A port left out of either side is the default for the origin's scheme (`80`
//! or `443`). So a page served over `http` from the same host counts as the same
//! origin; send `Strict-Transport-Security` if that matters. A proxy that
//! rewrites `Host` must be told to preserve it, or the public origin listed.
//!
//! ```no_run
//! use churust_core::ws::AllowedOrigins;
//! use churust_core::Churust;
//!
//! let app = Churust::server().state(AllowedOrigins::new(["https://app.example.com"]));
//! ```
//!
//! `tungstenite` and `hyper` types are not part of the public API:
//!
//! ```compile_fail
//! let _: tokio_tungstenite::tungstenite::Message = churust_core::ws::Message::Close.into();
//! ```
//!
//! ```compile_fail
//! use churust_core::ws::OnUpgradeHandle;
//! ```

use crate::call::Call;
use crate::error::{Error, Result};
use crate::extract::FromCallParts;
use crate::response::Response;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use http::header::{
    CONNECTION, HOST, ORIGIN, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
    SEC_WEBSOCKET_VERSION, UPGRADE,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;

/// Further origins that may open a WebSocket, installed with
/// [`AppBuilder::state`](crate::AppBuilder::state). Each is compared in full:
/// scheme, host and port. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct AllowedOrigins(Vec<Origin>);

impl AllowedOrigins {
    /// Allow these origins, written as a browser sends them:
    /// `scheme://host[:port]`.
    ///
    /// # Panics
    ///
    /// On anything else, including `*`, `null` and a trailing `/`.
    pub fn new<I, S>(origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self(
            origins
                .into_iter()
                .map(|o| {
                    let o = o.as_ref();
                    Origin::parse(o).unwrap_or_else(|| panic!("`{o}` is not an origin"))
                })
                .collect(),
        )
    }
}

/// An `Origin` value in comparable form.
#[derive(Debug, Clone, PartialEq)]
struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl Origin {
    fn parse(value: &str) -> Option<Self> {
        let (scheme, authority) = value.split_once("://")?;
        if scheme.is_empty() || !crate::call::is_host_and_port(authority.as_bytes()) {
            return None;
        }
        let scheme = scheme.to_ascii_lowercase();
        let (host, port) = host_and_port(authority);
        let port = port.or(match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        });
        Some(Self { scheme, host, port })
    }
}

/// Split a validated authority, folding case and the fully-qualified dot.
fn host_and_port(authority: &str) -> (String, Option<u16>) {
    let (host, port) = match authority.rsplit_once(':') {
        // A colon inside `[..]` is part of an IPv6 address, not a port.
        Some((host, port)) if !port.contains(']') => (host, port.parse().ok()),
        _ => (authority, None),
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    (host.to_ascii_lowercase(), port)
}

/// Whether the handshake's `Origin`, if it has one, may open a socket.
fn origin_allowed(call: &Call) -> bool {
    let mut origins = call.headers().get_all(ORIGIN).iter();
    let Some(value) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Some(origin) = value.to_str().ok().and_then(Origin::parse) else {
        return false;
    };
    if call
        .state::<AllowedOrigins>()
        .is_some_and(|allowed| allowed.0.contains(&origin))
    {
        return true;
    }
    let authority = call
        .uri()
        .authority()
        .map(|a| a.as_str())
        .or_else(|| call.header(HOST.as_str()));
    // Only an `http(s)` page can be "the same origin" as this server.
    matches!(origin.scheme.as_str(), "http" | "https")
        && authority.is_some_and(|authority| {
            let (host, port) = host_and_port(authority);
            let default = if origin.scheme == "http" { 80 } else { 443 };
            host == origin.host && Some(port.unwrap_or(default)) == origin.port
        })
}

/// A cloneable, takeable holder for hyper's pending connection upgrade. The
/// engine inserts one into a [`Call`]'s extensions for WebSocket
/// handshake requests; [`WebSocketUpgrade`] takes it back out.
#[derive(Clone)]
pub(crate) struct OnUpgradeHandle(Arc<Mutex<Option<OnUpgrade>>>);

/// Frame and message size caps for an upgraded socket, seeded into the call by
/// the engine so `on_upgrade` can apply them without reaching for global state.
///
/// The two are separate on purpose: a peer that respects the frame cap can
/// still send an unbounded number of small continuation frames that reassemble
/// into one enormous message.
///
/// Fields may be added in a minor release, so it cannot be built literally:
///
/// ```compile_fail
/// let _ = churust_core::ws::WsLimits { max_frame_bytes: 1, max_message_bytes: 2 };
/// ```
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct WsLimits {
    /// Maximum size of a single frame, in bytes.
    pub max_frame_bytes: usize,
    /// Maximum size of a reassembled message, in bytes.
    pub max_message_bytes: usize,
}

impl WsLimits {
    /// Caps of `max_frame_bytes` per frame and `max_message_bytes` per message.
    ///
    /// ```
    /// let limits = churust_core::ws::WsLimits::new(1, 2);
    /// assert_eq!((limits.max_frame_bytes, limits.max_message_bytes), (1, 2));
    /// ```
    pub fn new(max_frame_bytes: usize, max_message_bytes: usize) -> Self {
        Self {
            max_frame_bytes,
            max_message_bytes,
        }
    }
}

impl OnUpgradeHandle {
    /// Wrap a pending upgrade.
    pub(crate) fn new(on_upgrade: OnUpgrade) -> Self {
        Self(Arc::new(Mutex::new(Some(on_upgrade))))
    }

    /// Take the upgrade future (can only succeed once).
    pub(crate) fn take(&self) -> Option<OnUpgrade> {
        self.0.lock().ok().and_then(|mut guard| guard.take())
    }
}

impl std::fmt::Debug for OnUpgradeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnUpgradeHandle")
    }
}

/// True if the request headers request a WebSocket upgrade (`Connection:
/// upgrade` + `Upgrade: websocket`, case-insensitive).
pub(crate) fn is_upgrade_request(headers: &HeaderMap) -> bool {
    let connection_upgrade = headers
        .get(CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.to_ascii_lowercase()
                .split(',')
                .any(|p| p.trim() == "upgrade")
        })
        .unwrap_or(false);
    let upgrade_websocket = headers
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    connection_upgrade && upgrade_websocket
}

use tokio_tungstenite::tungstenite::Message as TMessage;

/// A WebSocket message. A deliberately small enum so user code never has to name
/// `tungstenite` types.
///
/// Variants may be added in a minor release, so a `match` needs a `_` arm:
///
/// ```compile_fail
/// fn f(e: churust_core::ws::Message) {
///     use churust_core::ws::Message;
///     match e { Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Close => {} }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// A UTF-8 text frame.
    Text(String),
    /// A binary frame.
    Binary(Vec<u8>),
    /// A ping control frame (payload echoed back by the peer as a pong).
    Ping(Vec<u8>),
    /// A pong control frame.
    Pong(Vec<u8>),
    /// A close frame (connection is closing).
    Close,
}

fn into_wire(m: Message) -> TMessage {
    match m {
        Message::Text(s) => TMessage::Text(s.into()),
        Message::Binary(b) => TMessage::Binary(b.into()),
        Message::Ping(b) => TMessage::Ping(b.into()),
        Message::Pong(b) => TMessage::Pong(b.into()),
        Message::Close => TMessage::Close(None),
    }
}

fn from_wire(m: TMessage) -> Message {
    match m {
        TMessage::Text(s) => Message::Text(s.to_string()),
        TMessage::Binary(b) => Message::Binary(b.to_vec()),
        TMessage::Ping(b) => Message::Ping(b.to_vec()),
        TMessage::Pong(b) => Message::Pong(b.to_vec()),
        TMessage::Close(_) => Message::Close,
        // Raw frames are not surfaced to user code.
        _ => Message::Close,
    }
}

/// An established WebSocket connection. Obtained inside the
/// [`WebSocketUpgrade::on_upgrade`] callback.
/// The configured WebSocket idle bound, seeded into the call by the engine.
#[derive(Debug, Clone, Copy)]
pub struct WsIdleTimeout(pub u64);

/// An established WebSocket connection, handed to the `on_upgrade` callback.
pub struct WebSocket {
    inner: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    /// Milliseconds since the socket opened, at the last frame in either
    /// direction. Read by the idle reaper, which cannot see into the
    /// application's callback and so has no other way to tell a busy socket
    /// from a dead one.
    activity: std::sync::Arc<WsActivity>,
}

/// When an upgraded socket last carried a frame.
pub(crate) struct WsActivity {
    last_ms: std::sync::atomic::AtomicU64,
    origin: tokio::time::Instant,
}

impl WsActivity {
    pub(crate) fn new() -> Self {
        Self {
            last_ms: std::sync::atomic::AtomicU64::new(0),
            origin: tokio::time::Instant::now(),
        }
    }

    fn touch(&self) {
        self.last_ms.store(
            self.origin.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// `None` once the socket has been quiet for at least `idle_ms`, otherwise
    /// how much longer to wait before asking again.
    pub(crate) fn idle_for(&self, idle_ms: u64) -> Option<std::time::Duration> {
        let last = self.last_ms.load(std::sync::atomic::Ordering::Relaxed);
        let quiet = (self.origin.elapsed().as_millis() as u64).saturating_sub(last);
        match idle_ms.checked_sub(quiet) {
            Some(0) | None => None,
            Some(remaining) => Some(std::time::Duration::from_millis(remaining)),
        }
    }
}

impl WebSocket {
    /// Receive the next message. `None` when the connection has closed.
    pub async fn recv(&mut self) -> Option<Result<Message>> {
        let got = self.inner.next().await;
        self.activity.touch();
        match got {
            Some(Ok(msg)) => Some(Ok(from_wire(msg))),
            Some(Err(e)) => Some(Err(Error::internal(format!("websocket recv: {e}")))),
            None => None,
        }
    }

    /// Send a message.
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        let out = self
            .inner
            .send(into_wire(msg))
            .await
            .map_err(|e| Error::internal(format!("websocket send: {e}")));
        self.activity.touch();
        out
    }

    /// Convenience: send a text message.
    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<()> {
        self.send(Message::Text(text.into())).await
    }

    /// Convenience: send a binary message.
    pub async fn send_binary(&mut self, bytes: impl Into<Vec<u8>>) -> Result<()> {
        self.send(Message::Binary(bytes.into())).await
    }

    /// Close the connection.
    pub async fn close(&mut self) -> Result<()> {
        self.inner
            .close(None)
            .await
            .map_err(|e| Error::internal(format!("websocket close: {e}")))
    }
}

/// Extractor that represents a pending WebSocket upgrade. A handler takes it as
/// an argument, then calls [`on_upgrade`](WebSocketUpgrade::on_upgrade).
///
/// Extraction fails with **426 Upgrade Required** if the request is not a valid
/// WebSocket handshake, and with **403 Forbidden** if its `Origin` is neither
/// the request's own nor in [`AllowedOrigins`].
pub struct WebSocketUpgrade {
    on_upgrade: OnUpgrade,
    accept_key: HeaderValue,
    protocol: Option<HeaderValue>,
    limits: WsLimits,
    /// This connection's share of the accept budget, moved into the socket
    /// task so the permit is held for as long as the WebSocket is open.
    conn_guard: Option<crate::engine::ConnGuard>,
    /// How long the socket may sit with no frame before it is closed.
    idle_timeout_ms: u64,
}

#[async_trait]
impl FromCallParts for WebSocketUpgrade {
    async fn from_call_parts(call: &mut Call) -> Result<Self> {
        let version_ok = call
            .header(SEC_WEBSOCKET_VERSION.as_str())
            .map(|v| v == "13")
            .unwrap_or(false);
        if !is_upgrade_request(call.headers()) || !version_ok {
            return Err(Error::new(
                StatusCode::UPGRADE_REQUIRED,
                "expected a WebSocket upgrade request",
            )
            .with_response_header(UPGRADE, HeaderValue::from_static("websocket")));
        }

        if !origin_allowed(call) {
            return Err(Error::new(
                StatusCode::FORBIDDEN,
                "WebSocket origin not allowed",
            ));
        }

        let key = call
            .header(SEC_WEBSOCKET_KEY.as_str())
            .ok_or_else(|| Error::bad_request("missing Sec-WebSocket-Key"))?;
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        let accept_key =
            HeaderValue::from_str(&accept).map_err(|_| Error::internal("invalid accept key"))?;

        let protocol = call
            .header(SEC_WEBSOCKET_PROTOCOL.as_str())
            .and_then(|p| p.split(',').next())
            .and_then(|p| HeaderValue::from_str(p.trim()).ok());

        let handle = call.get::<OnUpgradeHandle>().ok_or_else(|| {
            Error::new(
                StatusCode::UPGRADE_REQUIRED,
                "WebSocket upgrade unavailable (no pending connection upgrade)",
            )
        })?;
        let on_upgrade = handle
            .take()
            .ok_or_else(|| Error::internal("WebSocket upgrade already consumed"))?;

        // Absent only when a call was built without the engine (unit tests);
        // the conservative defaults then apply.
        let limits = call.get::<WsLimits>().unwrap_or(WsLimits {
            max_frame_bytes: 1 << 20,
            max_message_bytes: 4 << 20,
        });

        // The connection's share of `max_connections` and of the drain. hyper
        // resolves an upgraded connection as soon as it dispatches the `101`,
        // so without carrying this into the socket task a live WebSocket held
        // no permit at all and the cap bounded nothing for WebSocket traffic.
        // Absent when a call was built without the engine (unit tests).
        let conn_guard = call.get::<crate::engine::ConnGuard>();
        // Absent when a call was built without the engine (unit tests); the
        // default bound then applies.
        let idle_timeout_ms = call
            .get::<WsIdleTimeout>()
            .map(|WsIdleTimeout(ms)| ms)
            .unwrap_or(300_000);

        Ok(WebSocketUpgrade {
            on_upgrade,
            limits,
            accept_key,
            protocol,
            conn_guard,
            idle_timeout_ms,
        })
    }
}

impl WebSocketUpgrade {
    /// Finish the handshake: spawn a task that runs `callback` with the
    /// established [`WebSocket`] once the upgrade completes, and return the
    /// `101 Switching Protocols` response the engine will send.
    pub fn on_upgrade<F, Fut>(self, callback: F) -> Response
    where
        F: FnOnce(WebSocket) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let WebSocketUpgrade {
            on_upgrade,
            accept_key,
            protocol,
            limits,
            conn_guard,
            idle_timeout_ms,
        } = self;

        tokio::spawn(async move {
            // Held for the socket's lifetime, so the budget is returned when
            // the WebSocket ends rather than when the handshake finished.
            let conn_guard = conn_guard;
            if let Ok(upgraded) = on_upgrade.await {
                // Bound both a single frame and a reassembled message: a peer
                // respecting the frame cap can still stream unbounded
                // continuation frames into one enormous message.
                let mut ws_config = WebSocketConfig::default();
                ws_config.max_frame_size = Some(limits.max_frame_bytes);
                ws_config.max_message_size = Some(limits.max_message_bytes);

                let stream = WebSocketStream::from_raw_socket(
                    TokioIo::new(upgraded),
                    Role::Server,
                    Some(ws_config),
                )
                .await;

                let activity = std::sync::Arc::new(WsActivity::new());
                let socket = WebSocket {
                    inner: stream,
                    activity: activity.clone(),
                };

                // Race the application's callback against an idle reaper. No
                // HTTP-level timeout survives the upgrade — `header_read_timeout`
                // applies before there is a socket and `request_timeout_ms`
                // wrapped a request that already completed — so without this a
                // peer that finishes the handshake and then says nothing holds
                // this connection's permit until the process restarts.
                //
                // Dropping the callback future closes the socket and releases
                // the guard. That is abrupt by design: the peer is not
                // answering, so there is nobody to negotiate a close with.
                // The drain signal is a third way this socket can end, and it
                // has to be watched here. Holding a drain token makes the
                // shutdown *wait* for this socket; nothing was telling the socket
                // to stop. The connection loop that watches the signal for an
                // HTTP connection has already exited for an upgraded one — hyper
                // resolves the connection when the `101` goes out — so every
                // shutdown burned the whole grace period whenever a WebSocket was
                // live, and at `shutdown_timeout_ms = 0`, which means "wait as
                // long as it takes", it never returned at all.
                //
                // Dropping the callback future is what ends the socket, and doing
                // that closes it. A WebSocket has no request boundary to finish
                // at: an application that wants a clean `Close` frame and a
                // last word to its peer has to be the one to send it, which it
                // can do because it is holding the socket.
                // `None` when there is no connection budget to belong to — a
                // `TestClient` call, or any path that never went through the
                // accept loop. Nothing can signal such a socket, so its drain
                // branch simply never fires.
                let drain_watch = conn_guard.clone();
                let draining = async move {
                    match drain_watch {
                        Some(guard) => guard.draining().await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::pin!(draining);

                if idle_timeout_ms == 0 {
                    let work = callback(socket);
                    tokio::pin!(work);
                    tokio::select! {
                        _ = &mut work => {}
                        _ = draining.as_mut() => {
                            tracing::debug!("closing a WebSocket for shutdown");
                        }
                    }
                } else {
                    let work = callback(socket);
                    tokio::pin!(work);
                    let reaper =
                        tokio::time::sleep(std::time::Duration::from_millis(idle_timeout_ms));
                    tokio::pin!(reaper);
                    loop {
                        tokio::select! {
                            _ = &mut work => break,
                            _ = draining.as_mut() => {
                                tracing::debug!("closing a WebSocket for shutdown");
                                break;
                            }
                            _ = reaper.as_mut() => match activity.idle_for(idle_timeout_ms) {
                                // Quiet for the whole period: drop it.
                                None => {
                                    tracing::debug!("closing an idle WebSocket");
                                    break;
                                }
                                // Traffic since the timer was armed.
                                Some(remaining) => reaper
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + remaining),
                            },
                        }
                    }
                }
                // Dropped here rather than at the top of the task, so the permit
                // and the drain token are returned only once the socket is
                // genuinely finished.
                drop(conn_guard);
            }
        });

        let mut res = Response::new(StatusCode::SWITCHING_PROTOCOLS);
        res.headers
            .insert(UPGRADE, HeaderValue::from_static("websocket"));
        res.headers
            .insert(CONNECTION, HeaderValue::from_static("upgrade"));
        res.headers.insert(SEC_WEBSOCKET_ACCEPT, accept_key);
        if let Some(p) = protocol {
            res.headers.insert(SEC_WEBSOCKET_PROTOCOL, p);
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Churust, TestClient};
    use tokio_tungstenite::tungstenite::Message as TMessage;

    #[tokio::test]
    async fn plain_get_to_ws_route_is_426() {
        let app = Churust::server()
            .routing(|r| {
                r.get("/ws", |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|_sock| async {})
                });
            })
            .build();
        // A normal GET (no upgrade headers, no captured handle) must be rejected.
        let res = TestClient::new(app).get("/ws").send().await;
        assert_eq!(res.status(), http::StatusCode::UPGRADE_REQUIRED);
    }

    #[test]
    fn wire_conversion_round_trips() {
        let cases = [
            Message::Text("hi".into()),
            Message::Binary(vec![1, 2, 3]),
            Message::Ping(vec![9]),
            Message::Pong(vec![8]),
            Message::Close,
        ];
        for m in cases {
            assert_eq!(from_wire(into_wire(m.clone())), m);
        }
        let raw = tokio_tungstenite::tungstenite::protocol::frame::Frame::ping(Vec::new());
        assert_eq!(from_wire(TMessage::Frame(raw)), Message::Close);
    }

    #[test]
    fn accept_key_matches_rfc6455_example() {
        // RFC 6455 §1.3 worked example.
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
            b"dGhlIHNhbXBsZSBub25jZQ==",
        );
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
