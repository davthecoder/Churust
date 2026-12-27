#![no_main]
//! The input is the whole `Cookie` header. None of it is signed with the server
//! key, so the session must come out empty.

use churust_core::{App, Churust, Session, Sessions};
use churust_fuzz::{block_on, send};
use http::{Method, Uri};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        Churust::server()
            .install(Sessions::cookie("fuzz-key-never-used-to-sign-a-seed"))
            .routing(|r| {
                r.get("/", |session: Session| async move {
                    session.get("user").unwrap_or_else(|| "none".into())
                });
            })
            .build()
    })
}

fuzz_target!(|data: &[u8]| {
    block_on(async {
        let headers = [("cookie", data)];
        let Some(res) = send(app(), Method::GET, Uri::from_static("/"), &headers, b"").await else {
            return;
        };
        assert_eq!(res.status, 200);
        assert_eq!(&res.body[..], b"none", "a forged cookie was trusted");
    });
});
