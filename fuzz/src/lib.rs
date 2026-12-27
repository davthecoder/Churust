//! Shared by the fuzz targets.
//!
//! Every target drives an app through `App::process`, which is public and takes
//! any bytes a header value may hold, including those from 0x80 up.

use bytes::Bytes;
use churust_core::App;
use http::{HeaderMap, HeaderValue, Method, Uri};
use std::future::Future;

/// Run `future` to completion on this thread's runtime.
pub fn block_on<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

/// The status, headers and body of one answer.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// Send one request. `None` when a header value is one no server would accept.
pub async fn send(
    app: &App,
    method: Method,
    uri: Uri,
    headers: &[(&'static str, &[u8])],
    body: &[u8],
) -> Option<Answer> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(*name, HeaderValue::from_bytes(value).ok()?);
    }
    let res = app
        .process(method, uri, map, Bytes::copy_from_slice(body))
        .await;
    Some(Answer {
        status: res.status.as_u16(),
        headers: res.headers,
        body: res.body.into_bytes().await.expect("a body"),
    })
}

/// Split at the first newline: the first line, and everything after it.
pub fn split_line(data: &[u8]) -> (&[u8], &[u8]) {
    match data.iter().position(|&b| b == b'\n') {
        Some(at) => (&data[..at], &data[at + 1..]),
        None => (data, &[]),
    }
}
