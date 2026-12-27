#![no_main]
//! The first line is the boundary parameter, the rest is the body. The buffered
//! and the streaming parser must agree on what the body holds.

use churust_core::{App, Churust, Multipart, MultipartStream, Result};
use churust_fuzz::{block_on, send, split_line};
use http::{Method, Uri};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        Churust::server()
            .routing(|r| {
                r.post("/buffered", |form: Multipart| async move {
                    form.parts()
                        .iter()
                        .map(|p| format!("{:?} {:?};", p.name, p.bytes))
                        .collect::<String>()
                });
                r.post("/streamed", |mut form: MultipartStream| async move {
                    let mut seen = String::new();
                    while let Some(mut field) = form.next_field().await? {
                        let name = field.name().to_string();
                        let bytes = field.bytes().await?;
                        seen.push_str(&format!("{name:?} {bytes:?};"));
                    }
                    Result::Ok(seen)
                });
            })
            .build()
    })
}

fuzz_target!(|data: &[u8]| {
    let (boundary, body) = split_line(data);
    let content_type = [b"multipart/form-data; boundary=", boundary].concat();
    let headers = [("content-type", &content_type[..])];
    block_on(async {
        let post =
            |path: &'static str| send(app(), Method::POST, Uri::from_static(path), &headers, body);
        let (Some(buffered), Some(streamed)) = (post("/buffered").await, post("/streamed").await)
        else {
            return;
        };
        assert!(buffered.status < 500, "{}", buffered.status);
        assert!(streamed.status < 500, "{}", streamed.status);
        assert_eq!(
            buffered.status < 300,
            streamed.status < 300,
            "buffered {} vs streamed {}",
            buffered.status,
            streamed.status
        );
        if buffered.status < 300 {
            assert_eq!(buffered.body, streamed.body);
        }
    });
});
