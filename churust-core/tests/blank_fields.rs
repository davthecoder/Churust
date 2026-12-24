//! HTML forms submit every field, filled in or not. A blank one means "not
//! given" to an optional parameter.

use churust_core::{Churust, Form, Query, TestClient};
use http::StatusCode;
use std::net::IpAddr;

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Sort {
    Name,
}

#[derive(serde::Deserialize)]
struct Search {
    q: Option<String>,
    sort: Option<Sort>,
    ip: Option<IpAddr>,
}

fn describe(s: Search) -> String {
    let sort = s.sort.map(|Sort::Name| "name");
    format!("{:?} {:?} {:?}", s.q, sort, s.ip)
}

#[tokio::test]
async fn a_blank_optional_field_is_absent() {
    let client = TestClient::new(
        Churust::server()
            .routing(|r| {
                r.get("/", |Query(s): Query<Search>| async move { describe(s) });
                r.post("/", |Form(s): Form<Search>| async move { describe(s) });
            })
            .build(),
    );
    let query = client.get("/?q=&sort=&ip=").send().await;
    let form = client
        .post("/")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("q=&sort=&ip=")
        .send()
        .await;
    for res in [query, form] {
        assert_eq!(res.status(), StatusCode::OK, "{}", res.text());
        assert_eq!(res.text(), "None None None");
    }
}
