//! Run a request on a task of its own, so that abandoning the wait for it does
//! not abandon the handler.

use crate::response::Response;
use http::StatusCode;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use tracing::Instrument;

/// The instant a request starting now runs out of time, from the configured
/// `request_timeout_ms`. `None` when disabled (`0`) or too far off to represent.
pub(crate) fn deadline(timeout_ms: u64) -> Option<Instant> {
    (timeout_ms > 0)
        .then(|| Instant::now().checked_add(Duration::from_millis(timeout_ms)))
        .flatten()
}

/// Spawn `process` in the caller's span and wait for its response until
/// `deadline`.
///
/// `Err` is the status of a response the caller has to compose, which therefore
/// has not been through the pipeline: `408` for a passed deadline, `500` for a
/// task that failed or a panic in middleware. Returning it, or dropping this future, leaves the task running; `hold` is dropped when the task ends.
pub(crate) async fn run<F, H>(
    process: F,
    deadline: Option<Instant>,
    hold: H,
) -> Result<Response, StatusCode>
where
    F: Future<Output = Result<Response, StatusCode>> + Send + 'static,
    H: Send + 'static,
{
    let task = tokio::spawn(
        async move {
            let res = process.await;
            drop(hold);
            res
        }
        .instrument(tracing::Span::current()),
    );
    let joined = match deadline {
        Some(at) => tokio::time::timeout_at(at, task).await.map_err(|_| {
            warn_abandoned();
            StatusCode::REQUEST_TIMEOUT
        })?,
        None => task.await,
    };
    // Handler panics are caught inside `process`; this is the runtime going
    // away, or a panic outside that guard.
    joined
        .map_err(|e| {
            tracing::error!(error = %e, "request task failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
        .and_then(|res| res)
}

/// Say that a `408` left its handler running, at most once a second.
fn warn_abandoned() {
    static LAST: crate::engine::Throttle = crate::engine::Throttle::new(None);
    if crate::engine::once_a_second(&LAST) {
        tracing::warn!("request timed out, answering 408 while its handler keeps running");
    }
}
