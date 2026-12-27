//! The server `.github/scripts/h2spec.sh` points h2spec at.
//!
//! h2spec sends requests to `/` with bodies, trailers and wrong lengths, so the
//! handler reads the whole body before answering. A handler that answers first
//! never sees what h2spec is checking.

use churust_core::Churust;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    Churust::server()
        .host("127.0.0.1")
        .port(8080)
        .routing(|r| {
            r.get("/", |body: String| async move {
                format!("h2spec target {body}")
            });
            r.post("/", |body: String| async move {
                format!("h2spec target {body}")
            });
        })
        .start()
        .await
}
