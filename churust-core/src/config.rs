//! Layered configuration: defaults < `churust.toml` < env (`CHURUST_*`) < code.

use serde::Deserialize;

/// The fully-resolved application configuration.
///
/// Deserializes from a `churust.toml` file (with a `[server]` table and an
/// optional `[tls]` table) and can be overlaid with `CHURUST_*` environment
/// variables via [`apply_env`](Config::apply_env). Apply it to a builder with
/// [`AppBuilder::with_config`](crate::AppBuilder::with_config), or use
/// [`Churust::from_config`](crate::Churust::from_config) to load and apply the
/// defaults in one step. Unspecified fields fall back to sane defaults.
///
/// ```
/// use churust_core::Config;
///
/// let cfg: Config = toml::from_str(r#"
///     [server]
///     host = "0.0.0.0"
///     port = 9090
/// "#).unwrap();
/// assert_eq!(cfg.server.host, "0.0.0.0");
/// assert_eq!(cfg.server.port, 9090);
/// // unspecified fields keep their defaults
/// assert_eq!(cfg.server.max_body_bytes, 1 << 20);
/// assert!(cfg.tls.is_none());
/// ```
///
/// Fields may be added in a minor release, so it cannot be built literally:
///
/// ```compile_fail
/// let _ = churust_core::Config { server: Default::default(), tls: None };
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
#[non_exhaustive]
pub struct Config {
    /// Server-level settings (`[server]` table).
    pub server: ServerSection,
    /// Optional TLS settings (`[tls]` table); `None` serves plaintext HTTP.
    pub tls: Option<TlsSection>,
}

/// The `[server]` configuration table.
///
/// Every field has a default (see [`ServerSection::default`]), so a partial
/// `[server]` table is valid.
///
/// Fields may be added in a minor release, so it cannot be built literally:
///
/// ```compile_fail
/// let _ = churust_core::ServerSection { port: 1, ..Default::default() };
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
#[non_exhaustive]
pub struct ServerSection {
    /// Bind address host (default `"127.0.0.1"`).
    pub host: String,
    /// Bind port (default `8080`).
    pub port: u16,
    /// Maximum accepted request body size in bytes (default `1 MiB`). Larger
    /// bodies are rejected with `413 Payload Too Large`.
    ///
    /// A body whose `Content-Length` exceeds this is refused before the request
    /// is dispatched, so a handler that never reads the body cannot serve one
    /// anyway. A chunked body declares no length, so it is bounded as it is
    /// read — which means a handler that ignores a chunked body will not notice
    /// the cap. Reject on `Transfer-Encoding` explicitly if that matters.
    ///
    /// Raise [`request_timeout_ms`](Self::request_timeout_ms) alongside it: the
    /// per-request timeout spans the upload, so a generous size cap paired with
    /// a short timeout rejects large-but-legitimate transfers part-way through.
    pub max_body_bytes: usize,
    /// Per-request timeout in milliseconds (default `30000`). `0` disables the
    /// timeout.
    ///
    /// **It bounds the whole exchange, including reading the request body.**
    /// Bodies stream, so they are read inside the handler rather than before
    /// it, and a slow upload consumes this budget however small it is. Raising
    /// [`max_body_bytes`](Self::max_body_bytes) therefore means raising this in
    /// step: a 100 MiB cap with a 30-second timeout rejects any client slower
    /// than ~3.4 MiB/s, mid-transfer, with `408`. A response returned in time
    /// lifts the limit on the body.
    ///
    /// The timeout ends the wait, not the handler: one that has started runs to
    /// completion, so a `408` does not mean nothing happened. Put a deadline on
    /// the handler's own outgoing calls; one that never returns holds its place
    /// in [`max_in_flight_requests`](Self::max_in_flight_requests) until the
    /// process exits.
    pub request_timeout_ms: u64,
    /// How long a connection may take to send its complete header block, in
    /// milliseconds (default `10000`). `0` disables it.
    ///
    /// This is the slow-loris defence: without it a client can hold a
    /// connection open indefinitely by dribbling one header byte at a time,
    /// because the per-request timeout does not start until there is a request.
    ///
    /// It covers all three phases of a connection, by different means.
    ///
    /// Before either protocol exists, the server is still reading up to the 24
    /// bytes of the HTTP/2 preface to find out which one to speak, and neither
    /// mechanism below has been created yet. A connection that does not get as
    /// far as choosing a protocol within this deadline is closed — which is
    /// what bounds a peer that connects and then sends nothing at all.
    ///
    /// HTTP/1 then gets a literal deadline on the header block. HTTP/2 has no
    /// equivalent — a header block arrives as frames on an already-open
    /// connection — so the same value drives a keep-alive PING and the deadline
    /// for its acknowledgement, which answers the equivalent question of
    /// whether the peer is still there. A stalled h2 peer is therefore dropped
    /// within roughly twice this value, and a live one with nothing to say
    /// answers the ping and stays: once a protocol has been negotiated this
    /// deadline no longer applies, so an idle-but-responsive client is not
    /// bound by it.
    pub header_read_timeout_ms: u64,
    /// Maximum number of headers accepted on a request (default `100`).
    pub max_headers: usize,
    /// Maximum path segments accepted before a request is rejected with `414`
    /// (default `64`).
    ///
    /// The router walks segments recursively with backtracking, so path depth
    /// is a stack-depth question. hyper bounds the request line, which bounds
    /// this in practice, but the bound should be Churust's own and stated
    /// rather than inherited by accident.
    pub max_path_segments: usize,
    /// Maximum WebSocket frame size in bytes (default `1 MiB`). Requires the
    /// `ws` feature.
    pub ws_max_frame_bytes: usize,
    /// How long an idle connection is kept open for reuse, in milliseconds
    /// (default `75000`). `0` disables keep-alive: answer and close.
    ///
    /// Idle means *no request in flight* — a handler slower than this is busy,
    /// not idle, and its connection is left alone. The timer restarts when a
    /// request finishes.
    pub keep_alive_ms: u64,
    /// How long writing to a connection may make no progress before it is
    /// closed, in milliseconds (default `30000`). `0` disables the bound.
    ///
    /// Covers a client that requests a response and stops reading it, which
    /// [`request_timeout_ms`](Self::request_timeout_ms) cannot: that ends when
    /// the handler returns. It is not a limit on how long a download takes.
    /// Applies to HTTP/1 and HTTP/2 sockets, not to HTTP/3, and not to an
    /// HTTP/2 stream whose peer keeps reading but withholds flow-control window.
    pub write_timeout_ms: u64,
    /// Listen backlog: connections the kernel may queue before the accept loop
    /// reaches them (default `1024`).
    pub backlog: u32,
    /// How long graceful shutdown waits for in-flight requests to finish, in
    /// milliseconds (default `30000`). `0` waits indefinitely.
    ///
    /// Without a bound, one slow request delays shutdown forever, which in a
    /// container means being killed rather than exiting cleanly.
    ///
    /// Blocking work ([`block`](crate::block), `spawn_blocking` or synchronous
    /// code in a handler) is not cut half way, so it can delay exit past this
    /// limit. The orchestrator's kill ends it, as does a second `SIGTERM` on
    /// Unix when the server handles the signals itself.
    pub shutdown_timeout_ms: u64,
    /// Maximum reassembled WebSocket message size in bytes (default `4 MiB`).
    /// Requires the `ws` feature.
    ///
    /// Separate from the frame cap because a peer can send many small
    /// continuation frames that reassemble into one enormous message.
    pub ws_max_message_bytes: usize,
    /// What to do with a non-canonical path spelling (default `"strict"`).
    ///
    /// One of `"strict"`, `"redirect"` or `"collapse"`. See
    /// [`PathPolicy`](crate::PathPolicy).
    pub path_policy: crate::path::PathPolicy,
    /// Maximum size of a received HTTP/2 header block, in bytes (default
    /// `16384`).
    ///
    /// The HTTP/2 counterpart of [`max_headers`](Self::max_headers), which
    /// configures HTTP/1 only: h2 has no header *count*, it has an encoded
    /// size. Exceeding it is refused at the protocol level.
    pub h2_max_header_list_size: u32,
    /// Maximum concurrent HTTP/2 streams per connection (default `200`). `0`
    /// removes the limit.
    ///
    /// One h2 connection multiplexes many requests, so without this a single
    /// connection is an unbounded amount of concurrent work — the shape behind
    /// the HTTP/2 stream-flood denial-of-service family. hyper's own docs
    /// encourage setting an explicit limit rather than inheriting its default.
    ///
    /// It also caps the handlers one connection has running, which a stream
    /// reset does not end. A request past that waits for a place, and can get
    /// `408` without ever starting. `0` lets one connection use the whole
    /// [`max_in_flight_requests`](Self::max_in_flight_requests) budget.
    pub h2_max_concurrent_streams: u32,
    /// How long an upgraded WebSocket may sit with no traffic in either
    /// direction before it is closed, in milliseconds (default `300000`, five
    /// minutes). `0` disables the bound. Requires the `ws` feature.
    ///
    /// An upgraded socket holds a connection permit for its whole life, and
    /// none of the HTTP-level bounds survive the upgrade —
    /// [`header_read_timeout_ms`](Self::header_read_timeout_ms) applies before
    /// there is a WebSocket and [`request_timeout_ms`](Self::request_timeout_ms)
    /// wraps a request that has already completed. Without this, a peer that
    /// completes the handshake and then says nothing pins a permit until the
    /// process restarts.
    pub ws_idle_timeout_ms: u64,
    /// Maximum simultaneously served connections (default `25000`). `0` means
    /// unlimited.
    ///
    /// The backlog bounds what the kernel queues; this bounds what the process
    /// accepts. Without it, memory and file descriptors are limited only by
    /// what the OS will hand out, and the failure mode is the whole process
    /// dying rather than new connections waiting.
    pub max_connections: usize,
    /// Maximum handlers running at once across the server (default `25000`).
    /// `0` means unlimited. A request past it is answered `503`.
    ///
    /// A handler counts until it ends, whether or not its client is still
    /// there. A `503` the server answers for this means nothing ran; a `408`
    /// or a stream reset does not, as the handler may have run.
    pub max_in_flight_requests: usize,
    /// Maximum TLS handshakes in progress at once (default `256`). `0` means
    /// unlimited. Requires the `tls` feature.
    ///
    /// Much smaller than [`max_connections`](Self::max_connections) on purpose:
    /// a handshake is asymmetric work — cheap to ask for, expensive to answer —
    /// so it needs its own, tighter bound.
    ///
    /// Over TCP a connection takes a slot only once its whole ClientHello has
    /// arrived. When every slot is taken and another connection is waiting, the
    /// oldest handshake is aborted if it has held its slot for over a second.
    pub max_tls_handshakes: usize,
    /// How long a TLS handshake may take before the connection is dropped, in
    /// milliseconds (default `10000`). `0` disables the bound.
    ///
    /// [`header_read_timeout_ms`](Self::header_read_timeout_ms) cannot cover
    /// this: before the handshake completes there is no HTTP layer to time out.
    /// Without it, a client that completes the TCP handshake and then sends one
    /// byte per minute holds a connection open indefinitely.
    ///
    /// The clock starts when the connection is accepted, so it covers waiting
    /// for a [`max_tls_handshakes`](Self::max_tls_handshakes) permit as well as
    /// the handshake itself. That is what makes it a bound on how long a peer
    /// can hold a *connection* permit: timing only the handshake would let a
    /// queue of stalled peers expire a permit's worth at a time while the rest
    /// waited unbounded. A consequence worth knowing is that under genuine
    /// handshake overload a legitimate client can be dropped while still
    /// queued — the alternative is holding its connection slot instead.
    pub tls_handshake_timeout_ms: u64,
}

/// The `[tls]` configuration table: paths to a PEM certificate chain and
/// private key.
///
/// Only meaningful when the `tls` feature is enabled; otherwise the paths are
/// ignored. Set it on a builder with [`AppBuilder::tls`](crate::AppBuilder::tls).
///
/// Fields may be added in a minor release, so it cannot be built literally:
///
/// ```compile_fail
/// let _ = churust_core::TlsSection { cert: "c".into(), key: "k".into() };
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TlsSection {
    /// Path to the PEM-encoded certificate chain file.
    pub cert: String,
    /// Path to the PEM-encoded private key file.
    pub key: String,
}

impl TlsSection {
    /// A TLS section from the paths of a PEM certificate chain and private key.
    ///
    /// ```
    /// let tls = churust_core::TlsSection::new("c.pem", "k.pem");
    /// assert_eq!((tls.cert.as_str(), tls.key.as_str()), ("c.pem", "k.pem"));
    /// ```
    pub fn new(cert: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            cert: cert.into(),
            key: key.into(),
        }
    }
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 8080,
            max_body_bytes: 1 << 20,
            request_timeout_ms: 30_000,
            header_read_timeout_ms: 10_000,
            max_headers: 100,
            max_path_segments: 64,
            ws_max_frame_bytes: 1 << 20,
            ws_max_message_bytes: 4 << 20,
            keep_alive_ms: 75_000,
            write_timeout_ms: 30_000,
            backlog: 1024,
            shutdown_timeout_ms: 30_000,
            path_policy: crate::path::PathPolicy::Strict,
            h2_max_header_list_size: 16 << 10,
            h2_max_concurrent_streams: 200,
            ws_idle_timeout_ms: 300_000,
            max_connections: 25_000,
            max_in_flight_requests: 25_000,
            max_tls_handshakes: 256,
            tls_handshake_timeout_ms: 10_000,
        }
    }
}

impl Config {
    /// Load configuration by layering, in increasing precedence: built-in
    /// defaults, then the TOML file at `path` (if it exists), then `CHURUST_*`
    /// environment variables.
    ///
    /// A missing file means "use defaults", so calling this without a config
    /// file present is safe.
    ///
    /// # Panics
    ///
    /// If the file exists but cannot be read or parsed, including when it has a
    /// table or key this crate does not know. Falling back to the
    /// defaults would discard the operator's limits and TLS paths, and bring the
    /// server up serving plaintext.
    ///
    /// ```no_run
    /// use churust_core::Config;
    /// // Reads ./my-app.toml if present, then applies CHURUST_* env overrides.
    /// let cfg = Config::load("my-app.toml");
    /// let _ = cfg.server.port;
    /// ```
    pub fn load(path: &str) -> Self {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<Config>(&text)
                .unwrap_or_else(|e| panic!("config file {path} could not be parsed: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => panic!("config file {path} could not be read: {e}"),
        };
        cfg.apply_env(|k| std::env::var(k).ok());
        cfg
    }

    /// Load configuration from the conventional `churust.toml` path (plus
    /// `CHURUST_*` env overrides). A shorthand for `Config::load("churust.toml")`;
    /// this is what [`Churust::from_config`](crate::Churust::from_config) uses.
    ///
    /// ```no_run
    /// use churust_core::Config;
    /// let cfg = Config::load_default();
    /// let _ = cfg.server.host;
    /// ```
    pub fn load_default() -> Self {
        Self::load("churust.toml")
    }

    /// Overlay `CHURUST_*` environment variables onto this config, using the
    /// provided `get` lookup so the source can be injected in tests.
    ///
    /// Recognized keys: `CHURUST_SERVER_HOST`, `CHURUST_SERVER_PORT`,
    /// `CHURUST_SERVER_MAX_BODY_BYTES`, `CHURUST_SERVER_REQUEST_TIMEOUT_MS`.
    /// An empty value counts as unset.
    ///
    /// # Panics
    ///
    /// If a value does not parse (e.g. a non-numeric port). Ignoring it would
    /// start the server with a setting the operator did not ask for.
    ///
    /// ```
    /// use churust_core::Config;
    /// use std::collections::HashMap;
    ///
    /// let env: HashMap<&str, &str> = [("CHURUST_SERVER_PORT", "7000")].into_iter().collect();
    /// let mut cfg = Config::default();
    /// cfg.apply_env(|k| env.get(k).map(|s| s.to_string()));
    /// assert_eq!(cfg.server.port, 7000);
    /// ```
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        if let Some(v) = get("CHURUST_SERVER_HOST").filter(|v| !v.is_empty()) {
            self.server.host = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_PORT") {
            self.server.port = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_MAX_BODY_BYTES") {
            self.server.max_body_bytes = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_HEADER_READ_TIMEOUT_MS") {
            self.server.header_read_timeout_ms = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_MAX_HEADERS") {
            self.server.max_headers = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_MAX_PATH_SEGMENTS") {
            self.server.max_path_segments = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_WS_MAX_FRAME_BYTES") {
            self.server.ws_max_frame_bytes = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_KEEP_ALIVE_MS") {
            self.server.keep_alive_ms = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_WRITE_TIMEOUT_MS") {
            self.server.write_timeout_ms = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_BACKLOG") {
            self.server.backlog = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_SHUTDOWN_TIMEOUT_MS") {
            self.server.shutdown_timeout_ms = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_WS_MAX_MESSAGE_BYTES") {
            self.server.ws_max_message_bytes = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_REQUEST_TIMEOUT_MS") {
            self.server.request_timeout_ms = v;
        }
        if let Some(v) = get("CHURUST_SERVER_PATH_POLICY").filter(|v| !v.is_empty()) {
            match v.to_ascii_lowercase().as_str() {
                "strict" => self.server.path_policy = crate::path::PathPolicy::Strict,
                "redirect" => self.server.path_policy = crate::path::PathPolicy::Redirect,
                "collapse" => self.server.path_policy = crate::path::PathPolicy::Collapse,
                _ => panic!("CHURUST_SERVER_PATH_POLICY: unknown policy `{v}`"),
            }
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_H2_MAX_HEADER_LIST_SIZE") {
            self.server.h2_max_header_list_size = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_H2_MAX_CONCURRENT_STREAMS") {
            self.server.h2_max_concurrent_streams = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_WS_IDLE_TIMEOUT_MS") {
            self.server.ws_idle_timeout_ms = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_MAX_CONNECTIONS") {
            self.server.max_connections = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_MAX_IN_FLIGHT_REQUESTS") {
            self.server.max_in_flight_requests = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_MAX_TLS_HANDSHAKES") {
            self.server.max_tls_handshakes = v;
        }
        if let Some(v) = parsed(&get, "CHURUST_SERVER_TLS_HANDSHAKE_TIMEOUT_MS") {
            self.server.tls_handshake_timeout_ms = v;
        }
    }
}

/// The value of `key`, parsed. See [`Config::apply_env`] for the rules.
fn parsed<T: std::str::FromStr>(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<T> {
    let value = get(key).filter(|v| !v.is_empty())?;
    match value.parse() {
        Ok(parsed) => Some(parsed),
        Err(_) => panic!("{key}: cannot parse `{value}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn defaults_are_sane() {
        let c = Config::default();
        assert_eq!(c.server.port, 8080);
        assert_eq!(c.server.max_body_bytes, 1 << 20);
        assert!(c.tls.is_none());
    }

    #[test]
    fn parses_toml() {
        let text = r#"
            [server]
            host = "0.0.0.0"
            port = 9090
        "#;
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.server.host, "0.0.0.0");
        assert_eq!(c.server.port, 9090);
        // unspecified fields fall back to defaults
        assert_eq!(c.server.max_body_bytes, 1 << 20);
    }

    #[test]
    fn a_missing_file_means_defaults() {
        assert!(Config::load("/nonexistent/churust.toml").tls.is_none());
    }

    #[test]
    #[should_panic(expected = "could not be parsed")]
    fn a_file_with_a_typo_stops_startup() {
        // Falling back to defaults here would drop `[tls]` and serve plaintext.
        let path = std::env::temp_dir().join(format!("churust-typo-{}.toml", std::process::id()));
        std::fs::write(&path, "[tls]\ncert = \"c.pem\"\nkey = \"k.pem\n").unwrap();
        Config::load(path.to_str().unwrap());
    }

    #[test]
    #[should_panic(expected = "could not be read")]
    fn a_file_that_cannot_be_read_stops_startup() {
        // A directory: present, and unreadable as a file.
        Config::load(std::env::temp_dir().to_str().unwrap());
    }

    #[test]
    fn unknown_keys_are_refused() {
        // A misspelt name must not be skipped: `[tsl]` would serve plaintext.
        for text in [
            "[tsl]\ncert = \"c\"\nkey = \"k\"",
            "[server]\nprot = 9090",
            "[tls]\ncert = \"c\"\nkey = \"k\"\nkye = \"k\"",
        ] {
            let error = toml::from_str::<Config>(text).expect_err(text);
            assert!(error.to_string().contains("unknown field"), "{error}");
        }
    }

    #[test]
    fn env_overrides_file() {
        let mut c = Config::default();
        let env: HashMap<&str, &str> = [("CHURUST_SERVER_PORT", "7000")].into_iter().collect();
        c.apply_env(|k| env.get(k).map(|s| s.to_string()));
        assert_eq!(c.server.port, 7000);
    }
}
