//! In-process test harness. Drives `App::process` directly — no socket bind.

use crate::app::App;
use crate::response::Response;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};

/// An in-process test client bound to an assembled [`App`].
///
/// `TestClient` drives [`App::process`](crate::App) directly — no socket is
/// bound and no runtime port is used — so tests are fast and hermetic. Build a
/// request with [`get`](TestClient::get) / [`post`](TestClient::post) /
/// [`put`](TestClient::put) / [`delete`](TestClient::delete) (or the generic
/// [`request`](TestClient::request)), then call
/// [`send`](TestRequest::send) to get a [`TestResponse`].
///
/// ```
/// use churust_core::{Churust, Call, TestClient};
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let app = Churust::server()
///     .routing(|r| { r.get("/", |_c: Call| async { "home" }); })
///     .build();
/// let res = TestClient::new(app).get("/").send().await;
/// assert_eq!(res.status().as_u16(), 200);
/// assert_eq!(res.text(), "home");
/// # });
/// ```
pub struct TestClient {
    app: App,
}

/// A builder for a single in-process test request.
///
/// Created by the [`TestClient`] verb methods. Chain [`header`](TestRequest::header)
/// and [`body`](TestRequest::body) to refine the request, then await
/// [`send`](TestRequest::send) to run it through the pipeline.
pub struct TestRequest<'c> {
    client: &'c TestClient,
    method: Method,
    uri: String,
    headers: HeaderMap,
    body: Bytes,
}

/// The response returned by the in-process pipeline, with inspection helpers.
///
/// Returned by [`TestRequest::send`]. Inspect it with [`status`](TestResponse::status),
/// [`header`](TestResponse::header), [`text`](TestResponse::text), and
/// [`body_bytes`](TestResponse::body_bytes).
///
/// The body is fully collected (streamed bodies are drained), so the accessors
/// are synchronous.
pub struct TestResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl TestClient {
    /// Create a client that drives the given assembled [`App`].
    pub fn new(app: App) -> Self {
        Self { app }
    }

    /// Begin building a request with an arbitrary `method` and `uri`. The verb
    /// helpers ([`get`](TestClient::get), [`post`](TestClient::post), etc.) call
    /// this for the common methods.
    ///
    /// ```
    /// use churust_core::{Churust, Call, TestClient};
    /// use http::Method;
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let app = Churust::server()
    ///     .routing(|r| { r.get("/", |_c: Call| async { "ok" }); })
    ///     .build();
    /// let res = TestClient::new(app).request(Method::GET, "/").send().await;
    /// assert_eq!(res.text(), "ok");
    /// # });
    /// ```
    pub fn request(&self, method: Method, uri: impl Into<String>) -> TestRequest<'_> {
        TestRequest {
            client: self,
            method,
            uri: uri.into(),
            headers: HeaderMap::new(),
            body: Bytes::new(),
        }
    }

    /// Begin building a `GET` request to `uri`.
    pub fn get(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::GET, uri)
    }
    /// Begin building a `POST` request to `uri`.
    pub fn post(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::POST, uri)
    }
    /// Begin building a `PUT` request to `uri`.
    pub fn put(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::PUT, uri)
    }
    /// Begin building a `DELETE` request to `uri`.
    pub fn delete(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::DELETE, uri)
    }
}

impl<'c> TestRequest<'c> {
    /// Set a request header, returning `self` for chaining.
    ///
    /// # Panics
    ///
    /// Panics if `value` is not a valid header value (this is a test helper, so
    /// it favors a clear failure over a `Result`).
    ///
    /// ```
    /// use churust_core::{Churust, Call, TestClient};
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let app = Churust::server()
    ///     .routing(|r| {
    ///         r.get("/", |c: Call| async move {
    ///             c.header("x-test").unwrap_or("none").to_string()
    ///         });
    ///     })
    ///     .build();
    /// let res = TestClient::new(app).get("/").header("x-test", "yes").send().await;
    /// assert_eq!(res.text(), "yes");
    /// # });
    /// ```
    pub fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_str(value).expect("valid header value"),
        );
        self
    }

    /// Set the request body, returning `self` for chaining.
    ///
    /// ```
    /// use churust_core::{Churust, Call, TestClient};
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let app = Churust::server()
    ///     .routing(|r| {
    ///         r.post("/echo", |mut c: Call| async move { c.receive_text().await });
    ///     })
    ///     .build();
    /// let res = TestClient::new(app).post("/echo").body("ping").send().await;
    /// assert_eq!(res.text(), "ping");
    /// # });
    /// ```
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    /// Run the request through the application pipeline and return the
    /// [`TestResponse`], consuming the builder.
    ///
    /// As on the server, the handler runs on a task of its own: it needs a
    /// Tokio runtime, it does not see task-locals set around this call, and it
    /// runs to completion even when the answer is `408`.
    ///
    /// # Panics
    ///
    /// Panics if the configured URI fails to parse.
    pub async fn send(self) -> TestResponse {
        let uri = self.uri.parse::<Uri>().expect("valid URI");
        let app = &self.client.app;
        let max_body = app.config().max_body_bytes;
        let timeout_ms = app.config().request_timeout_ms;
        // The server's own refusals never reach the pipeline, so it dresses
        // them in the security headers itself, and so does this.
        let refusal = |status: StatusCode, text: &'static str| {
            let mut res = Response::text(text).with_status(status);
            if let Some((set, over_tls)) = app.security_snapshot() {
                set.apply_to(&mut res.headers, over_tls);
            }
            res
        };
        let res = if self.body.len() > max_body {
            refusal(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large")
        } else {
            let deadline = crate::run::deadline(timeout_ms);
            let owned = app.clone();
            let process = async move {
                Ok(owned
                    .process(self.method, uri, self.headers, self.body)
                    .await)
            };
            crate::run::run(process, deadline, ())
                .await
                .unwrap_or_else(|status| {
                    refusal(status, status.canonical_reason().unwrap_or_default())
                })
        };
        let status = res.status;
        let headers = res.headers;
        let body = res.body.into_bytes().await.unwrap_or_default();
        TestResponse {
            status,
            headers,
            body,
        }
    }
}

impl TestResponse {
    /// The response status code.
    pub fn status(&self) -> StatusCode {
        self.status
    }
    /// The full response header map, for headers that may appear more than
    /// once — `Set-Cookie` above all, which must never be folded into one
    /// comma-separated value.
    pub fn headers(&self) -> &http::HeaderMap {
        &self.headers
    }

    /// The value of response header `name` as a string, or `None` if absent or
    /// not valid UTF-8. Matching is case-insensitive.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
    /// The raw response body bytes.
    pub fn body_bytes(&self) -> &Bytes {
        &self.body
    }
    /// The response body decoded as UTF-8 (lossily, so this never fails).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::Call;
    use crate::Churust;

    fn app() -> App {
        Churust::server()
            .routing(|r| {
                r.get("/", |_c: Call| async { "home" });
                r.post("/echo", |mut c: Call| async move {
                    c.receive_text().await.unwrap_or_default()
                });
            })
            .build()
    }

    #[tokio::test]
    async fn get_returns_body_and_status() {
        let client = TestClient::new(app());
        let res = client.get("/").send().await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.text(), "home");
    }

    #[tokio::test]
    async fn post_echoes_body() {
        let client = TestClient::new(app());
        let res = client.post("/echo").body("ping").send().await;
        assert_eq!(res.text(), "ping");
    }

    #[tokio::test]
    async fn missing_route_is_404() {
        let client = TestClient::new(app());
        let res = client.get("/nope").send().await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn collects_streamed_body() {
        use crate::body::Body;
        use crate::{Call, Churust};
        use bytes::Bytes;

        let app = Churust::server()
            .routing(|r| {
                r.get("/stream", |_c: Call| async {
                    let chunks = futures_util::stream::iter(vec![
                        Ok::<_, std::io::Error>(Bytes::from("foo")),
                        Ok(Bytes::from("bar")),
                    ]);
                    crate::Response::stream("text/plain", Body::from_stream(chunks))
                });
            })
            .build();
        let res = TestClient::new(app).get("/stream").send().await;
        assert_eq!(res.status(), http::StatusCode::OK);
        assert_eq!(res.text(), "foobar");
    }
}
