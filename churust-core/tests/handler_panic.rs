//! A panic becomes a `500` that is treated like any other error response.

use async_trait::async_trait;
use churust_core::{Call, Churust, Middleware, Next, Phase, Response, TestClient};
use http::StatusCode;
use std::sync::{Arc, Mutex};

/// Records the status each response had on its way out, and stamps it, the way
/// a logging or CORS layer would.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<u16>>>);

#[async_trait]
impl Middleware for Seen {
    async fn handle(&self, call: Call, next: Next) -> Response {
        let mut res = next.run(call).await;
        self.0.lock().unwrap().push(res.status.as_u16());
        res.headers
            .insert("x-seen", http::HeaderValue::from_static("1"));
        res
    }
}

struct Explode;

#[async_trait]
impl Middleware for Explode {
    async fn handle(&self, _call: Call, _next: Next) -> Response {
        panic!("middleware exploded");
    }
}

async fn boom(_c: Call) -> &'static str {
    panic!("card=4111111111111111")
}

#[tokio::test]
async fn a_handler_panic_flows_back_through_the_pipeline() {
    let seen = Seen::default();
    let scoped = Seen::default();
    let inner = scoped.clone();
    let mut builder = Churust::server().on_error(|status, _call| {
        (status == StatusCode::INTERNAL_SERVER_ERROR)
            .then(|| Response::text("custom page").with_status(status))
    });
    builder.add_middleware_in(Phase::Setup, Arc::new(seen.clone()));
    let app = builder
        .routing(move |r| {
            r.get("/boom", boom);
            r.route("/scoped", |r| {
                r.intercept(inner.clone());
                r.get("/boom", boom);
            });
        })
        .build();
    let client = TestClient::new(app);

    for path in ["/boom", "/scoped/boom"] {
        let res = client.get(path).send().await;
        assert_eq!(res.status(), 500);
        assert_eq!(res.text(), "custom page", "{path}: on_error skipped");
        assert_eq!(res.header("x-seen"), Some("1"), "{path}");
        assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    }
    assert_eq!(*seen.0.lock().unwrap(), [500, 500]);
    assert_eq!(*scoped.0.lock().unwrap(), [500], "scoped layer skipped");
}

#[tokio::test]
async fn a_middleware_panic_still_carries_security_headers() {
    let mut builder = Churust::server();
    builder.add_middleware(Arc::new(Explode));
    let res = TestClient::new(builder.build()).get("/").send().await;
    assert_eq!(res.status(), 500);
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
}

/// The same over a socket, where the transport composes the `500`.
#[tokio::test]
async fn a_middleware_panic_over_tcp_still_carries_security_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut builder = Churust::server();
    builder.add_middleware(Arc::new(Explode));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(churust_core::engine::serve_on(
        builder.build(),
        listener,
        std::future::pending(),
    ));

    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    sock.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut text = String::new();
    sock.read_to_string(&mut text).await.unwrap();
    server.abort();

    assert!(text.starts_with("HTTP/1.1 500"), "{text}");
    assert!(text.contains("x-content-type-options: nosniff"), "{text}");
}

/// Counts writes, as a server-side store would receive them.
#[derive(Clone, Default)]
struct Writes(Arc<Mutex<usize>>);

#[async_trait]
impl churust_core::SessionStore for Writes {
    async fn load(&self, _raw: &str) -> Option<std::collections::BTreeMap<String, String>> {
        None
    }

    async fn store(
        &self,
        _data: &std::collections::BTreeMap<String, String>,
        _previous: Option<&str>,
    ) -> churust_core::Result<Option<String>> {
        *self.0.lock().unwrap() += 1;
        Ok(Some("id".into()))
    }
}

async fn pay_then_boom(s: churust_core::Session) -> &'static str {
    s.set("paid", "true");
    panic!("after the write")
}

#[tokio::test]
async fn a_panicked_request_persists_no_session_change() {
    let writes = Writes::default();
    let app = Churust::server()
        .install(churust_core::Sessions::with_store(writes.clone()))
        .routing(|r| {
            r.get("/pay", pay_then_boom);
            r.route("/scoped", |r| {
                r.intercept(Seen::default());
                r.get("/pay", pay_then_boom);
            });
            // The panic is in a scoped layer, after the handler wrote.
            r.route("/late", |r| {
                r.intercept(ExplodeAfter);
                r.get("/pay", |s: churust_core::Session| async move {
                    s.set("paid", "true");
                    "ok"
                });
            });
        })
        .build();
    let client = TestClient::new(app);

    for path in ["/pay", "/scoped/pay", "/late/pay"] {
        let res = client.get(path).send().await;
        assert_eq!(res.status(), 500, "{path}");
        assert_eq!(res.header("set-cookie"), None, "{path}");
    }
    assert_eq!(*writes.0.lock().unwrap(), 0);
}

struct ExplodeAfter;

#[async_trait]
impl Middleware for ExplodeAfter {
    async fn handle(&self, call: Call, next: Next) -> Response {
        next.run(call).await;
        panic!("after the handler");
    }
}
