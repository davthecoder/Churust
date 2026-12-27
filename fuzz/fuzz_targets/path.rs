#![no_main]
//! The input is a request path, sent to typed path routes and to
//! `canonical_path`.

use churust_core::path::canonical_path;
use churust_core::{App, Churust, Path};
use churust_fuzz::{block_on, send};
use http::{Method, Uri};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        Churust::server()
            .routing(|r| {
                r.get(
                    "/n/{id}",
                    |Path(id): Path<u64>| async move { id.to_string() },
                );
                r.get(
                    "/s/{a}/{b}",
                    |Path((a, b)): Path<(String, i8)>| async move { format!("{a} {b}") },
                );
                r.get(
                    "/w/{rest...}",
                    |Path(rest): Path<String>| async move { rest },
                );
            })
            .build()
    })
}

fuzz_target!(|data: &[u8]| {
    let Ok(path) = std::str::from_utf8(data) else {
        return;
    };
    if let Some(canonical) = canonical_path(path) {
        if let Some(again) = canonical_path(&canonical) {
            assert_eq!(again, canonical, "not idempotent for {path:?}");
        }
    }
    let Ok(uri) = path.parse::<Uri>() else {
        return;
    };
    if !path.starts_with('/') {
        return;
    }
    block_on(async {
        let res = send(app(), Method::GET, uri, &[], b"")
            .await
            .expect("no headers");
        assert!(res.status < 500, "{}", res.status);
    });
});
