#![no_main]
//! The first line is `Range`, the second `If-Range`, sent to a fixed file.

use churust_core::{App, Churust, StaticFiles};
use churust_fuzz::{block_on, send, split_line};
use http::{Method, Uri};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

const FILE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("churust-fuzz-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("a temp directory");
        std::fs::write(root.join("file.txt"), FILE).expect("write the file");
        Churust::server()
            .routing(move |r| {
                r.get("/{path...}", StaticFiles::dir(root.clone()).handler());
            })
            .build()
    })
}

fuzz_target!(|data: &[u8]| {
    let (range, rest) = split_line(data);
    let (if_range, _) = split_line(rest);
    let mut headers = vec![("range", range)];
    if !if_range.is_empty() {
        headers.push(("if-range", if_range));
    }
    block_on(async {
        let uri = Uri::from_static("/file.txt");
        let Some(res) = send(app(), Method::GET, uri, &headers, b"").await else {
            return;
        };
        assert!(res.status < 500, "{}", res.status);
        if res.status == 206 {
            let body = String::from_utf8_lossy(&res.body);
            assert!(FILE.contains(body.as_ref()), "{body:?}");
        }
    });
});
