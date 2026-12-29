//! A client-chosen `filename` must not be able to name a path.
#![cfg(feature = "multipart")]

use churust_core::{Call, Churust, Multipart, MultipartStream, TestClient};

const CASES: &[(&str, Option<&str>)] = &[
    ("a.txt", Some("a.txt")),
    ("../../etc/cron.d/x", Some("x")),
    ("..\\..\\windows\\evil.exe", Some("evil.exe")),
    ("/etc/passwd", Some("passwd")),
    ("C:evil.exe", Some("evil.exe")),
    ("C:C:evil.exe", Some("evil.exe")),
    ("a\0b\u{1}\u{7f}.txt", Some("ab.txt")),
    ("report 12:30.pdf", Some("report 12:30.pdf")),
    (".env", Some(".env")),
    ("..", None),
    (".", None),
    (".\0.", None),
    (".. ", None),
    ("dir/", None),
    ("", None),
];

fn body(filename: &str) -> String {
    format!(
        "--X\r\nContent-Disposition: form-data; name=\"f\"; filename=\"{filename}\"\r\n\r\nhi\r\n--X--\r\n"
    )
}

fn show(safe: Option<&str>, raw: Option<&str>) -> String {
    format!("{safe:?} {raw:?}")
}

async fn check(path: &str) {
    let app = Churust::server()
        .routing(|r| {
            r.post("/buffered", |form: Multipart| async move {
                let p = form.file("f").expect("still a file part");
                show(p.filename.as_deref(), p.untrusted_filename())
            });
            r.post("/streamed", |mut form: MultipartStream| async move {
                let f = form.next_field().await.unwrap().unwrap();
                assert!(!format!("{f:?}").contains("../"), "Debug leaks: {f:?}");
                show(f.filename(), f.untrusted_filename())
            });
            r.get("/", |_c: Call| async { "" });
        })
        .build();
    let client = TestClient::new(app);
    for (raw, safe) in CASES {
        let res = client
            .post(path)
            .header("content-type", "multipart/form-data; boundary=X")
            .body(body(raw))
            .send()
            .await;
        assert_eq!(res.text(), show(*safe, Some(raw)), "filename {raw:?}");
    }
}

#[tokio::test]
async fn a_buffered_filename_is_a_safe_basename() {
    check("/buffered").await;
}

#[tokio::test]
async fn a_streamed_filename_is_a_safe_basename() {
    check("/streamed").await;
}
