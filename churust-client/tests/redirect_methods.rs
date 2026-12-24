//! Which method and body survive a redirect.
//!
//! Only a `POST` may be turned into a `GET` by a 301 or 302. Rewriting a
//! `DELETE` or `PUT` reports success for something that never happened.

use churust_client::Client;
use churust_core::{Call, Churust, Response};
use http::header::LOCATION;
use http::{HeaderValue, Method, StatusCode};

/// `/{code}` redirects to `/landing`, which says what reached it.
async fn server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Churust::server()
        .routing(|r| {
            for method in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
                r.method(method.clone(), "/{code}", |c: Call| async move {
                    let code = c.param::<u16>("code").unwrap();
                    Response::new(StatusCode::from_u16(code).unwrap())
                        .with_header(LOCATION, HeaderValue::from_static("/landing/here"))
                });
                r.method(method, "/landing/here", |mut c: Call| async move {
                    let method = c.method().clone();
                    let body = c.receive_text().await.unwrap();
                    format!("{method} {body}")
                });
            }
        })
        .build();
    tokio::spawn(async move { app.start_on(listener, std::future::pending()).await });
    base
}

#[tokio::test]
async fn only_a_post_becomes_a_get() {
    let base = server().await;
    let client = Client::new();
    for (status, sent, arrived) in [
        (301, Method::POST, "GET "),
        (302, Method::POST, "GET "),
        (303, Method::POST, "GET "),
        (301, Method::DELETE, "DELETE x"),
        (302, Method::DELETE, "DELETE x"),
        (302, Method::PUT, "PUT x"),
        (303, Method::PUT, "GET "),
        (307, Method::POST, "POST x"),
        (308, Method::DELETE, "DELETE x"),
    ] {
        let response = client
            .request(sent.clone(), format!("{base}/{status}"))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().unwrap(), arrived, "{status} {sent}");
    }
}
