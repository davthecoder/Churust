#![cfg(feature = "fs")]
//! `If-Range` may carry bytes that are not ASCII. A validator the server cannot
//! read does not match, so the whole file is sent.

use bytes::Bytes;
use churust_core::{Churust, StaticFiles};
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};

#[tokio::test]
async fn an_unreadable_if_range_sends_the_whole_file() {
    let root = std::env::temp_dir().join(format!("churust-if-range-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("file.txt"), "0123456789").unwrap();
    let app = Churust::server()
        .routing(move |r| {
            r.get("/{path...}", StaticFiles::dir(root.clone()).handler());
        })
        .build();

    let mut headers = HeaderMap::new();
    headers.insert("range", HeaderValue::from_static("bytes=0-4"));
    headers.insert("if-range", HeaderValue::from_bytes(b"\"\xff\"").unwrap());
    let res = app
        .process(
            Method::GET,
            Uri::from_static("/file.txt"),
            headers,
            Bytes::new(),
        )
        .await;

    assert_eq!(res.status, StatusCode::OK);
}
