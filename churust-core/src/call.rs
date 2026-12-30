//! The per-request [`Call`] context — the single object every handler receives.

use crate::error::{Error, Result};
use crate::response::Response;
use crate::state::StateMap;
use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode, Uri};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
/// Captured path parameters, in the order the route captured them.
///
/// Order matters: `Path<(A, B)>` destructures positionally, so a `HashMap`
/// would make `/users/{id}/posts/{post}` ambiguous.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Params(Vec<(String, String)>);

impl Params {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace `name`.
    pub fn insert(&mut self, name: String, value: String) {
        match self.0.iter_mut().find(|(k, _)| *k == name) {
            Some(slot) => slot.1 = value,
            None => self.0.push((name, value)),
        }
    }

    /// Drop `name`, if present.
    pub fn remove(&mut self, name: &str) {
        self.0.retain(|(k, _)| k != name);
    }

    /// The value for `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Pairs in capture order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Whether `name` was captured.
    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// The value at `index`, in capture order.
    pub fn nth(&self, index: usize) -> Option<&str> {
        self.0.get(index).map(|(_, v)| v.as_str())
    }

    /// How many were captured.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether none were captured.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Discard every capture.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// The address the connection came from, seeded by the engine.
///
/// A newtype rather than a bare `SocketAddr` so it can live in the call's typed
/// extension map without colliding with anything else of that type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddr(pub std::net::SocketAddr);

/// The certificate chain a client presented in the TLS handshake, DER, leaf
/// first. Seeded by the engine; read it with [`Call::peer_certificates`].
///
/// Public so a test can supply one through
/// [`App::process_with_extensions`](crate::App::process_with_extensions).
#[cfg(feature = "tls")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCertificates(pub Arc<[rustls::pki_types::CertificateDer<'static>]>);

/// A request body still arriving, as a stream of chunks.
pub type BodyStream =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes>> + Send + 'static>>;

/// Where a request body currently is: already in memory, or still arriving.
enum RequestBody {
    Buffered(Bytes),
    /// Behind a mutex so `Call` stays `Sync`. A boxed stream is `Send` but not
    /// `Sync`, and handler bounds require `Sync`; the mutex is uncontended
    /// because the stream is taken exactly once.
    Stream(std::sync::Mutex<Option<BodyStream>>),
    /// A read that did not deliver the body: every later one reports the same
    /// status, so a failure is never mistaken for an empty body.
    Failed(StatusCode),
    /// Handed out by [`Call::body_stream`], which records here a failure its
    /// reader met.
    Taken(Arc<std::sync::OnceLock<StatusCode>>),
}

fn failed(status: StatusCode) -> Error {
    Error::new(status, "request body could not be read")
}

impl std::fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestBody::Buffered(b) => write!(f, "Buffered({} bytes)", b.len()),
            RequestBody::Stream(_) => f.write_str("Stream"),
            RequestBody::Failed(status) => write!(f, "Failed({status})"),
            RequestBody::Taken(_) => f.write_str("Taken"),
        }
    }
}

/// The state map a [`Call`] reads when its application registered none.
///
/// A borrow of one shared empty map rather than a shared `Arc` to one. The
/// `Arc` looks equivalent and is not: cloning it is an atomic read-modify-write
/// on a single cache line, and a server answering a million requests a second
/// across twelve cores turns that one line into the thing every core is
/// queueing for. Measured on the comparison harness, per-request refcount
/// traffic on shared lines was worth 60% of throughput. Returning `&StateMap`
/// touches nothing.
fn empty_state() -> &'static StateMap {
    static EMPTY: std::sync::OnceLock<StateMap> = std::sync::OnceLock::new();
    EMPTY.get_or_init(StateMap::default)
}

/// Per-request context: the single object a handler receives (Ktor-style).
///
/// A `Call` bundles the request method, URI, headers, captured path
/// parameters, the (buffered) body, a handle to shared application
/// [state](crate::StateMap), and a per-call extension map. Handlers receive it
/// either directly (`|c: Call| async { ... }`) or indirectly through
/// [extractors](crate::extract) such as [`Path`](crate::Path) and
/// [`Query`](crate::Query), which read from the `Call` for you.
///
/// Read-only accessors ([`method`](Call::method), [`uri`](Call::uri),
/// [`path`](Call::path), [`header`](Call::header), [`query`](Call::query),
/// [`param`](Call::param)) borrow `&self`; body consumption
/// ([`receive_bytes`](Call::receive_bytes), [`receive_text`](Call::receive_text))
/// takes `&mut self`. The [`insert`](Call::insert)/[`get`](Call::get) pair
/// passes typed values between middleware and downstream handlers.
///
/// Construct one with [`Call::new`] in unit tests; in production the engine and
/// the [`TestClient`](crate::TestClient) build it for you.
///
/// ```
/// use churust_core::Call;
/// use http::{HeaderMap, Method};
/// use bytes::Bytes;
///
/// let call = Call::new(
///     Method::GET,
///     "/search?q=rust".parse().unwrap(),
///     HeaderMap::new(),
///     Bytes::new(),
/// );
/// assert_eq!(call.method(), &Method::GET);
/// assert_eq!(call.path(), "/search");
/// assert_eq!(call.query("q").as_deref(), Some("rust"));
/// ```
#[derive(Debug)]
pub struct Call {
    method: Method,
    uri: Uri,
    /// The canonical path, where it differs from the URI's.
    path: Option<String>,
    headers: HeaderMap,
    params: Params,
    body: RequestBody,
    /// `None` until an application supplies one. See [`empty_state`] for why
    /// this is not an `Arc` to a shared empty map.
    state: Option<Arc<StateMap>>,
    /// The socket this call arrived on, when it arrived on one.
    ///
    /// A field rather than an entry in `extensions`, because
    /// `http::Extensions` allocates its backing map on the first insert and the
    /// engine's only insert on an ordinary request was this one — a heap
    /// allocation and free per request to carry sixteen bytes the `Call`
    /// could hold directly.
    peer: Option<std::net::SocketAddr>,
    /// Shared by every call on one connection.
    #[cfg(feature = "tls")]
    peer_certificates: Option<PeerCertificates>,
    extensions: http::Extensions,
    /// Raised when a panic is turned into this request's response, for the
    /// middleware that must then commit nothing.
    panicked: Option<Arc<AtomicBool>>,
}

impl Call {
    /// Construct a Call from already-parsed request parts (used by the engine
    /// and the test harness alike).
    /// Build a call whose body is already in memory.
    ///
    /// The engine instead attaches the body as a stream, so a handler can read
    /// a large one incrementally — see [`Call::body_stream`].
    pub fn new(method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Self {
        Self {
            panicked: None,
            method,
            path: crate::path::normalise(uri.path()),
            uri,
            headers,
            params: Params::new(),
            body: RequestBody::Buffered(body),
            // Nothing at all, rather than an allocation or a refcount bump.
            // Every call the engine builds has its state supplied by
            // `set_state` a moment later, and the `Arc::new(StateMap::default())`
            // this replaces was a heap allocation per request whose only purpose
            // was to be dropped unread.
            state: None,
            peer: None,
            #[cfg(feature = "tls")]
            peer_certificates: None,
            extensions: http::Extensions::new(),
        }
    }

    /// Record the socket this call arrived on. Engine use.
    pub(crate) fn set_peer(&mut self, peer: std::net::SocketAddr) {
        self.peer = Some(peer);
    }

    /// Record who the handshake said this connection is. Engine use.
    #[cfg(feature = "tls")]
    pub(crate) fn set_peer_certificates(&mut self, chain: Option<PeerCertificates>) {
        self.peer_certificates = chain;
    }

    /// The request HTTP method.
    pub fn method(&self) -> &Method {
        &self.method
    }
    /// The full request URI (path, query, and any authority), as sent.
    ///
    /// Its path can be spelled many ways for one resource. **Authorize on
    /// [`path`](Call::path), never on this.** Use this where the exact request
    /// target matters, such as verifying a signature over it.
    pub fn uri(&self) -> &Uri {
        &self.uri
    }
    /// The request path in its canonical spelling, without the query string.
    ///
    /// Every spelling of one path gives the same string: repeated slashes are
    /// collapsed; `A-Z a-z 0-9 - . _ ~ ! $ & ' ( ) * + , ; = : @` appear as
    /// themselves; every other byte is `%XX` in upper-case hex, so `/`, `\` and
    /// `%` inside a segment stay `%2F`, `%5C` and `%25`. Decoding happens once.
    /// The trailing slash is that of the route serving the request, or the
    /// request's own for a wildcard route or none. Write the literals you
    /// compare against in the same form: `/@me`, `/caf%C3%A9`, `/a%20b`.
    ///
    /// ```
    /// use churust_core::Call;
    /// use bytes::Bytes;
    /// use http::{HeaderMap, Method};
    ///
    /// let uri = "/files/%40internal/caf%c3%a9".parse().unwrap();
    /// let call = Call::new(Method::GET, uri, HeaderMap::new(), Bytes::new());
    /// assert_eq!(call.path(), "/files/@internal/caf%C3%A9");
    /// ```
    pub fn path(&self) -> &str {
        self.path.as_deref().unwrap_or(self.uri.path())
    }

    /// Give [`path`](Call::path) the trailing slash of the route that serves it.
    pub(crate) fn set_trailing_slash(&mut self, slash: bool) {
        let path = self.path();
        if path.len() <= 1 || path.ends_with('/') == slash {
            return;
        }
        self.path = Some(if slash {
            format!("{path}/")
        } else {
            path.trim_end_matches('/').to_string()
        });
    }

    /// The flag a terminal raises if the rest of the chain panics.
    pub(crate) fn watch_panic(&mut self) -> Arc<AtomicBool> {
        self.panicked.get_or_insert_with(Default::default).clone()
    }

    /// The flag, if any layer asked for one.
    pub(crate) fn panic_flag(&self) -> Option<Arc<AtomicBool>> {
        self.panicked.clone()
    }
    /// The full request header map.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The request's host, without the port.
    ///
    /// Reads the URI authority first, falling back to the `Host` header. Both
    /// spellings matter: HTTP/1.1 in the ordinary origin form carries the host
    /// in a header and nowhere else, while HTTP/2 removed that header in favour
    /// of the `:authority` pseudo-header, which lands in the URI. Anything that
    /// makes a decision about *which site* a request is for must consult both,
    /// or it silently stops matching on the protocol most clients now
    /// negotiate.
    ///
    /// When a request carries both — an HTTP/2 peer that appends a stray `host`
    /// field beside `:authority`, or an HTTP/1.1 absolute-form target, where
    /// `Host` is still mandatory — the authority wins, as RFC 9113 §8.3.1 and
    /// RFC 9112 §3.2.2 both require.
    ///
    /// `None` for a malformed value. A request carrying one is answered `400`
    /// before middleware runs: the accepted form is a registered name, IPv4
    /// address or bracketed IPv6 address, with an optional numeric port.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, HeaderValue, Method, header::HOST};
    /// use bytes::Bytes;
    ///
    /// let mut headers = HeaderMap::new();
    /// headers.insert(HOST, HeaderValue::from_static("example.com:8443"));
    /// let call = Call::new(Method::GET, "/".parse().unwrap(), headers, Bytes::new());
    /// assert_eq!(call.host().as_deref(), Some("example.com"));
    ///
    /// // HTTP/2: no Host header, authority in the URI.
    /// let h2 = Call::new(
    ///     Method::GET,
    ///     "https://example.com/".parse().unwrap(),
    ///     HeaderMap::new(),
    ///     Bytes::new(),
    /// );
    /// assert_eq!(h2.host().as_deref(), Some("example.com"));
    /// ```
    pub fn host(&self) -> Option<String> {
        // The authority is consulted first and the header only when the URI has
        // none. Reading the header first meant a request that carried both was
        // resolved against the one the wire protocol does *not* treat as the
        // target: hyper builds the URI authority out of `:authority` alone, and
        // h2 forwards an ordinary `host` field untouched because it is not one
        // of the connection-specific fields it rejects, so an HTTP/2 peer can
        // send `:authority: www.example.com` beside `host: admin.example.com`
        // and an HTTP/1.1 peer can do the same with an absolute-form target.
        // Both RFC 9113 §8.3.1 and RFC 9112 §3.2.2 settle that the same way —
        // the authority is the target and the header is to be ignored — and
        // agreeing with them is what keeps an intermediary that routed or
        // authorized on the authority and the origin behind it from resolving
        // one request to two different sites. On the origin-form HTTP/1.1
        // request, which is the overwhelmingly common shape, the URI has no
        // authority and nothing changes: the header is still the only signal.
        //
        // A disagreement is not refused outright, only decided. Answering `400`
        // would be within the letter of RFC 9113, but the reading above already
        // makes the stray field inert, and rejecting would turn a request that
        // a lenient intermediary produced by accident into an outage for a
        // caller who did nothing wrong.
        let raw = self
            .uri
            .authority()
            .map(|a| a.as_str().to_string())
            .or_else(|| self.header(http::header::HOST.as_str()).map(str::to_string))?;
        if !is_host_and_port(raw.as_bytes()) {
            return None;
        }
        // An IPv6 literal is bracketed and full of colons, so the port cannot
        // be found by splitting on `:` — that yielded `"[2001"` and made every
        // host comparison fail for v6. The brackets are authority syntax, so
        // they come off with the port.
        let host = match raw.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or(rest),
            None => raw.split(':').next().unwrap_or(&raw),
        };
        // `example.com.` is the same host, fully qualified.
        let host = host.strip_suffix('.').unwrap_or(host);
        (!host.is_empty()).then(|| host.to_string())
    }

    /// Whether the URI authority and every `Host` field are well formed.
    pub(crate) fn has_valid_host(&self) -> bool {
        self.uri
            .authority()
            .is_none_or(|a| is_host_and_port(a.as_str().as_bytes()))
            && self
                .headers
                .get_all(http::header::HOST)
                .iter()
                .all(|v| is_host_and_port(v.as_bytes()))
    }

    /// Replace the request URI.
    ///
    /// For middleware that rewrites the target — a path normaliser, a rewrite
    /// rule. Note that routing has already happened by the time middleware
    /// runs, so this changes what handlers and extractors *read*, not which
    /// handler was selected.
    pub fn set_uri(&mut self, uri: Uri) {
        self.path = crate::path::normalise(uri.path());
        self.uri = uri;
    }

    /// Mutable access to the request headers.
    ///
    /// Middleware that rewrites the request head needs this — a request-id
    /// layer that injects a header, or a proxy-header normaliser. Handlers see
    /// whatever the pipeline left here, so a middleware that edits headers is
    /// editing what every extractor downstream will read.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// The value of header `name` as a UTF-8 string, or `None` if the header is
    /// absent or its value is not valid UTF-8. Header name matching is
    /// case-insensitive.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method, header::ACCEPT, HeaderValue};
    /// use bytes::Bytes;
    ///
    /// let mut headers = HeaderMap::new();
    /// headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    /// let call = Call::new(Method::GET, "/".parse().unwrap(), headers, Bytes::new());
    /// assert_eq!(call.header("accept"), Some("application/json"));
    /// assert_eq!(call.header("x-missing"), None);
    /// ```
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The raw query string with the leading `?` stripped, or `""` if there is
    /// none. To deserialize the whole query into a struct, prefer the
    /// [`Query`](crate::Query) extractor.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    ///
    /// let call = Call::new(Method::GET, "/s?a=1&b=2".parse().unwrap(), HeaderMap::new(), Bytes::new());
    /// assert_eq!(call.query_string(), "a=1&b=2");
    /// ```
    pub fn query_string(&self) -> &str {
        self.uri.query().unwrap_or("")
    }

    /// The first value for query key `key`, percent- and `+`-decoded, or `None`
    /// if the key is absent.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    ///
    /// let call = Call::new(Method::GET, "/s?q=hello+world".parse().unwrap(), HeaderMap::new(), Bytes::new());
    /// assert_eq!(call.query("q").as_deref(), Some("hello world"));
    /// assert_eq!(call.query("missing"), None);
    /// ```
    pub fn query(&self, key: &str) -> Option<String> {
        form_urlencoded_first(self.query_string(), key)
    }

    /// Set by the router after a successful match.
    pub(crate) fn set_params(&mut self, params: Params) {
        self.params = params;
    }

    /// Injected by `App::process` before the pipeline runs.
    pub(crate) fn set_state(&mut self, state: Option<Arc<StateMap>>) {
        self.state = state;
    }

    /// The address the connection came from.
    ///
    /// `None` when the call did not come from the engine — a `TestClient`
    /// request, for instance, has no socket behind it.
    ///
    /// This is the *socket* peer. Behind a reverse proxy it is the proxy, not
    /// the client: consult `X-Forwarded-For` only after checking this against
    /// the addresses you actually trust, since the header is client-supplied
    /// and trivially forged.
    pub fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        // The extension is still consulted, so a caller that seeds one by hand
        // — the h3 transport does, and so does anything driving `process_call`
        // directly — keeps working.
        self.peer.or_else(|| self.get::<PeerAddr>().map(|p| p.0))
    }

    /// The client's TLS certificate chain (mutual TLS), DER, leaf first.
    ///
    /// `None` without a client certificate, over plain TCP or a Unix socket,
    /// over HTTP/3, and for a `TestClient` request. No request header can set
    /// it.
    ///
    /// The chain is only as trustworthy as the verifier given to
    /// [`tls_config`](crate::AppBuilder::tls_config): one that accepts any
    /// certificate reports unproven identities, and one that allows anonymous
    /// clients makes `None` an ordinary case to refuse. It is what the
    /// handshake established, so revocation or rotation does not change it on
    /// an open connection. With
    /// [`allow_tls_resumption`](crate::AppBuilder::allow_tls_resumption), a
    /// resumed session reports the chain of its original handshake.
    ///
    /// Nothing is parsed: compare the DER, or parse it yourself.
    #[cfg(feature = "tls")]
    pub fn peer_certificates(&self) -> Option<&[rustls::pki_types::CertificateDer<'static>]> {
        self.peer_certificates
            .as_ref()
            .or_else(|| self.extensions.get::<PeerCertificates>())
            .map(|chain| &*chain.0)
            .filter(|chain| !chain.is_empty())
    }

    /// The value of request cookie `name`, percent-decoded.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, HeaderValue, Method};
    /// use bytes::Bytes;
    /// let mut headers = HeaderMap::new();
    /// headers.insert(http::header::COOKIE, HeaderValue::from_static("a=1; b=two"));
    /// let call = Call::new(Method::GET, "/".parse().unwrap(), headers, Bytes::new());
    /// assert_eq!(call.cookie("b").as_deref(), Some("two"));
    /// assert_eq!(call.cookie("missing"), None);
    /// ```
    pub fn cookie(&self, name: &str) -> Option<String> {
        // Every `Cookie` field, not just the first. HTTP/2 permits a client to
        // send cookie crumbs as several separate header fields (RFC 9113
        // §8.2.3), and an HTTP/1.1 client may send more than one `Cookie` line
        // too. Reading only the first meant a session cookie that happened to
        // land in the second field was invisible, so every request looked
        // freshly anonymous — a silent logout on each request.
        self.headers
            .get_all(http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|raw| crate::cookie::find(raw, name))
            .map(crate::cookie::decode)
    }

    /// A copy of this call carrying `body`.
    ///
    /// Used by [`Either`](crate::Either), which must be able to hand the same
    /// request to a second extractor after the first declines it.
    pub(crate) fn clone_with_body(&self, body: Bytes) -> Call {
        let mut c = Call::new(
            self.method.clone(),
            self.uri.clone(),
            self.headers.clone(),
            body,
        );
        c.params = self.params.clone();
        c.state = self.state.clone();
        c.peer = self.peer;
        #[cfg(feature = "tls")]
        {
            c.peer_certificates = self.peer_certificates.clone();
        }
        c.extensions = self.extensions.clone();
        c.path = self.path.clone();
        c.panicked = self.panicked.clone();
        c
    }

    /// A lightweight copy of the request for an error renderer.
    ///
    /// [`on_error`](crate::AppBuilder::on_error) needs to inspect the request,
    /// but running the rest of the pipeline consumes the call. This keeps the
    /// parts an error page can reasonably ask about — method, URI and headers —
    /// and deliberately not the body, which has usually been consumed by then
    /// and would be misleading to hand back.
    pub(crate) fn snapshot_for_error(&self) -> Call {
        let mut c = Call::new(
            self.method.clone(),
            self.uri.clone(),
            self.headers.clone(),
            Bytes::new(),
        );
        c.path = self.path.clone();
        c
    }

    /// Merge externally-built extensions into this call (used by the engine to
    /// inject per-connection data such as a pending WebSocket upgrade). Existing
    /// entries of the same type are overwritten.
    pub(crate) fn seed_extensions(&mut self, ext: http::Extensions) {
        self.extensions.extend(ext);
    }

    /// A shared handle to application state of type `T`, or `None` if no value
    /// of that type was registered with
    /// [`AppBuilder::state`](crate::AppBuilder::state). For handler arguments,
    /// the [`State`](crate::State) extractor is usually more convenient.
    ///
    /// ```
    /// use churust_core::{Churust, Call, TestClient};
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// #[derive(Clone)]
    /// struct AppName(&'static str);
    ///
    /// let app = Churust::server()
    ///     .state(AppName("churust"))
    ///     .routing(|r| {
    ///         r.get("/", |c: Call| async move {
    ///             format!("app={}", c.state::<AppName>().unwrap().0)
    ///         });
    ///     })
    ///     .build();
    /// let res = TestClient::new(app).get("/").send().await;
    /// assert_eq!(res.text(), "app=churust");
    /// # });
    /// ```
    pub fn state<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        match &self.state {
            Some(map) => map.get::<T>(),
            None => empty_state().get::<T>(),
        }
    }

    /// Iterate over the captured path parameters as `(name, value)` pairs, in
    /// capture order.
    /// Pairs come back in the order the route captured them.
    pub fn params_iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.params.iter()
    }

    /// The captured path parameters, in capture order.
    pub fn params(&self) -> &Params {
        &self.params
    }

    /// The raw, unparsed value of path parameter `name`, or `None` if the route
    /// has no such parameter. Use [`param`](Call::param) to parse it into a
    /// typed value.
    pub fn param_raw(&self, name: &str) -> Option<&str> {
        self.params.get(name)
    }

    /// Parse path parameter `name` into `T`.
    ///
    /// Returns a `400 Bad Request` [`Error`] if the parameter is
    /// missing or fails to parse.
    ///
    /// ```
    /// use churust_core::{Churust, Call, TestClient};
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let app = Churust::server()
    ///     .routing(|r| {
    ///         r.get("/users/{id}", |c: Call| async move {
    ///             let id: u64 = c.param("id")?;
    ///             Ok::<_, churust_core::Error>(format!("user {id}"))
    ///         });
    ///     })
    ///     .build();
    /// let res = TestClient::new(app).get("/users/42").send().await;
    /// assert_eq!(res.text(), "user 42");
    /// # });
    /// ```
    pub fn param<T>(&self, name: &str) -> Result<T>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        let raw = self
            .param_raw(name)
            .ok_or_else(|| Error::bad_request(format!("missing path param `{name}`")))?;
        raw.parse::<T>()
            .map_err(|e| Error::bad_request(format!("bad path param `{name}`: {e}")))
    }

    /// Take the request body as raw [`Bytes`], leaving the call's body empty.
    ///
    /// This consumes the body: a second call returns an empty buffer.
    ///
    /// # Prefer [`try_receive_bytes`](Call::try_receive_bytes)
    ///
    /// **An empty return does not mean an empty body.** The body now arrives as
    /// a stream, and this method has no error channel, so a read that fails —
    /// most importantly one that exceeds `max_body_bytes` — is reported as zero
    /// bytes. A handler built on this answers `200` with whatever an empty body
    /// produces, where the caller should have seen `413 Payload Too Large`.
    ///
    /// That includes a body cut off by the client or by
    /// `request_timeout_ms`: it too yields empty here. Code that handles money,
    /// or anything else that must not act on a missing body, has to use
    /// [`try_receive_bytes`](Call::try_receive_bytes).
    ///
    /// Deprecated: use [`try_receive_bytes`](Call::try_receive_bytes) and let
    /// `?` turn the failure into the right status. Where an empty body really
    /// is acceptable, say so at the call site with
    /// `try_receive_bytes().await.unwrap_or_default()`.
    ///
    /// ```
    /// # #![allow(deprecated)]
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let mut call = Call::new(Method::POST, "/".parse().unwrap(), HeaderMap::new(), Bytes::from("data"));
    /// assert_eq!(&call.receive_bytes().await[..], b"data");
    /// assert!(call.receive_bytes().await.is_empty()); // already consumed
    /// # });
    /// ```
    #[deprecated(
        since = "0.7.0",
        note = "a failed read looks like an empty body; use `try_receive_bytes`"
    )]
    pub async fn receive_bytes(&mut self) -> Bytes {
        self.try_receive_bytes().await.unwrap_or_default()
    }

    /// Read the whole body, surfacing the size limit as an error.
    ///
    /// [`receive_bytes`](Call::receive_bytes) exists for callers that cannot
    /// report failure and yields an empty buffer instead; extractors should
    /// prefer this so an oversized body becomes `413` rather than a confusing
    /// deserialization error.
    pub async fn try_receive_bytes(&mut self) -> Result<Bytes> {
        // The per-route cap, when one is set, is the ceiling this collection
        // must respect — see `try_receive_bytes_within`.
        let cap = self
            .get::<crate::extract::RouteBodyLimit>()
            .map(|crate::extract::RouteBodyLimit(n)| n)
            .unwrap_or(usize::MAX);
        self.try_receive_bytes_within(cap).await
    }

    /// Collect the body, refusing it the moment it exceeds `max`.
    ///
    /// The distinction from checking afterwards is memory, not status. A body
    /// gathered first and measured second has already been allocated: a 16 MiB
    /// upload against a 64 KiB route cap peaked above 32 MiB — `BytesMut`
    /// doubles — before anything refused it, and N concurrent requests
    /// multiplied that. The `413` was correct and arrived far too late to be
    /// the protection it looked like.
    ///
    /// Errors with `413 Payload Too Large` as soon as the accumulated length
    /// crosses `max`, so the peak is bounded by the cap rather than by what the
    /// client chose to send.
    pub async fn try_receive_bytes_within(&mut self, max: usize) -> Result<Bytes> {
        match std::mem::replace(&mut self.body, RequestBody::Buffered(Bytes::new())) {
            RequestBody::Buffered(b) => {
                if b.len() > max {
                    self.body = RequestBody::Failed(StatusCode::PAYLOAD_TOO_LARGE);
                    return Err(Error::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "request body too large",
                    ));
                }
                Ok(b)
            }
            RequestBody::Stream(cell) => {
                let Some(mut s) = cell.lock().ok().and_then(|mut g| g.take()) else {
                    return Ok(Bytes::new());
                };
                use futures_util::StreamExt;
                // Failed until proven whole, so that a caller who abandons this
                // read part-way does not find an empty body afterwards.
                self.body = RequestBody::Failed(StatusCode::BAD_REQUEST);
                let mut buf = bytes::BytesMut::new();
                while let Some(chunk) = s.next().await {
                    let chunk = chunk.inspect_err(|e| {
                        self.body = RequestBody::Failed(e.status());
                    })?;
                    // Check before extending, so the allocation never happens.
                    if buf.len().saturating_add(chunk.len()) > max {
                        self.body = RequestBody::Failed(StatusCode::PAYLOAD_TOO_LARGE);
                        return Err(Error::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "request body too large",
                        ));
                    }
                    buf.extend_from_slice(&chunk);
                }
                self.body = RequestBody::Buffered(Bytes::new());
                Ok(buf.freeze())
            }
            RequestBody::Failed(status) => {
                self.body = RequestBody::Failed(status);
                Err(failed(status))
            }
            RequestBody::Taken(failure) => {
                let status = failure.get().copied();
                self.body = RequestBody::Taken(failure);
                match status {
                    Some(status) => Err(failed(status)),
                    None => Ok(Bytes::new()),
                }
            }
        }
    }

    /// Take the body as a stream, without buffering it.
    ///
    /// This is how a large upload is processed without holding it in memory.
    /// Returns `None` if the body has already been consumed. A body that
    /// arrived buffered — from [`Call::new`] or a test client — yields a
    /// single-chunk stream, so a handler need not care which it got.
    ///
    /// A route's own `max_body_bytes` applies too.
    ///
    /// The server-wide `max_body_bytes` still applies: exceeding it surfaces as
    /// an error item in the stream rather than a `413`, because the response
    /// has usually begun by then.
    pub fn body_stream(&mut self) -> Option<BodyStream> {
        let stream: BodyStream =
            match std::mem::replace(&mut self.body, RequestBody::Buffered(Bytes::new())) {
                RequestBody::Stream(cell) => cell.lock().ok().and_then(|mut g| g.take())?,
                RequestBody::Buffered(b) if !b.is_empty() => {
                    Box::pin(futures_util::stream::once(async move { Ok(b) }))
                }
                RequestBody::Buffered(_) => return None,
                RequestBody::Failed(status) => {
                    self.body = RequestBody::Failed(status);
                    Box::pin(futures_util::stream::once(
                        async move { Err(failed(status)) },
                    ))
                }
                RequestBody::Taken(failure) => {
                    let status = failure.get().copied();
                    self.body = RequestBody::Taken(failure);
                    let status = status?;
                    Box::pin(futures_util::stream::once(
                        async move { Err(failed(status)) },
                    ))
                }
            };
        let max = self
            .get::<crate::extract::RouteBodyLimit>()
            .map_or(usize::MAX, |crate::extract::RouteBodyLimit(n)| n);
        // A body already failed stays as it is; any other one reports back.
        let failure = Arc::new(std::sync::OnceLock::new());
        if !matches!(self.body, RequestBody::Failed(_)) {
            self.body = RequestBody::Taken(failure.clone());
        }

        // The engine enforces the server-wide cap, so this only ever tightens.
        // Counting keeps the streaming property: a body is refused at the byte
        // that crosses the line, not after it has all been read.
        use futures_util::StreamExt;
        let mut seen = 0usize;
        Some(Box::pin(stream.map(move |chunk| {
            chunk
                .and_then(|bytes| {
                    seen = seen.saturating_add(bytes.len());
                    if seen > max {
                        return Err(Error::new(
                            http::StatusCode::PAYLOAD_TOO_LARGE,
                            "request body too large",
                        ));
                    }
                    Ok(bytes)
                })
                .inspect_err(|e| {
                    let _ = failure.set(e.status());
                })
        })))
    }

    /// Attach a streaming body. Used by the engine.
    pub(crate) fn with_body_stream(mut self, stream: BodyStream) -> Self {
        self.body = RequestBody::Stream(std::sync::Mutex::new(Some(stream)));
        self
    }

    /// Take the request body decoded as UTF-8, consuming it.
    ///
    /// Returns a `400 Bad Request` [`Error`] if the body is not
    /// valid UTF-8.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let mut call = Call::new(Method::POST, "/".parse().unwrap(), HeaderMap::new(), Bytes::from("ping"));
    /// assert_eq!(call.receive_text().await.unwrap(), "ping");
    /// # });
    /// ```
    pub async fn receive_text(&mut self) -> Result<String> {
        // `try_receive_bytes`, not `receive_bytes`: the latter swallows a read
        // error into an empty payload, which would turn an over-limit body into
        // an empty string rather than a `413`.
        let bytes = self.try_receive_bytes().await?;
        crate::extract::check_body_limit(self, bytes.len())?;
        String::from_utf8(bytes.to_vec())
            .map_err(|e| Error::bad_request(format!("body is not valid UTF-8: {e}")))
    }

    /// Insert a per-call typed value into the call's extension map, keyed by its
    /// type. Typically used by a middleware to attach context (e.g. an
    /// authenticated principal) that a downstream extractor or handler reads via
    /// [`get`](Call::get). Inserting a second value of the same type replaces
    /// the first.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    ///
    /// #[derive(Clone, PartialEq, Debug)]
    /// struct UserId(u32);
    ///
    /// let mut call = Call::new(Method::GET, "/".parse().unwrap(), HeaderMap::new(), Bytes::new());
    /// call.insert(UserId(7));
    /// assert_eq!(call.get::<UserId>(), Some(UserId(7)));
    /// ```
    pub fn insert<T: Clone + Send + Sync + 'static>(&mut self, value: T) {
        self.extensions.insert(value);
    }

    /// Get a clone of the per-call value of type `T` previously stored with
    /// [`insert`](Call::insert), or `None` if none was stored.
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    ///
    /// let call = Call::new(Method::GET, "/".parse().unwrap(), HeaderMap::new(), Bytes::new());
    /// assert_eq!(call.get::<u32>(), None);
    /// ```
    pub fn get<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.extensions.get::<T>().cloned()
    }

    // ---- response convenience (sync; body is in memory) ----

    /// Build a `200 OK` `text/plain` [`Response`] — a shorthand for
    /// [`Response::text`].
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method};
    /// use bytes::Bytes;
    ///
    /// let call = Call::new(Method::GET, "/".parse().unwrap(), HeaderMap::new(), Bytes::new());
    /// let res = call.respond_text("ok");
    /// assert_eq!(res.body.as_slice(), Some(&b"ok"[..]));
    /// ```
    pub fn respond_text(&self, body: impl Into<String>) -> Response {
        Response::text(body)
    }

    /// Build an empty-bodied [`Response`] with the given status — a shorthand
    /// for [`Response::new`].
    ///
    /// ```
    /// use churust_core::Call;
    /// use http::{HeaderMap, Method, StatusCode};
    /// use bytes::Bytes;
    ///
    /// let call = Call::new(Method::GET, "/".parse().unwrap(), HeaderMap::new(), Bytes::new());
    /// assert_eq!(call.respond_status(StatusCode::ACCEPTED).status, StatusCode::ACCEPTED);
    /// ```
    pub fn respond_status(&self, status: StatusCode) -> Response {
        Response::new(status)
    }
}

fn form_urlencoded_first(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let k = it.next().unwrap_or("");
        if k == key {
            let v = it.next().unwrap_or("");
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    // Minimal `+` and %XX decoding sufficient for v1 query parsing.
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `uri-host [ ":" port ]` (RFC 9110 §7.2): no userinfo, no IPv6 zone.
pub(crate) fn is_host_and_port(value: &[u8]) -> bool {
    let Ok(value) = std::str::from_utf8(value) else {
        return false;
    };
    let port = match value.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((ip, port)) if ip.parse::<std::net::Ipv6Addr>().is_ok() => port,
            _ => return false,
        },
        None => {
            let (name, port) = value.split_at(value.find(':').unwrap_or(value.len()));
            if name.is_empty() || !is_reg_name(name) {
                return false;
            }
            port
        }
    };
    port.is_empty()
        || port.strip_prefix(':').is_some_and(|p| {
            p.bytes().all(|b| b.is_ascii_digit()) && (p.is_empty() || p.parse::<u16>().is_ok())
        })
}

/// RFC 3986 `reg-name`, which also covers IPv4.
fn is_reg_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    while let Some(b) = bytes.next() {
        let ok = match b {
            b'%' => (0..2).all(|_| bytes.next().is_some_and(|h| h.is_ascii_hexdigit())),
            _ => b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&b),
        };
        if !ok {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(path: &str, body: &str) -> Call {
        Call::new(
            Method::GET,
            path.parse::<Uri>().unwrap(),
            HeaderMap::new(),
            Bytes::from(body.to_string()),
        )
    }

    #[test]
    fn reads_method_and_path() {
        let c = call("/a/b?x=1", "");
        assert_eq!(c.method(), &Method::GET);
        assert_eq!(c.path(), "/a/b");
    }

    #[test]
    fn parses_query() {
        let c = call("/s?q=hello+world&n=5", "");
        assert_eq!(c.query("q").as_deref(), Some("hello world"));
        assert_eq!(c.query("n").as_deref(), Some("5"));
        assert_eq!(c.query("missing"), None);
    }

    #[test]
    fn parses_query_percent_encoded() {
        let c = call("/s?q=hello%20world", "");
        assert_eq!(c.query("q").as_deref(), Some("hello world"));
    }

    #[test]
    fn parses_path_param() {
        let mut c = call("/users/42", "");
        let mut p = crate::call::Params::new();
        p.insert("id".to_string(), "42".to_string());
        c.set_params(p);
        let id: u64 = c.param("id").unwrap();
        assert_eq!(id, 42);
        assert!(c.param::<u64>("missing").is_err());
    }

    #[tokio::test]
    async fn receives_text_body() {
        let mut c = call("/", "payload");
        assert_eq!(c.receive_text().await.unwrap(), "payload");
    }

    #[test]
    fn state_round_trips() {
        use crate::state::StateMap;
        let mut c = call("/", "");
        let mut sm = StateMap::default();
        sm.insert(99u32);
        c.set_state(Some(std::sync::Arc::new(sm)));
        assert_eq!(*c.state::<u32>().unwrap(), 99);
    }

    #[test]
    fn the_uri_authority_outranks_a_disagreeing_host_header() {
        // Both spellings of the host can arrive at once: over HTTP/2 a peer may
        // append an ordinary `host` field beside `:authority` (h2 forwards it
        // untouched, and hyper builds the URI authority from the pseudo-header
        // alone), and over HTTP/1.1 an absolute-form target carries an
        // authority beside the mandatory `Host`. Both RFCs say the authority
        // is the request target and the header is to be ignored, so the guard
        // and anything else asking "which site is this for" must agree with
        // whatever an intermediary routed on.
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::HOST,
            http::HeaderValue::from_static("admin.example.com"),
        );
        let c = Call::new(
            Method::GET,
            "https://www.example.com/".parse::<Uri>().unwrap(),
            headers,
            Bytes::new(),
        );
        assert_eq!(c.host().as_deref(), Some("www.example.com"));
    }

    #[test]
    fn the_host_header_is_still_read_when_the_uri_has_no_authority() {
        // The origin-form HTTP/1.1 request, which is the overwhelmingly common
        // shape: the header is the only host signal there is.
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::HOST,
            http::HeaderValue::from_static("admin.example.com:8443"),
        );
        let c = Call::new(
            Method::GET,
            "/".parse::<Uri>().unwrap(),
            headers,
            Bytes::new(),
        );
        assert_eq!(c.host().as_deref(), Some("admin.example.com"));
    }

    #[test]
    fn extensions_round_trip() {
        #[derive(Clone, PartialEq, Debug)]
        struct User(u32);
        let mut c = call("/", "");
        assert!(c.get::<User>().is_none());
        c.insert(User(7));
        assert_eq!(c.get::<User>(), Some(User(7)));
    }

    #[tokio::test]
    async fn a_failed_body_stream_is_not_an_empty_body() {
        use futures_util::StreamExt;

        let chunks: BodyStream = Box::pin(futures_util::stream::once(async {
            Err(Error::new(StatusCode::REQUEST_TIMEOUT, "late"))
        }));
        let mut c = Call::new(
            Method::POST,
            "/".parse().unwrap(),
            HeaderMap::new(),
            Bytes::new(),
        )
        .with_body_stream(chunks);
        let mut body = c.body_stream().expect("a body");
        assert!(body.next().await.expect("an item").is_err());
        let again = c.try_receive_bytes().await.map_err(|e| e.status());
        assert_eq!(again, Err(StatusCode::REQUEST_TIMEOUT));
        let mut body = c.body_stream().expect("the failure");
        assert!(body.next().await.expect("an item").is_err());
    }
}
