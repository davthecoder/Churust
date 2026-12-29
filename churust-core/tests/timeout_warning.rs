//! A `408` that leaves its handler running is logged.
//!
//! A binary of its own: the warning is rate-limited for the whole process.

use churust_core::{Call, Churust, TestClient};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Collects the message of every warning.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for &Warnings {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut &*self);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_408_that_leaves_the_handler_running_is_logged_once_a_second() {
    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let app = Churust::server()
        .request_timeout_ms(50)
        .routing(|r| {
            r.get("/", |_c: Call| async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                "late"
            });
        })
        .build();
    let client = TestClient::new(app);
    for _ in 0..2 {
        assert_eq!(client.get("/").send().await.status(), 408);
    }
    let seen = warnings.0.lock().unwrap();
    assert_eq!(seen.len(), 1, "got: {seen:?}");
    assert!(seen[0].contains("408"), "got: {seen:?}");
}
