//! `path()` has one spelling per path before any middleware runs.

use async_trait::async_trait;
use churust_core::{Call, Churust, Middleware, Next, PathPolicy, Phase, Response, TestClient};
use http::StatusCode;
use std::sync::{Arc, Mutex};

struct Spy(Arc<Mutex<String>>);

#[async_trait]
impl Middleware for Spy {
    async fn handle(&self, call: Call, next: Next) -> Response {
        *self.0.lock().unwrap() = call.path().to_string();
        if call.path().starts_with("/files/@internal") {
            return Response::new(StatusCode::FORBIDDEN);
        }
        next.run(call).await
    }
}

fn app(policy: PathPolicy, seen: Arc<Mutex<String>>) -> churust_core::App {
    let mut app = Churust::server().path_policy(policy).routing(|r| {
        r.get("/u/{name}", |c: Call| async move {
            format!("{}|{}", c.param_raw("name").unwrap(), c.uri().path())
        });
        r.get("/files/{p...}", |_c: Call| async { "file" });
    });
    app.add_middleware_in(Phase::Plugins, Arc::new(Spy(seen)));
    app.build()
}

#[tokio::test]
async fn every_spelling_reaches_middleware_as_one() {
    let seen = Arc::new(Mutex::new(String::new()));
    let client = TestClient::new(app(PathPolicy::Strict, seen.clone()));
    for (sent, canonical, value) in [
        ("/u/%40me", "/u/@me", "@me"),
        ("/u/a%3Ab%2Cc", "/u/a:b,c", "a:b,c"),
        ("/u/%21%2a%27%28%29", "/u/!*'()", "!*'()"),
        ("/u/caf%c3%a9", "/u/caf%C3%A9", "café"),
        ("/u/café", "/u/caf%C3%A9", "café"),
        ("/u/a|b", "/u/a%7Cb", "a|b"),
        ("/u/a%7cb", "/u/a%7Cb", "a|b"),
        ("/u/[^]", "/u/%5B%5E%5D", "[^]"),
        ("/u/%5b%5e%5d", "/u/%5B%5E%5D", "[^]"),
        ("/u/a%2fb", "/u/a%2Fb", "a/b"),
        ("/u/a%5cb", "/u/a%5Cb", "a\\b"),
        ("/u/100%25", "/u/100%25", "100%"),
        ("/u/%252e%2540", "/u/%252e%2540", "%2e%40"),
        ("/u/John%20Doe", "/u/John%20Doe", "John Doe"),
    ] {
        let res = client.get(sent).send().await;
        assert_eq!(res.status(), StatusCode::OK, "{sent}");
        assert_eq!(*seen.lock().unwrap(), canonical, "{sent}");
        // The captured value is what it was, and the URI is as sent.
        let uri: http::Uri = sent.parse().unwrap();
        assert_eq!(res.text(), format!("{value}|{}", uri.path()), "{sent}");
    }
}

#[tokio::test]
async fn an_escaped_prefix_meets_the_guard() {
    let client = TestClient::new(app(PathPolicy::Strict, Default::default()));
    for path in ["/files/%40internal", "/files/%40internal/x"] {
        let res = client.get(path).send().await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn dot_segments_are_refused_in_every_spelling() {
    for policy in [PathPolicy::Strict, PathPolicy::Redirect] {
        let client = TestClient::new(app(policy, Default::default()));
        for dot in ["..", ".", "%2E%2E", "%2e%2e", ".%2E", "%2e.", "%2E"] {
            for prefix in ["/u/", "/files/a/"] {
                let path = format!("{prefix}{dot}");
                let res = client.get(&path).send().await;
                assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
            }
        }
    }
}

#[tokio::test]
async fn aliases_are_still_refused_and_read_as_canonical() {
    let seen = Arc::new(Mutex::new(String::new()));
    let client = TestClient::new(app(PathPolicy::Strict, seen.clone()));
    for (sent, canonical) in [("//u//a", "/u/a"), ("/%75/a", "/u/a")] {
        let res = client.get(sent).send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{sent}");
        assert_eq!(*seen.lock().unwrap(), canonical, "{sent}");
    }
}

#[cfg(feature = "tower")]
#[tokio::test]
async fn a_tower_layer_does_not_undo_a_refusal() {
    use churust_core::tower::TowerMiddleware;
    let app = Churust::server()
        .routing(|r| {
            r.get(
                "/u/{name}",
                |c: Call| async move { c.uri().path().to_string() },
            );
        })
        .install(TowerMiddleware::new(tower_layer::Identity::new()))
        .build();
    let client = TestClient::new(app);
    let res = client.get("//u/a").send().await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(client.get("/u/%40").send().await.text(), "/u/%40");
}

#[tokio::test]
async fn the_trailing_slash_follows_the_route_that_serves() {
    for policy in [PathPolicy::Strict, PathPolicy::Collapse] {
        let seen = Arc::new(Mutex::new(String::new()));
        let mut app = Churust::server().path_policy(policy).routing(|r| {
            let echo = |c: Call| async move { c.path().to_string() };
            r.get("/", echo);
            r.get("/admin", echo);
            r.get("/dir/", echo);
            r.get("/u/{name}", echo);
            r.get("/files/{p...}", echo);
        });
        app.add_middleware_in(Phase::Plugins, Arc::new(Spy(seen.clone())));
        let client = TestClient::new(app.build());

        let mut cases = vec![
            ("/", "/"),
            ("/admin", "/admin"),
            ("/dir", "/dir/"),
            ("/dir/", "/dir/"),
            ("/files/a/", "/files/a/"),
            ("/files/a", "/files/a"),
        ];
        // Strict refuses these, so only Collapse serves them.
        if policy == PathPolicy::Collapse {
            cases.extend([
                ("/admin/", "/admin"),
                ("//admin//", "/admin"),
                ("/u/x/", "/u/x"),
            ]);
        }
        for (sent, path) in cases {
            for res in [
                client.get(sent).send().await,
                client.request(http::Method::HEAD, sent).send().await,
            ] {
                assert_eq!(res.status(), StatusCode::OK, "{policy:?} {sent}");
                assert_eq!(*seen.lock().unwrap(), path, "{policy:?} {sent}");
            }
            assert_eq!(client.get(sent).send().await.text(), path, "{sent}");
        }
    }
}

#[cfg(feature = "tower")]
#[tokio::test]
async fn a_path_too_long_for_a_layer_is_414() {
    use churust_core::tower::TowerMiddleware;
    let app = Churust::server()
        .routing(|r| {
            r.get("/u/{name}", |_c: Call| async { "ok" });
        })
        .install(TowerMiddleware::new(tower_layer::Identity::new()))
        .build();
    let path = format!("/u/{}", "|".repeat(23_000));
    let res = TestClient::new(app).get(&path).send().await;
    assert_eq!(res.status(), StatusCode::URI_TOO_LONG);
}
