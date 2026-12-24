//! Path aliases, redirect targets, and limits that must hold the same way in
//! tests as on the wire.

use churust_core::{Call, Churust, PathPolicy, TestClient};
use http::StatusCode;

fn client(policy: PathPolicy) -> TestClient {
    TestClient::new(
        Churust::server()
            .path_policy(policy)
            .routing(|r| {
                r.get("/admin/secret", |_c: Call| async { "secret" });
                r.get("/files/{name}", |c: Call| async move {
                    c.param_raw("name").unwrap_or_default().to_string()
                });
            })
            .build(),
    )
}

#[tokio::test]
async fn a_needlessly_escaped_path_is_an_alias() {
    // `%61` is `a`: the same route, a spelling no prefix check recognises.
    let strict = client(PathPolicy::Strict);
    for alias in ["/%61dmin/secret", "/admin/%73ecret", "//%61dmin/secret"] {
        let res = strict.get(alias).send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{alias}");
    }
    let res = client(PathPolicy::Redirect)
        .get("/%61dmin/secret?x=%61")
        .send()
        .await;
    assert_eq!(res.header("location"), Some("/admin/secret?x=%61"));
}

#[tokio::test]
async fn an_escape_that_carries_meaning_is_left_alone() {
    let strict = client(PathPolicy::Strict);
    for path in [
        "/files/a%20b",
        "/files/a%2Fb",
        "/files/%2E%2E",
        "/files/%C3%A9",
    ] {
        let res = strict.get(path).send().await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn a_redirect_never_points_off_site() {
    // A browser reads `/\` as `//`, the start of another host.
    let res = client(PathPolicy::Redirect)
        .get(r"/\evil.com//x")
        .send()
        .await;
    assert_eq!(res.header("location"), Some("/%5Cevil.com/x"));
}

fn limited() -> TestClient {
    TestClient::new(
        Churust::server()
            .max_body_bytes(1024)
            .request_timeout_ms(50)
            .routing(|r| {
                r.post("/ignores", |_c: Call| async { "ok" });
                r.get("/slow", |_c: Call| async {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    "late"
                });
                r.post("/stream", |mut c: Call| async move {
                    use futures_util::StreamExt;
                    let mut stream = c.body_stream().unwrap();
                    while let Some(chunk) = stream.next().await {
                        chunk?;
                    }
                    churust_core::Result::Ok("read")
                })
                .max_body_bytes(8);
            })
            .build(),
    )
}

#[tokio::test]
async fn the_test_client_enforces_the_server_limits() {
    let client = limited();
    let too_big = client.post("/ignores").body(vec![0u8; 2048]).send().await;
    assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_big.header("x-content-type-options"), Some("nosniff"));

    let slow = client.get("/slow").send().await;
    assert_eq!(slow.status(), StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn a_route_cap_holds_for_a_handler_that_streams() {
    let client = limited();
    let small = client.post("/stream").body("1234").send().await;
    assert_eq!(small.status(), StatusCode::OK);
    let big = client.post("/stream").body("123456789").send().await;
    assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_wildcard_never_captures_a_dot_segment() {
    let client = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.get("/files/{path...}", |c: Call| async move {
                    c.param_raw("path").unwrap_or_default().to_string()
                });
            })
            .build(),
    );
    for path in ["/files/%2e%2e/etc", "/files/a/../../etc", "/files/a/%2E"] {
        let res = client.get(path).send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
    }
    // Only a whole segment counts.
    let res = client.get("/files/.well-known/a..b").send().await;
    assert_eq!(res.text(), ".well-known/a..b");
}

#[tokio::test]
async fn a_trailing_dot_does_not_change_the_host() {
    let client = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.get("/", |c: Call| async move { c.host().unwrap_or_default() });
            })
            .build(),
    );
    for host in ["admin.example.com.", "admin.example.com.:8080"] {
        let res = client.get("/").header("host", host).send().await;
        assert_eq!(res.text(), "admin.example.com", "{host}");
    }
}

fn slashed(policy: PathPolicy) -> TestClient {
    TestClient::new(
        Churust::server()
            .path_policy(policy)
            .routing(|r| {
                r.get("/admin", |_c: Call| async { "admin" });
                r.get("/users/{id}", |_c: Call| async { "user" });
                r.get("/docs/", |_c: Call| async { "docs" });
                r.get("/files/{path...}", |_c: Call| async { "file" });
            })
            .build(),
    )
}

#[tokio::test]
async fn an_added_trailing_slash_is_an_alias() {
    let strict = slashed(PathPolicy::Strict);
    for alias in ["/admin/", "/users/7/", "/%61dmin/"] {
        let res = strict.get(alias).send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{alias}");
        let head = strict.request(http::Method::HEAD, alias).send().await;
        assert_eq!(head.status(), StatusCode::NOT_FOUND, "HEAD {alias}");
    }

    let res = slashed(PathPolicy::Redirect)
        .get("/admin/?a=1")
        .send()
        .await;
    assert_eq!(res.header("location"), Some("/admin?a=1"));

    let res = slashed(PathPolicy::Collapse).get("/admin/").send().await;
    assert_eq!(res.text(), "admin");
}

#[tokio::test]
async fn a_trailing_slash_a_route_asked_for_is_not() {
    let strict = slashed(PathPolicy::Strict);
    // A wildcard uses the slash to name a directory, and a pattern registered
    // with one (a group's `"/"` included) keeps answering both spellings.
    for path in ["/files/", "/files/dir/", "/docs/", "/docs"] {
        let res = strict.get(path).send().await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn an_escaped_literal_segment_is_an_alias() {
    // `@` may be written either way on the wire, so `%40me` reaches `@me`
    // while a `starts_with("/@me")` check sees something else.
    let app = |policy| {
        TestClient::new(
            Churust::server()
                .path_policy(policy)
                .routing(|r| {
                    r.get("/@me/keys", |_c: Call| async { "keys" });
                    r.get("/a:b/{rest...}", |_c: Call| async { "wild" });
                    r.get("/a b", |_c: Call| async { "space" });
                    r.get("/users/{id}", |_c: Call| async { "user" });
                })
                .build(),
        )
    };
    let strict = app(PathPolicy::Strict);
    for alias in ["/%40me/keys", "/a%3Ab/x"] {
        let res = strict.get(alias).send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{alias}");
    }
    // A space has to be escaped, and a path value may escape what it likes.
    for path in ["/a%20b", "/users/ana%40example.com", "/@me/keys"] {
        let res = strict.get(path).send().await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
    let res = app(PathPolicy::Redirect).get("/%40me/keys").send().await;
    assert_eq!(res.header("location"), Some("/@me/keys"));
}

#[tokio::test]
async fn a_slash_registered_for_one_method_exempts_only_that_one() {
    let client = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.get("/admin", |_c: Call| async { "read" });
                r.post("/admin/", |_c: Call| async { "write" });
            })
            .build(),
    );
    let res = client.get("/admin/").send().await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = client.post("/admin/").send().await;
    assert_eq!(res.text(), "write");
}

fn literals(policy: PathPolicy) -> TestClient {
    TestClient::new(
        Churust::server()
            .path_policy(policy)
            .routing(|r| {
                r.get("/@me", |_c: Call| async { "me" });
                r.get("/users/{id}", |_c: Call| async { "user" });
                r.get("/@team x", |_c: Call| async { "team" });
                r.get("/a|b", |_c: Call| async { "pipe" });
                r.get("/café", |_c: Call| async { "cafe" });
            })
            .build(),
    )
}

#[tokio::test]
async fn a_literal_elsewhere_does_not_claim_a_parameter_value() {
    // `@me` is literal at the root, not under `/users`.
    let res = literals(PathPolicy::Strict)
        .get("/users/%40me")
        .send()
        .await;
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_literal_segment_has_exactly_one_spelling() {
    let strict = literals(PathPolicy::Strict);
    for (path, served) in [
        ("/%40team%20x", false),
        ("/@team%20x", true),
        ("/a|b", false),
        ("/a%7cb", false),
        ("/a%7Cb", true),
        ("/caf%c3%a9", false),
        ("/caf%C3%A9", true),
    ] {
        let res = strict.get(path).send().await;
        assert_eq!(res.status() == StatusCode::OK, served, "{path}");
    }
    let res = literals(PathPolicy::Redirect).get("/a|b").send().await;
    assert_eq!(res.header("location"), Some("/a%7Cb"));
}

#[tokio::test]
async fn a_host_guard_written_with_a_trailing_dot_still_matches() {
    let client = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.get("/", |_c: Call| async { "ok" })
                    .guard(churust_core::guard::host("example.com."));
            })
            .build(),
    );
    for host in ["example.com", "example.com."] {
        let res = client.get("/").header("host", host).send().await;
        assert_eq!(res.status(), StatusCode::OK, "{host}");
    }
}

#[tokio::test]
async fn a_literal_reached_after_backtracking_is_still_respelled() {
    // `/users/...` is a static branch that leads nowhere for these requests, so
    // `/{tenant}/...` serves them and `@admin` is literal there.
    let client = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.get("/users/list", |_c: Call| async { "list" });
                r.post("/users/@admin", |_c: Call| async { "write" });
                r.get("/{tenant}/@admin", |_c: Call| async { "admin" });
                r.get("/{tenant}/@files/{rest...}", |_c: Call| async { "file" });
            })
            .build(),
    );
    for alias in ["/users/%40admin", "/users/%40files/a"] {
        let res = client.get(alias).send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{alias}");
        let head = client.request(http::Method::HEAD, alias).send().await;
        assert_eq!(head.status(), StatusCode::NOT_FOUND, "HEAD {alias}");
    }
    let res = client.get("/users/@admin").send().await;
    assert_eq!(res.text(), "admin");
}
