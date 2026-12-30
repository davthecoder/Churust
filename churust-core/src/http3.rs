//! HTTP/3 over QUIC (feature `http3`).
//!
//! Outside the semver guarantee: this module exposes `quinn` types, and may
//! break in a minor release.
//!
//! HTTP/3 is a different transport, not a different framing of the same one:
//! it runs over QUIC on UDP, so it needs its own socket and its own listener
//! rather than an extra branch inside the TCP engine. That is why this is
//! started separately from [`App::start`](crate::App::start), and why an
//! application that wants both runs both.
//!
//! ```no_run
//! use churust_core::{Call, Churust};
//!
//! # async fn run() -> std::io::Result<()> {
//! let app = Churust::server()
//!     // Tell HTTP/1.1 and HTTP/2 clients that h3 is available on the same
//!     // port, so they can upgrade themselves on the next request.
//!     .advertise_http3(8443)
//!     .routing(|r| {
//!         r.get("/", |_c: Call| async { "served over h3" });
//!     })
//!     .build();
//!
//! // TCP on the configured address and HTTP/3 beside it, stopping together.
//! app.start_with_http3("0.0.0.0:8443".parse().unwrap(), "cert.pem", "key.pem")
//!     .await
//! # }
//! ```
//!
//! # Stopping
//!
//! Every entry point here drains as the TCP engine does: on Ctrl-C or SIGTERM
//! (or your own future, for the `_with_shutdown` forms) it refuses new
//! connections, sends GOAWAY, waits up to `shutdown_timeout_ms` for running
//! handlers and for responses to be acknowledged, then returns.
//!
//! The entry points that stop on a signal install SIGINT and SIGTERM handlers
//! for the whole process, which stay after they return. The `_with_shutdown`
//! forms install none.
//!
//! An application that serves both transports should use
//! [`App::start_with_http3`](crate::App::start_with_http3), or
//! [`App::start_with_http3_config`](crate::App::start_with_http3_config) with
//! [`server_config_from_rustls`] to verify client certificates.
//! [`App::start`](crate::App::start) does not serve HTTP/3, and a
//! [`serve`] spawned beside it is cut off if `main` returns when the TCP
//! server does.
//!
//! # How clients find it
//!
//! They do not, on their own. A browser reaches a new origin over TCP, and only
//! moves to h3 if the response says h3 exists. That is the `Alt-Svc` header, and
//! [`AppBuilder::advertise_http3`](crate::AppBuilder::advertise_http3) is what
//! sets it. Serving h3 without advertising it means almost nothing will ever
//! use it.
//!
//! # What is supported
//!
//! Request routing, headers, request bodies and response bodies, including
//! streamed ones, through the same pipeline every other transport uses: a
//! handler cannot tell which transport it is answering. Request bodies stream,
//! and a failing or panicking response body resets its stream.
//!
//! WebSockets are not carried over h3. The upgrade mechanism there is Extended
//! CONNECT from RFC 9220, which is a different handshake from the HTTP/1.1 one
//! the `ws` feature implements, and pretending otherwise would produce a
//! connection that fails at the first frame.

#![cfg(feature = "http3")]

mod budget;
mod conn;

use crate::app::{shutdown_signal, App};
use crate::body::Body;
use crate::engine::{Drain, DrainToken, Tracker, GOAWAY_LINGER};
use crate::pem::{load_certs, load_key};
use budget::Budget;
use bytes::{Buf, Bytes};
use futures_util::FutureExt;
use http::{HeaderMap, Method, Request, StatusCode, Uri};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// How long a QUIC connection may sit idle before quinn closes it, when no
/// value is supplied.
///
/// Matches the default `keep_alive_ms`, so an idle connection costs the same
/// whichever transport it arrived on. [`serve`] passes the app's own
/// `keep_alive_ms` instead; this is what [`server_config_from_pem`] uses, since
/// it is a free function with no access to the app config.
const DEFAULT_IDLE_MS: u64 = 75_000;

/// The per-connection request-stream cap used when `h2_max_concurrent_streams`
/// is `0`.
///
/// Matches the default `h2_max_concurrent_streams`, for the reason spelled out on
/// [`max_streams_for`]: HTTP/2's "no limit" has no safe QUIC translation, because
/// quinn allocates eagerly against whatever is advertised.
const DEFAULT_MAX_STREAMS: u32 = 200;

/// Request streams of one connection whose headers may be unfinished at once.
/// The rest wait, unread, in QUIC.
const MAX_UNRESOLVED: usize = 32;

/// How much of one request body a peer may send before the handler reads it.
const STREAM_WINDOW: u32 = 256 << 10;

/// What one connection may make this process hold in each direction, across all
/// its streams: unread request data, and unacknowledged response data.
const SMALL_WINDOW: u32 = 32 << 10;

/// The same for a connection with a larger body to move, while the budget has
/// room: what HTTP/2 allows.
const LARGE_WINDOW: u32 = 1 << 20;

/// What an idle connection costs, measured at about 68 KiB.
const CONNECTION_STATE: usize = 80 << 10;

/// The same for each request stream accepted, measured at about 15 KiB.
const STREAM_STATE: usize = 16 << 10;

/// Data quinn may hold for connections not yet accepted, all together.
const INCOMING_BUFFER: u64 = 16 << 20;

/// What quinn may hold of unidirectional streams; HTTP/3 needs three.
const MAX_UNI_STREAMS: u32 = 8;

/// How long an evicted connection has to take its GOAWAY.
const EVICT_LINGER: Duration = Duration::from_millis(200);

/// A response body is handed to QUIC in pieces of this size, so that
/// `write_timeout_ms` measures progress rather than the whole body.
const WRITE_PIECE: usize = 16 << 10;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Build a QUIC server configuration from a PEM certificate chain and key.
///
/// The ALPN protocol is `h3` and nothing else: a QUIC connection that
/// negotiated anything else would not be HTTP/3, and there is nothing here to
/// hand it to.
///
/// The transport bounds are the defaults, because there is no app here to ask.
/// [`serve`] builds its config through the same code with the app's own
/// settings, so the knobs are honoured on the ordinary path; a caller reaching
/// for this function directly and wanting other values adjusts the returned
/// config's transport before handing it to [`serve_with_config`].
///
/// # Errors
///
/// If either file is missing or unreadable, if no private key is found, or if
/// rustls rejects the pair.
pub fn server_config_from_pem(cert_path: &str, key_path: &str) -> io::Result<quinn::ServerConfig> {
    server_config_from_pem_with_limits(cert_path, key_path, TransportLimits::defaults())
}

/// The QUIC idle bound for a configured `keep_alive_ms`.
///
/// `0` means "answer and close" on TCP. QUIC has no equivalent: a connection
/// multiplexes streams, and `max_idle_timeout(None)` is the opposite — it never
/// expires, which would unbound the `max_connections` slot the timeout exists to
/// release. Fall back to the default bound rather than invent a QUIC meaning for
/// a TCP-shaped setting.
fn idle_ms_for(keep_alive_ms: u64) -> u64 {
    match keep_alive_ms {
        0 => DEFAULT_IDLE_MS,
        ms => ms,
    }
}

/// Convert milliseconds into a QUIC idle timeout.
///
/// An error rather than an `expect`, because the value is no longer a constant:
/// a QUIC idle timeout is carried as a varint and rejects anything past its
/// range, and `keep_alive_ms` is a `u64` an operator fills in. Refusing at
/// startup names the bad setting; panicking would take the process down for it.
fn idle_timeout(idle_ms: u64) -> io::Result<quinn::IdleTimeout> {
    std::time::Duration::from_millis(idle_ms)
        .try_into()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("keep_alive_ms = {idle_ms} is too large for a QUIC idle timeout: {e}"),
            )
        })
}

/// The per-connection stream cap for a configured `h2_max_concurrent_streams`.
///
/// A cap matters here: every stream is a request the process may be working on,
/// and quinn's own default of 100 applied however `h2_max_concurrent_streams`
/// was set.
///
/// # Why `0` is not passed through
///
/// `0` removes the limit on HTTP/2, and the QUIC transport parameter has a
/// maximum that looks like the natural translation. It is not: quinn *allocates
/// against this number eagerly*. `quinn_proto::connection::streams::state::State`
/// pre-inserts one map entry per advertised remote stream when the connection
/// state is built — `for i in 0..max_remote[dir] { insert(...) }` — so a varint
/// maximum of `2^62 - 1` is a four-quintillion-iteration loop that runs on the
/// first Initial packet from any peer, before the handshake completes and before
/// anything is authenticated. Advertising it does not fail cleanly at the far
/// end; it pins a core and grows memory locally, on one unauthenticated UDP
/// packet. Measured: a listener built this way never completed a handshake.
///
/// That rules out "large but not maximal" too — the loop is linear in whatever is
/// advertised, so `1 << 60` is the same hang with a different constant.
///
/// So `0` falls back to the default, the same shape [`idle_ms_for`] uses for a
/// `keep_alive_ms` of `0`: a setting whose HTTP/2 meaning has no safe QUIC
/// translation keeps the documented default rather than being invented.
fn max_streams_for(h2_max_concurrent_streams: u32) -> quinn::VarInt {
    match h2_max_concurrent_streams {
        0 => quinn::VarInt::from_u32(DEFAULT_MAX_STREAMS),
        n => quinn::VarInt::from_u32(n),
    }
}

/// The QUIC transport bounds that come from the app's own configuration.
///
/// Grouped so there is one list of them: a *transport parameter* that belongs
/// here and is not in this struct is one HTTP/3 silently ignores, which is the
/// failure this type exists to make visible.
///
/// Only quinn transport parameters, because that is all this reaches — it is
/// handed to [`server_config_from_pem_with_limits`] and nothing else. App-level
/// deadlines are applied where the work they bound happens, in
/// `serve_connection`: `h2_max_header_list_size` becomes h3's
/// `max_field_section_size` there, and consequently applies on the
/// [`serve_with_config`] path too, where these bounds do not.
struct TransportLimits {
    /// From `keep_alive_ms`, via [`idle_ms_for`].
    idle_ms: u64,
    /// From `h2_max_concurrent_streams`, via [`max_streams_for`].
    max_streams: quinn::VarInt,
}

impl TransportLimits {
    /// The bounds this app configures.
    fn from(cfg: &crate::app::ServerConfig) -> Self {
        Self {
            idle_ms: idle_ms_for(cfg.keep_alive_ms),
            max_streams: max_streams_for(cfg.h2_max_concurrent_streams),
        }
    }

    /// The defaults, for a caller with no app to ask.
    fn defaults() -> Self {
        Self::from(&crate::app::ServerConfig::default())
    }
}

/// [`server_config_from_pem`], with the transport bounds named rather than
/// assumed.
///
/// The one place QUIC transport bounds are applied, so a value cannot drift away
/// from the setting it came from the way a second copy would.
fn server_config_from_pem_with_limits(
    cert_path: &str,
    key_path: &str,
    limits: TransportLimits,
) -> io::Result<quinn::ServerConfig> {
    let certs = load_certs(cert_path)?;
    let key = load_key(key_path)?;

    let mut tls = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    tls.alpn_protocols = vec![b"h3".to_vec()];

    quic_config(tls, limits)
}

/// Build a QUIC server configuration from your own rustls settings: **the way
/// to require client certificates over HTTP/3**.
///
/// ALPN is replaced with `h3`, so one [`rustls::ServerConfig`] can serve TCP
/// through [`tls_config`](crate::AppBuilder::tls_config) and HTTP/3 through
/// this; see [`App::start_with_http3_config`](crate::App::start_with_http3_config).
/// Session resumption is **off**, whatever `tls` says, because a resumed session
/// skips the client verifier; [`allow_tls_resumption`](crate::AppBuilder::allow_tls_resumption)
/// keeps your settings. The transport bounds come from `app`, as [`serve`]'s do.
///
/// [`Call::peer_certificates`](crate::Call::peer_certificates) is `None` over
/// HTTP/3: the verifier's verdict is all there is.
///
/// ```no_run
/// use churust_core::{http3, rustls, Churust};
/// use std::sync::Arc;
///
/// # async fn run(tls: rustls::ServerConfig) -> std::io::Result<()> {
/// // `tls` carries your certificate and client verifier.
/// let tls = Arc::new(tls);
/// let app = Churust::server().tls_config(tls.clone()).build();
/// let quic = http3::server_config_from_rustls(&app, tls)?;
/// // TCP and HTTP/3, the same client verification, one shutdown.
/// app.start_with_http3_config("0.0.0.0:8443".parse().unwrap(), quic)
///     .await
/// # }
/// ```
///
/// # Errors
///
/// If `tls` enables early data (which can be replayed) or does not allow TLS 1.3.
pub fn server_config_from_rustls(
    app: &App,
    tls: Arc<rustls::ServerConfig>,
) -> io::Result<quinn::ServerConfig> {
    if tls.max_early_data_size != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the TLS config enables early data, which can be replayed",
        ));
    }
    let mut tls = rustls::ServerConfig::clone(&tls);
    tls.alpn_protocols = vec![b"h3".to_vec()];
    if !app.tls_resumption() {
        crate::tls::disable_resumption(&mut tls);
    }
    quic_config(tls, TransportLimits::from(app.config()))
}

/// A QUIC config for `tls`, held to `limits`.
fn quic_config(
    tls: rustls::ServerConfig,
    limits: TransportLimits,
) -> io::Result<quinn::ServerConfig> {
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(quic));

    // Bound the connection's life, not just the request's. A permit is held for
    // as long as the QUIC connection lives, and quinn's default idle timeout is
    // negotiated with the peer — so a client that opens a connection and then
    // says nothing at all, or answers one request and lingers, pinned a
    // `max_connections` slot indefinitely. Neither case involves a request, so
    // no request-level deadline can reach them.
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(idle_timeout(limits.idle_ms)?));
    // Bidirectional only: an HTTP/3 request arrives on a bidi stream, and the
    // unidirectional ones carry control and QPACK data rather than requests, so
    // a request-concurrency setting is not the right bound for them.
    transport.max_concurrent_bidi_streams(limits.max_streams);
    // What a peer can make this process buffer, until `widen`.
    transport.stream_receive_window(STREAM_WINDOW.into());
    transport.receive_window(SMALL_WINDOW.into());
    transport.send_window(SMALL_WINDOW.into());
    transport.max_concurrent_uni_streams(MAX_UNI_STREAMS.into());
    config.incoming_buffer_size_total(INCOMING_BUFFER);
    // No datagrams are read.
    transport.datagram_receive_buffer_size(None);
    // Keeps a connection with a slow handler from idling out; the server
    // closes unused ones itself.
    transport.keep_alive_interval(Some(Duration::from_millis(limits.idle_ms / 2)));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Serve `app` over HTTP/3 on `addr` until Ctrl-C or, on Unix, SIGTERM, then
/// drain: the counterpart of [`App::start`](crate::App::start).
///
/// A handler that has started runs to completion, whatever the client does.
/// Shutdown waits for it up to `shutdown_timeout_ms`.
///
/// # Signals
///
/// This and every other entry point that stops on a signal installs process-wide
/// SIGINT and SIGTERM handlers, which **stay after it returns**: the signals no
/// longer terminate the process by themselves. The `_with_shutdown` forms
/// install none.
///
/// The app's settings apply: `keep_alive_ms` closes a connection with no active
/// request, `header_read_timeout_ms` abandons a request whose headers do not
/// finish, `write_timeout_ms` resets a response the peer stops taking, and
/// `h2_max_concurrent_streams` limits requests per connection.
///
/// # Errors
///
/// If the app has a [`tls_config`](crate::AppBuilder::tls_config) (the paths
/// here would ignore its certificates and client verification; use
/// [`server_config_from_rustls`] and [`serve_with_config`]), if the certificate or
/// key cannot be loaded or is rejected, if `keep_alive_ms` is too large for a
/// QUIC idle timeout, or if the UDP socket cannot be bound.
pub async fn serve(app: App, addr: SocketAddr, cert_path: &str, key_path: &str) -> io::Result<()> {
    serve_with_shutdown(app, addr, cert_path, key_path, shutdown_signal()).await
}

/// [`serve`], stopping when `shutdown` resolves instead of on a signal.
///
/// # Errors
///
/// As [`serve`].
pub async fn serve_with_shutdown<F>(
    app: App,
    addr: SocketAddr,
    cert_path: &str,
    key_path: &str,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let server = bind_from_pem(&app, addr, cert_path, key_path)?;
    server.serve_with_shutdown(app, shutdown).await;
    Ok(())
}

/// Serve `app` over HTTP/3 with an already-built QUIC configuration, until
/// Ctrl-C or SIGTERM.
///
/// The transport is used as given. The app's deadlines still apply, but a
/// [`tls_config`](crate::AppBuilder::tls_config) does not: who may connect is
/// decided by `config` alone, and a warning says so. Build `config` with
/// [`server_config_from_rustls`] to verify clients: one built by hand keeps
/// rustls' session resumption, which skips the verifier.
///
/// # Errors
///
/// If the UDP socket cannot be bound.
pub async fn serve_with_config(
    app: App,
    addr: SocketAddr,
    config: quinn::ServerConfig,
) -> io::Result<()> {
    Http3Server::bind(addr, config)?.serve(app).await;
    Ok(())
}

fn bind_from_pem(
    app: &App,
    addr: SocketAddr,
    cert_path: &str,
    key_path: &str,
) -> io::Result<Http3Server> {
    if app.tls_config().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "this app has a tls_config, which HTTP/3 certificate paths would ignore, \
             client verification included: use http3::server_config_from_rustls \
             with http3::serve_with_config",
        ));
    }
    let limits = TransportLimits::from(app.config());
    let config = server_config_from_pem_with_limits(cert_path, key_path, limits)?;
    Http3Server::bind(addr, config)
}

impl App {
    /// [`start`](App::start), plus HTTP/3 on `addr`: both transports stop on the
    /// same Ctrl-C or SIGTERM and this returns once both have drained.
    ///
    /// # Errors
    ///
    /// As [`start`](App::start) and [`http3::serve`](crate::http3::serve).
    pub async fn start_with_http3(
        self,
        addr: SocketAddr,
        cert_path: &str,
        key_path: &str,
    ) -> io::Result<()> {
        self.start_with_http3_and_shutdown(addr, cert_path, key_path, shutdown_signal())
            .await
    }

    /// [`start_with_http3`](App::start_with_http3), stopping when `shutdown`
    /// resolves instead of on a signal.
    ///
    /// # Errors
    ///
    /// As [`start_with_http3`](App::start_with_http3).
    pub async fn start_with_http3_and_shutdown<F>(
        self,
        addr: SocketAddr,
        cert_path: &str,
        key_path: &str,
        shutdown: F,
    ) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let h3 = bind_from_pem(&self, addr, cert_path, key_path)?;
        both(self, h3, shutdown).await
    }

    /// [`start_with_http3`](App::start_with_http3) with a QUIC configuration of
    /// your own, from
    /// [`server_config_from_rustls`]
    /// for client certificates. TCP keeps the app's TLS settings.
    ///
    /// # Errors
    ///
    /// As [`start`](App::start), or if the UDP socket cannot be bound.
    pub async fn start_with_http3_config(
        self,
        addr: SocketAddr,
        config: quinn::ServerConfig,
    ) -> io::Result<()> {
        self.start_with_http3_config_and_shutdown(addr, config, shutdown_signal())
            .await
    }

    /// [`start_with_http3_config`](App::start_with_http3_config), stopping when
    /// `shutdown` resolves instead of on a signal.
    ///
    /// # Errors
    ///
    /// As [`start_with_http3_config`](App::start_with_http3_config).
    pub async fn start_with_http3_config_and_shutdown<F>(
        self,
        addr: SocketAddr,
        config: quinn::ServerConfig,
        shutdown: F,
    ) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let h3 = Http3Server::bind(addr, config)?;
        both(self, h3, shutdown).await
    }
}

/// TCP and HTTP/3 until `shutdown`.
async fn both<F>(app: App, h3: Http3Server, shutdown: F) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (stop, stopped) = watch::channel(false);
    let wait = |mut stopped: watch::Receiver<bool>| async move {
        let _ = stopped.wait_for(|fired| *fired).await;
    };
    let tcp = app.clone().start_with_shutdown(wait(stopped.clone()));
    let h3 = async {
        h3.serve_with_shutdown(app, wait(stopped)).await;
        Ok(())
    };
    let signal = async {
        shutdown.await;
        let _ = stop.send(true);
    };
    // An error from TCP (it could not bind) ends all three.
    let both = async { tokio::try_join!(tcp, h3).map(drop) };
    tokio::pin!(both);
    tokio::select! {
        done = &mut both => done,
        _ = signal => both.await,
    }
}

/// A bound QUIC listener, not yet serving.
///
/// Binding and serving are separate steps so the port can be read back before
/// anything is accepted. That matters for the ordinary case of binding port 0
/// and telling something else where to connect, and it is what lets a test know
/// the address without racing the server.
pub struct Http3Server {
    endpoint: quinn::Endpoint,
    budget: Arc<Budget>,
}

impl std::fmt::Debug for Http3Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http3Server")
            .field("local_addr", &self.endpoint.local_addr().ok())
            .finish_non_exhaustive()
    }
}

impl Http3Server {
    /// Bind a UDP socket for QUIC without serving yet.
    ///
    /// # Errors
    ///
    /// If the socket cannot be bound.
    pub fn bind(addr: SocketAddr, config: quinn::ServerConfig) -> io::Result<Self> {
        Ok(Self {
            endpoint: quinn::Endpoint::server(config, addr)?,
            budget: Budget::new(budget::CONNECTIONS, budget::RESPONSES),
        })
    }

    /// The address actually bound, which is what resolves a port of 0.
    ///
    /// # Errors
    ///
    /// If the socket cannot report its address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Accept connections and serve them through `app` until Ctrl-C or, on
    /// Unix, SIGTERM, then drain.
    pub async fn serve(self, app: App) {
        self.serve_with_shutdown(app, shutdown_signal()).await;
    }

    /// Serve until `shutdown` resolves, then drain: refuse new connections,
    /// send GOAWAY, and wait up to `shutdown_timeout_ms` for running handlers
    /// and unacknowledged responses.
    ///
    /// The [`tls_config`](crate::AppBuilder::tls_config) of `app` is not used:
    /// who may connect was decided by the configuration given to
    /// [`bind`](Self::bind), and a warning says so.
    ///
    /// No signal handler is installed.
    pub async fn serve_with_shutdown<F>(self, app: App, shutdown: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if app.tls_config().is_some() {
            tracing::warn!(
                "http3 does not use the app's tls_config: who may connect is decided by the \
                 quinn::ServerConfig alone (see http3::server_config_from_rustls)"
            );
        }
        let grace = app.config().shutdown_timeout_ms;
        let drain = Drain::new();
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            _ = &mut shutdown => {}
            _ = accept_loop(app, &self.endpoint, &self.budget, &drain) => {}
        }
        // New connections are refused from here on.
        self.endpoint.set_server_config(None);
        drain.wait(grace).await;
        self.endpoint
            .close(h3_code(h3::error::Code::H3_NO_ERROR), b"shutting down");
        // Lets the close reach the peers before the process exits.
        let _ = tokio::time::timeout(GOAWAY_LINGER, self.endpoint.wait_idle()).await;
    }
}

fn h3_code(code: h3::error::Code) -> quinn::VarInt {
    quinn::VarInt::from_u64(code.value()).unwrap_or(quinn::VarInt::MAX)
}

/// Accept QUIC connections until the endpoint closes.
async fn accept_loop(app: App, endpoint: &quinn::Endpoint, budget: &Arc<Budget>, drain: &Drain) {
    // The same connection budget the TCP engine applies. Without it, enabling
    // http3 opted a deployment out of `max_connections` entirely — and
    // `advertise_http3` actively steers clients here.
    let slots = crate::engine::semaphore(app.config().max_connections);
    // A QUIC handshake is a TLS 1.3 handshake, so the TCP budget and deadline
    // apply, eviction of stalled ones included.
    let handshakes = (app.config().max_tls_handshakes > 0)
        .then(|| crate::handshake::Budget::new(app.config().max_tls_handshakes));
    let handshake_timeout = (app.config().tls_handshake_timeout_ms > 0)
        .then(|| Duration::from_millis(app.config().tls_handshake_timeout_ms));

    while let Some(incoming) = endpoint.accept().await {
        // A source address is free to forge. Until the peer has echoed a token
        // back from it, it gets a Retry and holds neither budget below.
        if !incoming.remote_address_validated() {
            // Cannot fail: an unvalidated address has not been retried yet.
            let _ = incoming.retry();
            continue;
        }
        let app = app.clone();
        // Taken before accepting, so excess load waits in QUIC's own queue
        // rather than as memory in this process. Held for the connection's
        // life by the task below.
        let permit = match &slots {
            Some(sem) => sem.clone().acquire_owned().await.ok(),
            None => None,
        };
        let handshakes = handshakes.clone();
        let memory = budget.clone();
        let mut token = drain.token();
        // One task per connection, like the TCP engine: a slow peer must not
        // hold up the accept loop.
        tokio::spawn(async move {
            let _permit = permit;

            // Queueing for the handshake budget and performing the handshake
            // are one timed step, as on TCP: no peer holds a connection permit
            // for longer than this without having proved it can speak TLS.
            let queue_and_shake = async {
                let Some(budget) = handshakes else {
                    return incoming.await.ok();
                };
                // Released when this block ends, before any request is served.
                let (_slot, evicted) = budget.admit().await?;
                tokio::select! {
                    done = incoming => done
                        .map_err(|e| tracing::debug!(error = %e, "http3 handshake failed"))
                        .ok(),
                    _ = evicted => None,
                }
            };
            let timed = async {
                match handshake_timeout {
                    Some(limit) => tokio::time::timeout(limit, queue_and_shake)
                        .await
                        .ok()
                        .flatten(),
                    None => queue_and_shake.await,
                }
            };
            // Nothing has been asked yet, so shutdown simply drops it.
            let connection = tokio::select! {
                done = timed => done,
                _ = fired(&mut token.signal) => return,
            };
            let Some(connection) = connection else {
                return;
            };
            if let Err(e) = serve_connection(app, connection, &memory, token).await {
                tracing::debug!(error = %e, "http3 connection ended");
            }
        });
    }
}

/// Resolves once shutdown has been signalled. Returns nothing, so that no
/// borrow of the channel is held across the caller's next await.
async fn fired(signal: &mut watch::Receiver<bool>) {
    let _ = signal.wait_for(|fired| *fired).await;
}

/// Resolves once the connection has sent, or is about to send, its GOAWAY.
async fn shutting(load: &mut watch::Receiver<Load>) {
    let _ = load.wait_for(|l| l.closed).await;
}

/// The request streams a connection is working on.
#[derive(Clone, Copy)]
struct Load {
    /// Accepted, headers not yet read.
    pending: usize,
    /// Headers read, response not yet written.
    active: usize,
    /// When `active` last reached zero.
    idle_since: Instant,
    /// Closing, for shutdown or for being idle: nothing more is dispatched.
    closed: bool,
}

/// One request stream's place in [`Load`].
struct Busy {
    load: watch::Sender<Load>,
    active: bool,
}

impl Busy {
    fn new(load: &watch::Sender<Load>) -> Self {
        load.send_modify(|l| l.pending += 1);
        Self {
            load: load.clone(),
            active: false,
        }
    }

    /// Count the request as active. `false` if the connection began closing
    /// first, so it must not be dispatched.
    fn headers_read(&mut self) -> bool {
        self.load.send_if_modified(|l| {
            if !l.closed {
                self.active = true;
                l.pending -= 1;
                l.active += 1;
            }
            self.active
        })
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let active = self.active;
        self.load.send_modify(|l| {
            if !active {
                l.pending -= 1;
                return;
            }
            l.active -= 1;
            if l.active == 0 {
                l.idle_since = Instant::now();
            }
        });
    }
}

/// Wait until the peer has acknowledged everything written so far. Closing a
/// QUIC connection discards what is still unacknowledged.
///
/// A send window of one byte admits a write only when nothing is buffered, so
/// the byte written here (a reserved stream type, which a peer ignores) goes
/// through once all the rest has been acknowledged. Gives up on a peer that
/// takes less than [`WRITE_PIECE`] in `patience_ms`.
async fn flush(connection: &quinn::Connection, patience_ms: u64) {
    connection.set_send_window(1);
    let barrier = async {
        if let Ok(mut stream) = connection.open_uni().await {
            let _ = stream.write_all(&[0x21]).await;
        }
    };
    tokio::pin!(barrier);
    let mut sent = connection.stats().udp_tx.bytes;
    loop {
        tokio::select! {
            _ = &mut barrier => return,
            _ = tokio::time::sleep(Duration::from_millis(patience_ms)) => {
                let now = connection.stats().udp_tx.bytes;
                if now - sent < WRITE_PIECE as u64 {
                    return;
                }
                sent = now;
            }
        }
    }
}

/// Run one QUIC connection's request streams through the pipeline.
///
/// Ends when the peer leaves, or after a GOAWAY: sent on shutdown, and when the
/// connection has had no active request for `keep_alive_ms`.
async fn serve_connection(
    app: App,
    connection: quinn::Connection,
    budget: &Arc<Budget>,
    mut token: DrainToken,
) -> Result<(), BoxError> {
    // Also over a configuration built by hand, where only the credit already
    // advertised is the builder's.
    connection.set_receive_window(SMALL_WINDOW.into());
    connection.set_send_window(SMALL_WINDOW.into());
    let account = budget.join(
        connection.remote_address().ip(),
        CONNECTION_STATE + 2 * SMALL_WINDOW as usize,
    );
    let wide = Arc::new(OnceLock::new());
    // The peer address, which the TCP engine seeds and this path did not — so
    // `Call::peer_addr` was `None` and anything keying on it (rate limiting,
    // audit logs, IP allowlists) treated the entire h3 fleet as one client.
    let peer = connection.remote_address();
    // Kept beside h3, which takes the connection over, to see it close.
    let quic = connection.clone();
    // QUIC has no "answer and close", so `0` keeps the default, as for the
    // transport's own idle timeout.
    let keep_alive = Duration::from_millis(idle_ms_for(app.config().keep_alive_ms));
    let header_timeout = app.config().header_read_timeout_ms;
    let write_timeout = app.config().write_timeout_ms;
    // Waits on the peer at the end of the connection are bounded even with
    // `write_timeout_ms = 0`.
    let patience = match write_timeout {
        0 => idle_ms_for(app.config().keep_alive_ms),
        ms => ms,
    };

    // h3's default `max_field_section_size` is `VarInt::MAX`, i.e. no bound on
    // a header block at all, where the TCP engine caps HTTP/1 headers by count
    // and HTTP/2 by encoded size. Reuse the HTTP/2 knob: it asks the same
    // question of the same kind of header block.
    let mut builder = h3::server::builder();
    builder.max_field_section_size(app.config().h2_max_header_list_size as u64);
    // Twice the decoded limit: an encoded block is rarely the longer of the two,
    // and one a little over still gets its `431`.
    let max_head = 2 * u64::from(app.config().h2_max_header_list_size);
    // A peer that grants no streams for the settings must not hold the
    // connection either. A shutdown gives it a moment to finish, so that there
    // is a GOAWAY to send.
    let too_late = async {
        fired(&mut token.signal).await;
        tokio::time::sleep(GOAWAY_LINGER).await;
    };
    let mut h3 = tokio::select! {
        built = tokio::time::timeout(
            keep_alive,
            builder.build(conn::Connection::<Bytes>::new(connection, max_head, account.clone())),
        ) => built??,
        _ = too_late => return Ok(()),
        // Nothing has been asked yet.
        _ = account.evicted() => return Ok(()),
    };

    // Handlers this connection may have running. The QUIC stream limit is not
    // enough: a `408` releases the stream while its handler goes on.
    let handlers = crate::engine::semaphore(app.config().h2_max_concurrent_streams as usize);
    let (load, mut watched) = watch::channel(Load {
        pending: 0,
        active: 0,
        idle_since: Instant::now(),
        closed: false,
    });
    let mut closing = false;
    let mut draining = token.signal.clone();

    loop {
        let now = *watched.borrow_and_update();
        if closing && now.pending == 0 && now.active == 0 {
            break;
        }
        let idle = async {
            match now.idle_since.checked_add(keep_alive) {
                Some(at) if now.active == 0 => tokio::time::sleep_until(at).await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            accepted = h3.accept(), if closing || now.pending < MAX_UNRESOLVED => {
                // The peer sent GOAWAY and its requests are done.
                let Some(resolver) = accepted? else { break };
                let app = app.clone();
                let handlers = handlers.clone();
                let quic = quic.clone();
                // No room: dropping the resolver rejects the request.
                let Some(state) = account.charge(STREAM_STATE) else { continue };
                let mut busy = Busy::new(&load);
                let memory = Memory {
                    account: account.clone(),
                    wide: wide.clone(),
                };
                let mut closed = load.subscribe();
                // Taken here so that the drain counts a handler from the start.
                let tracker = token.tracker();
                // One task per request: h3 multiplexes streams on one
                // connection, so a stream whose headers never arrive, or a slow
                // handler, must not block the others.
                tokio::spawn(async move {
                    let _state = state;
                    // Dropping the resolver rejects the stream, so a deadline or
                    // a closing connection here leaks nothing. An error is
                    // scoped to this stream: h3 records a connection-fatal one
                    // on the shared state, and the next `accept` returns it.
                    let resolve = async {
                        let resolve = resolver.resolve_request();
                        if header_timeout > 0 {
                            tokio::time::timeout(Duration::from_millis(header_timeout), resolve)
                                .await
                        } else {
                            Ok(resolve.await)
                        }
                    };
                    let resolved = tokio::select! {
                        biased;
                        _ = shutting(&mut closed) => return,
                        resolved = resolve => resolved,
                    };
                    let (request, mut stream) = match resolved {
                        Ok(Ok(pair)) => pair,
                        Ok(Err(e)) => {
                            tracing::debug!(error = %e, "http3 request headers failed");
                            return;
                        }
                        Err(_) => {
                            tracing::debug!("http3 request headers timed out");
                            return;
                        }
                    };
                    if !busy.headers_read() {
                        stream.stop_stream(h3::error::Code::H3_REQUEST_REJECTED);
                        return;
                    }
                    let served = serve_request(
                        app, request, stream, peer, handlers, quic, closed, tracker, memory,
                    );
                    if let Err(e) = served.await {
                        tracing::debug!(error = %e, "http3 request failed");
                    }
                });
            }
            _ = watched.changed() => {}
            // Nothing was ever dispatched here and the room is needed: a
            // GOAWAY, every request rejected, and no long goodbye.
            _ = account.evicted() => {
                load.send_modify(|l| l.closed = true);
                let goodbye = async {
                    if h3.shutdown(0).await.is_ok() {
                        // Lets the request tasks reset their streams.
                        let _ = watched.wait_for(|l| l.pending == 0).await;
                        flush(&quic, patience).await;
                    }
                };
                let _ = tokio::time::timeout(EVICT_LINGER, goodbye).await;
                return Ok(());
            }
            // Idle, or idle enough to make room: the same graceful close.
            _ = async { tokio::select! { _ = idle => {}, _ = account.retired() => {} } }, if !closing => {
                // Unless a request became active meanwhile. One whose headers
                // are still unread does not keep the connection.
                let close = load.send_if_modified(|l| {
                    l.closed = l.active == 0;
                    l.closed
                });
                if close {
                    closing = true;
                    within_write_timeout(patience, h3.shutdown(0)).await??;
                }
            }
            _ = fired(&mut draining), if !closing => {
                closing = true;
                // What has not been dispatched by now never will be.
                load.send_modify(|l| l.closed = true);
                within_write_timeout(patience, h3.shutdown(0)).await??;
            }
        }
    }

    // Dropping `h3` closes the connection at once, so it waits for the peer to
    // have everything, and then for the peer to close by itself.
    flush(&quic, patience).await;
    let _ = tokio::time::timeout(GOAWAY_LINGER, quic.closed()).await;
    drop(h3);
    Ok(())
}

/// A connection's standing with the server's memory budget.
struct Memory {
    account: budget::Account,
    /// Set once its windows have been widened.
    wide: Arc<OnceLock<tokio::sync::OwnedSemaphorePermit>>,
}

impl Memory {
    /// Give the connection [`LARGE_WINDOW`], if one of the few is free. Kept
    /// for its life: credit once advertised cannot be taken back.
    fn widen(&self, connection: &quinn::Connection) {
        if self.wide.get().is_some() {
            return;
        }
        if let Some(leave) = self.account.widen() {
            let _ = self.wide.set(leave);
            connection.set_receive_window(LARGE_WINDOW.into());
            connection.set_send_window(LARGE_WINDOW.into());
        }
    }
}

/// Bound one write by `write_timeout_ms`; `0` leaves it unbounded.
async fn within_write_timeout<F: Future>(ms: u64, write: F) -> io::Result<F::Output> {
    if ms == 0 {
        return Ok(write.await);
    }
    tokio::time::timeout(Duration::from_millis(ms), write)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write_timeout_ms elapsed"))
}

/// The sending half of a request stream.
///
/// Dropped before [`finish`](Reply::finish) succeeds — an error, a write
/// timeout, a panic in the response body — it resets the stream. quinn would
/// otherwise finish it on drop, and a truncated body would look complete.
struct Reply<S: h3::quic::SendStream<Bytes>> {
    stream: h3::server::RequestStream<S, Bytes>,
    write_timeout_ms: u64,
    finished: bool,
}

impl<S: h3::quic::SendStream<Bytes>> Reply<S> {
    async fn head(&mut self, head: http::Response<()>) -> Result<(), BoxError> {
        let write = self.stream.send_response(head);
        within_write_timeout(self.write_timeout_ms, write).await??;
        Ok(())
    }

    async fn data(&mut self, mut bytes: Bytes) -> Result<(), BoxError> {
        while !bytes.is_empty() {
            let piece = bytes.split_to(bytes.len().min(WRITE_PIECE));
            let write = self.stream.send_data(piece);
            within_write_timeout(self.write_timeout_ms, write).await??;
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), BoxError> {
        let write = self.stream.finish();
        within_write_timeout(self.write_timeout_ms, write).await??;
        self.finished = true;
        Ok(())
    }
}

impl<S: h3::quic::SendStream<Bytes>> Drop for Reply<S> {
    fn drop(&mut self) {
        if !self.finished {
            self.stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
        }
    }
}

/// Answer one HTTP/3 request.
///
/// Admission as on TCP: the declared size, the connection's place and the
/// server's, all before any of the body is read. The body then streams to the
/// pipeline, so authentication and per-route limits apply to it as they do
/// there.
#[allow(clippy::too_many_arguments)]
async fn serve_request<S>(
    app: App,
    request: Request<()>,
    stream: h3::server::RequestStream<S, Bytes>,
    peer: SocketAddr,
    handlers: Option<Arc<tokio::sync::Semaphore>>,
    connection: quinn::Connection,
    mut closing: watch::Receiver<Load>,
    tracker: Tracker,
    memory: Memory,
) -> Result<(), BoxError>
where
    S: h3::quic::BidiStream<Bytes> + 'static,
    S::SendStream: Send + 'static,
    S::RecvStream: Send + 'static,
{
    let (send, mut recv) = stream.split();
    let mut reply = Reply {
        stream: send,
        write_timeout_ms: app.config().write_timeout_ms,
        finished: false,
    };
    let (parts, _) = request.into_parts();
    let max_body = app.config().max_body_bytes;

    // RFC 9114 §4.2: a message carrying a connection-specific field must be
    // treated as malformed. Checked before the body is judged for size, because a
    // malformed message is not a request whose length is worth an opinion.
    //
    // The reason this is a refusal and not a strip, when the response path
    // strips: a `Transfer-Encoding` on an inbound h3 request is a framing claim
    // on a transport that already frames the body itself, and quietly ignoring it
    // is how the same bytes come to mean two different things to a proxy in front
    // and this server behind. The TCP path refuses the HTTP/1.1 version of that
    // disagreement for the same reason.
    if let Some(field) = connection_specific_field(&parts.headers) {
        tracing::debug!(
            field,
            "rejected an http3 request with a connection-specific field"
        );
        return send_status(&app, &mut reply, StatusCode::BAD_REQUEST).await;
    }

    // As on TCP: every Content-Length the same, and digits only.
    let Ok(declared) = content_length(&parts.headers) else {
        return send_status(&app, &mut reply, StatusCode::BAD_REQUEST).await;
    };

    // Refuse a body the client has already declared too large, before a byte of
    // it is read — the same check the TCP path makes for the same reason.
    if declared.is_some_and(|declared| declared > max_body as u64) {
        return send_status(&app, &mut reply, StatusCode::PAYLOAD_TOO_LARGE).await;
    }

    // One deadline for the wait, the body and the handler.
    let deadline = crate::run::deadline(app.config().request_timeout_ms);

    // The connection's own place first. h3 does not report a STOP_SENDING, so a
    // client that only stops listening after its upload arrived is not seen.
    let place = match handlers {
        Some(handlers) => {
            let wait = async {
                match deadline {
                    Some(at) => tokio::time::timeout_at(at, handlers.acquire_owned()).await,
                    None => Ok(handlers.acquire_owned().await),
                }
            };
            let waited = tokio::select! {
                // A closed connection has no one left to answer.
                _ = connection.closed() => return Ok(()),
                // Not dispatched, so the client may retry it elsewhere.
                _ = shutting(&mut closing) => {
                    reply.stream.stop_stream(h3::error::Code::H3_REQUEST_REJECTED);
                    reply.finished = true;
                    return Ok(());
                }
                waited = wait => waited,
            };
            match waited {
                // Only fails on a closed semaphore, and nothing closes these.
                Ok(place) => place.ok(),
                Err(_) => {
                    return send_status(&app, &mut reply, StatusCode::REQUEST_TIMEOUT).await;
                }
            }
        }
        None => None,
    };

    let total = match app.requests().map(|r| r.try_acquire_owned()) {
        Some(Ok(total)) => Some(total),
        Some(Err(_)) => {
            crate::engine::warn_full();
            return send_status(&app, &mut reply, StatusCode::SERVICE_UNAVAILABLE).await;
        }
        None => None,
    };

    // The last point at which memory can refuse it: once dispatched, nothing
    // is taken back.
    let Some(reserved) = memory.account.admit() else {
        reply
            .stream
            .stop_stream(h3::error::Code::H3_REQUEST_REJECTED);
        reply.finished = true;
        return Ok(());
    };

    // A request its client reset while it was queued never starts. This looks
    // only at what has already arrived.
    let first = match recv.recv_data().now_or_never() {
        Some(Err(e)) => {
            tracing::debug!(error = %e, "http3 request was reset before it was dispatched");
            return Ok(());
        }
        Some(Ok(chunk)) => Some(chunk.map(|mut c| c.copy_to_bytes(c.remaining()))),
        None => None,
    };

    let small = u64::from(SMALL_WINDOW);
    let empty = matches!(first, Some(None));
    if !empty && declared.is_none_or(|n| n > small) {
        memory.widen(&connection);
    }

    let reset = Arc::new(AtomicBool::new(false));
    let body = body_stream(recv, first, max_body, declared, reset.clone());
    let upload = Arc::new(crate::engine::Upload {
        answered: AtomicBool::new(false),
        chunks: std::sync::Mutex::new(Some(body)),
    });
    let body = match deadline {
        Some(at) => crate::engine::until(upload.clone(), at),
        None => {
            let chunks = upload.chunks.lock().ok().and_then(|mut slot| slot.take());
            chunks.unwrap_or_else(|| Box::pin(futures_util::stream::empty()))
        }
    };

    let mut extensions = http::Extensions::new();
    extensions.insert(crate::call::PeerAddr(peer));

    // Carry the authority across in the `Host` field, because `normalise_uri`
    // below is about to drop it.
    //
    // `Call::host` reads the URI authority first and the `Host` field only as a
    // fallback (`call.rs`), and HTTP/3 replaced the field with the `:authority`
    // pseudo-header, which arrives in the URI. Normalising to origin form
    // therefore removed the only signal there was: `Call::host` answered `None`
    // over h3, so `guard::host` matched nothing and a host-scoped route was
    // either a silent 404 or — with an unguarded sibling on the same method and
    // path, which is the ordinary virtual-host shape — served by the wrong
    // handler. `guard.rs` documents this same failure as a fixed HTTP/2
    // regression; on this transport it had come back.
    //
    // Seeding the field rather than keeping the authority in the URI is what
    // leaves `normalise_uri`'s own decision intact: a handler still sees the
    // same origin-form target on every transport.
    //
    // `insert`, not `append`: `Call::host` resolves a request carrying both an
    // authority and a `Host` field to the authority, so a stray field must not
    // survive beside the value it is supposed to lose to.
    let mut headers = parts.headers.clone();
    if let Some(authority) = parts.uri.authority() {
        if let Ok(value) = http::HeaderValue::from_str(authority.as_str()) {
            headers.insert(http::header::HOST, value);
        }
    }

    let call = crate::call::Call::new(
        parts.method.clone(),
        normalise_uri(&parts.uri, &parts.method),
        headers,
        Bytes::new(),
    )
    .with_body_stream(body);
    // It may have closed as the place came free.
    if connection.close_reason().is_some() {
        return Ok(());
    }

    // On a task of its own, so that neither the client leaving nor the deadline
    // stops the handler. `Err` has not been through the pipeline; `send_response`
    // hardens it.
    let process = app.clone().process_call(call, extensions);
    let response = match crate::run::run(process, deadline, (place, total, tracker)).await {
        Ok(response) => {
            upload.answered.store(true, Ordering::Relaxed);
            response
        }
        Err(status) => {
            // Stops the upload an abandoned handler is no longer going to get.
            if let Ok(mut slot) = upload.chunks.lock() {
                slot.take();
            }
            crate::response::Response::text(status.canonical_reason().unwrap_or_default())
                .with_status(status)
        }
    };

    // The whole response is in memory from now, whether or not it can be sent.
    let _held = match &response.body {
        Body::Bytes(bytes) => Some(memory.account.respond(bytes.len())),
        Body::Stream(_) => None,
    };
    drop(reserved);

    // The client cancelled its upload: a status would claim the server answered
    // a request it never had.
    if reset.load(Ordering::Relaxed) {
        reply
            .stream
            .stop_stream(h3::error::Code::H3_REQUEST_INCOMPLETE);
        return Ok(());
    }

    let size = http_body::Body::size_hint(&response.body);
    if size.upper().is_none_or(|n| n > small) {
        memory.widen(&connection);
    }

    let head_only = parts.method == Method::HEAD;
    send_response(&app, &mut reply, response, head_only, &memory.account).await
}

/// The request's `Content-Length`, if it has one.
fn content_length(headers: &HeaderMap) -> Result<Option<u64>, ()> {
    let mut values = headers.get_all(http::header::CONTENT_LENGTH).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    let digits = !first.is_empty() && first.as_bytes().iter().all(u8::is_ascii_digit);
    if !digits || values.any(|other| other != first) {
        return Err(());
    }
    let parsed = first.to_str().ok().and_then(|v| v.parse().ok());
    parsed.map(Some).ok_or(())
}

/// The request body as the pipeline reads it, held to `max_body` and to the
/// request's own `Content-Length`.
///
/// A body cut short is an error, never a shorter body. `reset` records that the
/// stream itself failed.
fn body_stream<R>(
    recv: h3::server::RequestStream<R, Bytes>,
    first: Option<Option<Bytes>>,
    max_body: usize,
    declared: Option<u64>,
    reset: Arc<AtomicBool>,
) -> crate::call::BodyStream
where
    R: h3::quic::RecvStream + Send + 'static,
{
    use futures_util::StreamExt;
    let state = Some((recv, first, 0usize));
    let chunks = futures_util::stream::unfold(state, move |state| {
        let reset = reset.clone();
        async move {
            let (mut recv, first, seen) = state?;
            let mut next = match first {
                Some(read) => Ok(read),
                None => recv
                    .recv_data()
                    .await
                    .map(|c| c.map(|mut c| c.copy_to_bytes(c.remaining()))),
            };
            // h3 ends the body at a second HEADERS frame and reads no further,
            // so read on: anything after the trailers is an error, not silence.
            if matches!(next, Ok(None)) {
                if let Err(e) = recv.recv_trailers().await {
                    next = Err(e);
                }
            }
            let error = match next {
                Ok(Some(chunk)) => {
                    let seen = seen.saturating_add(chunk.len());
                    if seen <= max_body {
                        return Some((Ok(chunk), Some((recv, None, seen))));
                    }
                    crate::Error::new(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
                }
                // `!=` rather than `<`: a body longer than declared is the
                // request-smuggling shape.
                Ok(None) if declared.is_some_and(|n| n != seen as u64) => {
                    crate::Error::bad_request("request body did not match its content-length")
                }
                Ok(None) => return None,
                Err(e) => {
                    reset.store(true, Ordering::Relaxed);
                    crate::Error::bad_request(format!("error reading request body: {e}"))
                }
            };
            Some((Err(error), None))
        }
    });
    // Fused: `unfold` panics when polled again after it has ended.
    Box::pin(chunks.fuse())
}

/// Answer with a bare status and nothing else, hardened like any other reply.
///
/// The refusals above are composed here rather than in the pipeline, which is
/// why they need their own call to `apply_security_headers`: the middleware
/// that would otherwise add them never runs for a request that was never
/// dispatched. Funnelled through one function so the next refusal added to
/// `serve_request` cannot forget.
async fn send_status<S>(app: &App, reply: &mut Reply<S>, status: StatusCode) -> Result<(), BoxError>
where
    S: h3::quic::SendStream<Bytes>,
{
    let mut response = http::Response::builder().status(status).body(())?;
    app.apply_security_headers(response.headers_mut(), true);
    reply.head(response).await?;
    reply.finish().await
}

/// HTTP/3 always carries an absolute-form target, TCP requests usually do not.
///
/// The router matches on the path, and `Call::path` reads it off the URI, so
/// both forms already work. What differs is what a handler sees when it prints
/// the URI, and an absolute form there would be a gratuitous difference between
/// transports. `CONNECT` and `OPTIONS *` are left alone: their target is not a
/// path and rewriting it would destroy the request.
fn normalise_uri(uri: &Uri, method: &Method) -> Uri {
    if method == Method::CONNECT || uri.path() == "*" {
        return uri.clone();
    }
    let Some(path_and_query) = uri.path_and_query() else {
        return uri.clone();
    };
    path_and_query
        .as_str()
        .parse()
        .unwrap_or_else(|_| uri.clone())
}

/// Write a [`Response`](crate::Response) out over an h3 stream.
async fn send_response<S>(
    app: &App,
    reply: &mut Reply<S>,
    response: crate::Response,
    head_only: bool,
    account: &budget::Account,
) -> Result<(), BoxError>
where
    S: h3::quic::SendStream<Bytes>,
{
    let mut builder = http::Response::builder().status(response.status);
    if let Some(headers) = builder.headers_mut() {
        *headers = sanitise(response.headers);
        // `true`, which only this module is in a position to assert.
        // QUIC has no plaintext mode — `server_config_from_pem` pins TLS 1.3,
        // and a connection that negotiated anything but `h3` never gets here —
        // so a response written to this stream is encrypted whatever
        // `AppBuilder::tls` was told. The pipeline cannot know that: it runs
        // the same code on every transport and reads a builder field that
        // `http3::serve` has no way to set, since it is handed the certificate
        // as an argument and the `App` is already built. The result was that
        // the one transport where TLS is mandatory was the one that never sent
        // HSTS.
        //
        // Widening the gate, not bypassing what is behind it: `hsts(None)` and
        // `without_security_headers` are still obeyed, and a handler that set
        // the header keeps its own value.
        //
        // Most of what this adds is already there — the pipeline's own
        // middleware ran for anything routed — but a response the pipeline
        // never produced (the `408` from an expired deadline just above)
        // arrives with nothing, and that is the second reason this is here
        // rather than in `serve_request`'s happy path.
        app.apply_security_headers(headers, true);
    }
    reply.head(builder.body(())?).await?;

    if !head_only {
        match response.body {
            Body::Bytes(bytes) => reply.data(bytes).await?,
            Body::Stream(mut chunks) => {
                use futures_util::StreamExt;
                // Forwarded chunk by chunk, so a streamed response stays
                // streamed. An error, like a panic, leaves `reply` unfinished,
                // which resets the stream.
                while let Some(chunk) = chunks.next().await {
                    let chunk = chunk?;
                    let _held = account.respond(chunk.len());
                    reply.data(chunk).await?;
                }
            }
        }
    }

    reply.finish().await
}

/// The fields RFC 9114 §4.2 bans from an HTTP/3 message.
///
/// One list because the rule is symmetric and the two directions are not: a
/// response carrying one of these is stripped, because the handler that set it
/// was probably written for HTTP/1.1 and the alternative is a client rejecting a
/// reply the application meant; a *request* carrying one is refused, because the
/// spec says an endpoint must treat such a message as malformed and the sender is
/// the one that can fix it. Two lists would eventually disagree about which
/// fields those are.
const CONNECTION_SPECIFIC: [&str; 5] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
];

/// Drop headers HTTP/3 forbids.
///
/// RFC 9114 §4.2 bans connection-specific fields, and a `Connection:
/// keep-alive` copied from a handler written for HTTP/1.1 is enough for a
/// conforming client to treat the whole response as malformed.
fn sanitise(mut headers: HeaderMap) -> HeaderMap {
    for name in CONNECTION_SPECIFIC {
        headers.remove(name);
    }
    headers
}

/// Why a request head is malformed under RFC 9114 §4.2, if it is.
///
/// `TE` is the one field on the list that is conditionally allowed: §4.2 permits
/// it when its value is exactly `trailers`, so it is checked separately rather
/// than banned outright.
fn connection_specific_field(headers: &HeaderMap) -> Option<&'static str> {
    for name in CONNECTION_SPECIFIC {
        if headers.contains_key(name) {
            return Some(name);
        }
    }
    let te_is_allowed = headers
        .get_all(http::header::TE)
        .iter()
        .all(|v| v.as_bytes().eq_ignore_ascii_case(b"trailers"));
    (!te_is_allowed).then_some("te")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absolute_target_becomes_origin_form() {
        let uri: Uri = "https://example.com/a/b?x=1".parse().unwrap();
        assert_eq!(
            normalise_uri(&uri, &Method::GET).to_string(),
            "/a/b?x=1",
            "a handler should see the same target on every transport"
        );
    }

    #[test]
    fn an_origin_form_target_is_left_alone() {
        let uri: Uri = "/a/b".parse().unwrap();
        assert_eq!(normalise_uri(&uri, &Method::GET).to_string(), "/a/b");
    }

    #[test]
    fn a_connect_target_is_left_alone() {
        let uri: Uri = "example.com:443".parse().unwrap();
        assert_eq!(
            normalise_uri(&uri, &Method::CONNECT).to_string(),
            "example.com:443"
        );
    }

    #[test]
    fn connection_specific_headers_are_dropped() {
        let mut headers = HeaderMap::new();
        headers.insert("connection", "keep-alive".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("content-type", "text/plain".parse().unwrap());

        let clean = sanitise(headers);
        assert!(clean.get("connection").is_none());
        assert!(clean.get("transfer-encoding").is_none());
        assert_eq!(clean.get("content-type").unwrap(), "text/plain");
    }

    #[test]
    fn a_missing_certificate_is_reported_rather_than_panicking() {
        match server_config_from_pem("/nonexistent/cert.pem", "/nonexistent/key.pem") {
            Ok(_) => panic!("expected an error for missing files"),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        }
    }

    #[test]
    fn a_configured_keep_alive_becomes_the_quic_idle_bound() {
        assert_eq!(idle_ms_for(5_000), 5_000);
    }

    #[test]
    fn a_zero_keep_alive_keeps_the_default_bound() {
        // `0` asks TCP to answer and close. QUIC cannot do that, and the
        // alternative reading — never expire — would let one idle connection
        // hold a `max_connections` slot for good, which is the opposite of what
        // the setting asks for.
        assert_eq!(idle_ms_for(0), DEFAULT_IDLE_MS);
        assert_ne!(idle_ms_for(0), 0);
    }

    #[test]
    fn the_default_bound_agrees_with_the_default_keep_alive() {
        // The two constants live in different files; this is what would notice
        // if one moved without the other.
        assert_eq!(
            DEFAULT_IDLE_MS,
            crate::app::ServerConfig::default().keep_alive_ms
        );
    }

    #[test]
    fn a_configured_stream_limit_becomes_the_quic_bidi_cap() {
        assert_eq!(max_streams_for(100), quinn::VarInt::from_u32(100));
    }

    #[test]
    fn a_zero_stream_limit_keeps_the_default_rather_than_advertising_a_maximum() {
        // Two ways to get this wrong, and this pins against both.
        //
        // Passing `0` through forbids every request stream — the opposite of what
        // it means on HTTP/2. Translating it to the varint maximum looks right and
        // hangs the server: quinn pre-inserts one map entry per advertised remote
        // stream when it builds the connection state, so `2^62 - 1` is a
        // four-quintillion-iteration loop on the first packet from any peer,
        // before anything is authenticated. The bound has to stay small.
        assert_eq!(
            max_streams_for(0),
            quinn::VarInt::from_u32(DEFAULT_MAX_STREAMS)
        );
        assert_ne!(max_streams_for(0), quinn::VarInt::from_u32(0));
        assert_ne!(max_streams_for(0), quinn::VarInt::MAX);
        assert!(
            u64::from(max_streams_for(0)) <= 100_000,
            "an advertised stream cap is allocated against eagerly; it must stay small"
        );
    }

    #[test]
    fn no_configured_stream_limit_is_large_enough_to_allocate_against() {
        // The property that matters is not about `0` specifically: whatever a
        // caller sets, quinn will allocate that many entries per connection.
        for configured in [1u32, 200, 10_000] {
            assert!(
                u64::from(max_streams_for(configured)) <= 100_000,
                "{configured} produced a cap quinn would allocate eagerly against"
            );
        }
    }

    #[test]
    fn the_transport_defaults_come_from_the_app_defaults() {
        // What would notice a knob added to `ServerConfig` and wired into the
        // TCP engine but never into `TransportLimits`.
        let cfg = crate::app::ServerConfig::default();
        let limits = TransportLimits::defaults();
        assert_eq!(limits.idle_ms, idle_ms_for(cfg.keep_alive_ms));
        assert_eq!(
            limits.max_streams,
            max_streams_for(cfg.h2_max_concurrent_streams)
        );
    }

    #[test]
    fn an_ordinary_keep_alive_converts_to_an_idle_timeout() {
        assert!(idle_timeout(75_000).is_ok());
    }

    #[test]
    fn a_keep_alive_past_the_varint_range_is_refused_rather_than_panicking() {
        // Reachable now that the value is an operator's `u64` rather than a
        // constant, so it has to be an error and not an `expect`.
        match idle_timeout(u64::MAX) {
            Ok(_) => panic!("expected an error for an out-of-range idle timeout"),
            Err(e) => {
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
                assert!(
                    e.to_string().contains("keep_alive_ms"),
                    "the error should name the setting at fault, got: {e}"
                );
            }
        }
    }
}

/// The memory budget as a client sees it, with one small enough to fill.
#[cfg(test)]
#[path = "../tests/support/raw_h3.rs"]
mod raw_h3;

#[cfg(test)]
mod budget_wire {
    use super::raw_h3::{
        self, connect, connect_window, frame, get, is_ok, open, outcome, pki, Client, Outcome, Pki,
        REJECTED,
    };
    use super::*;
    use crate::{Call, Churust};
    use tokio::sync::Semaphore;

    /// What an idle connection is charged.
    const IDLE: usize = CONNECTION_STATE + 2 * SMALL_WINDOW as usize;

    fn start_small(limit: usize, gate: &Arc<Semaphore>) -> (SocketAddr, Pki) {
        let pki = pki();
        let gate = gate.clone();
        let app = Churust::server()
            .routing(move |r| {
                r.get("/", |_c: Call| async { "hi" });
                r.get("/receipt", |_c: Call| async { "r".repeat(30_000) });
                let held = gate.clone();
                r.get("/pay", move |_c: Call| {
                    let gate = held.clone();
                    async move {
                        let _open = gate.acquire().await.unwrap();
                        "r".repeat(30_000)
                    }
                });
                r.get("/big", |_c: Call| async { "x".repeat(200 << 10) });
                r.get("/slow", move |_c: Call| {
                    let gate = gate.clone();
                    async move {
                        let _open = gate.acquire().await.unwrap();
                        "done"
                    }
                });
            })
            .build();
        let mut server =
            Http3Server::bind("127.0.0.1:0".parse().unwrap(), raw_h3::quic_config(&pki)).unwrap();
        server.budget = Budget::new(limit, limit);
        let addr = server.local_addr().unwrap();
        tokio::spawn(server.serve(app));
        (addr, pki)
    }

    async fn pause() {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    async fn closed(client: &Client) -> bool {
        tokio::time::timeout(Duration::from_secs(3), client.quic.closed())
            .await
            .is_ok()
    }

    /// Four idle connections' worth: the fourth does not fit.
    const FOUR: usize = 4 * IDLE;

    #[tokio::test]
    async fn the_oldest_idle_connection_makes_room_and_its_request_is_rejected() {
        let (addr, pki) = start_small(FOUR, &Arc::new(Semaphore::new(0)));
        let mut oldest = connect(addr, &pki, 100).await;
        let (_send, unfinished) = open(&oldest, &[0x01]).await;
        pause().await;
        let _second = connect(addr, &pki, 100).await;
        let _third = connect(addr, &pki, 100).await;
        pause().await;
        assert!(oldest.quic.close_reason().is_none());
        let fourth = connect(addr, &pki, 100).await;
        assert_eq!(outcome(unfinished).await, Outcome::Reset(REJECTED));
        assert_eq!(oldest.goaway.recv().await, Some(4));
        assert!(closed(&oldest).await);
        let got = outcome(get(&fourth, "/").await).await;
        assert!(is_ok(&got, "hi"), "{got:?}");
    }

    #[tokio::test]
    async fn a_connection_with_a_running_handler_is_not_evicted() {
        let gate = Arc::new(Semaphore::new(0));
        let (addr, pki) = start_small(FOUR, &gate);
        let busy = connect(addr, &pki, 100).await;
        let answer = get(&busy, "/slow").await;
        pause().await;
        let older = connect(addr, &pki, 100).await;
        pause().await;
        let mut newer = Vec::new();
        for _ in 0..3 {
            newer.push(connect(addr, &pki, 100).await);
        }
        assert!(closed(&older).await);
        assert!(busy.quic.close_reason().is_none());
        gate.add_permits(1);
        let got = outcome(answer).await;
        assert!(is_ok(&got, "done"), "{got:?}");
    }

    #[tokio::test]
    async fn unfinished_header_bytes_are_charged() {
        let (addr, pki) = start_small(FOUR, &Arc::new(Semaphore::new(0)));
        let first = connect(addr, &pki, 100).await;
        pause().await;
        let _second = connect(addr, &pki, 100).await;
        let third = connect(addr, &pki, 100).await;
        pause().await;
        assert!(first.quic.close_reason().is_none());
        // A header block of 30 KiB, one byte short, four times over.
        let mut head = frame(1, &vec![0; 30 << 10]);
        head.pop();
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(open(&third, &head).await);
        }
        assert!(closed(&first).await);
    }

    fn complete(outcome: &Outcome) -> bool {
        matches!(outcome, Outcome::Answered(bytes) if bytes.len() > 30_000)
    }

    /// No attacker: more clients than the budget holds, all answered late.
    #[tokio::test]
    async fn a_dispatched_request_gets_its_whole_response_however_full_the_budget() {
        let gate = Arc::new(Semaphore::new(0));
        let (addr, pki) = start_small(16 * IDLE, &gate);
        let mut sent = Vec::new();
        for _ in 0..40 {
            let client = connect_window(addr, &pki, 100, 4096).await;
            let answer = get(&client, "/pay").await;
            sent.push((client, answer));
        }
        pause().await;
        gate.add_permits(40);
        pause().await;
        let mut answered = 0;
        for (_client, answer) in sent {
            match outcome(answer).await {
                Outcome::Reset(REJECTED) => {}
                got => {
                    assert!(complete(&got), "{got:?}");
                    answered += 1;
                }
            }
        }
        assert!(answered > 0);
    }

    #[tokio::test]
    async fn one_slow_reader_neither_drops_answers_nor_locks_out_newcomers() {
        let (addr, pki) = start_small(16 * IDLE, &Arc::new(Semaphore::new(0)));
        let victim = connect_window(addr, &pki, 100, 1024).await;
        let receipt = get(&victim, "/receipt").await;
        let idle = connect(addr, &pki, 100).await;
        pause().await;
        let bad = connect_window(addr, &pki, 100, 1024).await;
        let mut unread = Vec::new();
        for _ in 0..40 {
            unread.push(get(&bad, "/big").await);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pause().await;
        for _ in 0..5 {
            let newcomer = connect(addr, &pki, 100).await;
            let got = outcome(get(&newcomer, "/").await).await;
            assert!(is_ok(&got, "hi"), "{got:?}");
        }
        assert!(victim.quic.close_reason().is_none());
        assert!(idle.quic.close_reason().is_none());
        let got = outcome(receipt).await;
        assert!(complete(&got), "{got:?}");
    }
}
