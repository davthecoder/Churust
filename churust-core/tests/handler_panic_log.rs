//! What a panic writes to the log. A test binary of its own: `tracing` caches
//! whether a call site is wanted, and a sibling test without a subscriber can
//! settle that first.

use async_trait::async_trait;
use churust_core::{Call, Churust, Middleware, Next, Response, TestClient};
use std::sync::{Arc, Mutex};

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

/// Every `ERROR` event, as `field=value` text.
#[derive(Clone, Default)]
struct Errors(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for &Errors {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let mut all = self.0.lock().unwrap();
        let line = all.last_mut().expect("event started");
        line.push_str(&format!("{}={value:?} ", field.name()));
    }
}

impl tracing::Subscriber for Errors {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        self.0.lock().unwrap().push(String::new());
        event.record(&mut &*self);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_panic_is_logged_without_the_payload_query_or_body() {
    let errors = Errors::default();
    let _guard = tracing::subscriber::set_default(errors.clone());
    let mut builder = Churust::server();
    builder.add_middleware(Arc::new(Explode));
    let outer = TestClient::new(builder.build());
    let handler = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.post("/boom", boom);
            })
            .build(),
    );

    handler
        .post("/boom?token=hunter2")
        .body("pan=5555")
        .send()
        .await;
    outer.get("/").send().await;

    let seen = errors.0.lock().unwrap();
    assert_eq!(seen.len(), 2, "got: {seen:?}");
    assert!(
        seen[0].contains("POST") && seen[0].contains("/boom"),
        "{seen:?}"
    );
    for secret in ["4111", "hunter2", "5555"] {
        assert!(!seen.join(" ").contains(secret), "{seen:?}");
    }
}
