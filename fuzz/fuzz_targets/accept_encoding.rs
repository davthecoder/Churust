#![no_main]
//! The input is `Accept-Encoding`. A response must never use an encoding the
//! client did not offer.

use churust_compression::Compression;
use churust_core::{App, Call, Churust};
use churust_fuzz::{block_on, send};
use http::{Method, Uri};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        Churust::server()
            .install(Compression::new().min_size(1))
            .routing(|r| {
                r.get("/", |_call: Call| async { "churust ".repeat(64) });
            })
            .build()
    })
}

fuzz_target!(|data: &[u8]| {
    block_on(async {
        let headers = [("accept-encoding", data)];
        let Some(res) = send(app(), Method::GET, Uri::from_static("/"), &headers, b"").await else {
            return;
        };
        assert!(res.status < 500, "{}", res.status);
        if let Some(used) = res.headers.get("content-encoding") {
            let used = used.to_str().expect("an ASCII encoding name");
            let offered = String::from_utf8_lossy(data).to_ascii_lowercase();
            assert!(
                offered.contains(used) || offered.contains('*'),
                "answered {used} to {offered:?}"
            );
        }
    });
});
