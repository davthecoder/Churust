//! How the `Authorization` scheme is read and advertised.

use churust_auth::{Auth, Principal};
use churust_core::{Churust, TestClient};

#[tokio::test]
async fn the_scheme_is_matched_in_any_case() {
    let app = Churust::server()
        .install(Auth::bearer(|t| async move { (t == "good").then_some(t) }))
        .install(Auth::basic(
            |u, _p| async move { (u == "ada").then_some(u) },
        ))
        .routing(|r| {
            r.get("/", |p: Principal<String>| async move { p.0 });
        })
        .build();
    let client = TestClient::new(app);
    for header in ["BEARER good", "BeArEr good", "BASIC YWRhOmh1bnRlcjI="] {
        let res = client.get("/").header("authorization", header).send().await;
        assert_eq!(res.status().as_u16(), 200, "{header}");
    }
}

#[tokio::test]
async fn a_jwt_install_offers_bearer_next_to_basic() {
    #[derive(Clone, serde::Deserialize)]
    struct Claims {}
    let app = Churust::server()
        .install(Auth::jwt_hs256::<Claims>(b"secret"))
        .install(Auth::basic(
            |u, _p| async move { (u == "ada").then_some(u) },
        ))
        .routing(|r| {
            r.get("/", |_p: Principal<String>| async { "in" });
        })
        .build();
    let res = TestClient::new(app).get("/").send().await;
    let offered: Vec<_> = res
        .headers()
        .get_all("www-authenticate")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(offered.iter().any(|v| v == "Bearer"), "{offered:?}");
}
