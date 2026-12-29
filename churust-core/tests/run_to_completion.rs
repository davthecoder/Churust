//! A handler that has started runs to completion, whatever the client does.

use churust_core::{App, AppBuilder, Body, Call, Churust, Response, RouteBuilder};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::sleep;

/// How long the handlers work; long enough for the client to leave first.
const WORK: Duration = Duration::from_millis(500);

async fn serve(timeout_ms: u64, routes: impl FnOnce(&mut RouteBuilder)) -> SocketAddr {
    let builder = Churust::server().request_timeout_ms(timeout_ms);
    start(builder, routes).await
}

async fn start(builder: AppBuilder, routes: impl FnOnce(&mut RouteBuilder)) -> SocketAddr {
    listen(builder.routing(routes).build()).await
}

async fn listen(app: App) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        app.start_on(listener, std::future::pending())
            .await
            .unwrap();
    });
    addr
}

#[derive(Clone, Default)]
struct Count {
    started: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}

impl Count {
    fn route(&self, r: &mut RouteBuilder) {
        let count = self.clone();
        r.post("/work", move |_c: Call| {
            let count = count.clone();
            async move {
                count.started.fetch_add(1, Ordering::SeqCst);
                sleep(WORK).await;
                count.finished.fetch_add(1, Ordering::SeqCst);
                "done"
            }
        });
    }

    async fn assert_one_finished(&self) {
        sleep(WORK * 2).await;
        assert_eq!(self.started.load(Ordering::SeqCst), 1, "never started");
        assert_eq!(self.finished.load(Ordering::SeqCst), 1, "cut off");
    }
}

/// What a handler got from reading its body.
type Seen = Arc<Mutex<Option<Result<usize, u16>>>>;

fn upload_route(seen: &Seen, r: &mut RouteBuilder) {
    let seen = seen.clone();
    r.post("/upload", move |mut c: Call| {
        let seen = seen.clone();
        async move {
            let got = c.try_receive_bytes_within(1024).await;
            *seen.lock().unwrap() = Some(got.map(|b| b.len()).map_err(|e| e.status().as_u16()));
            "read"
        }
    });
}

async fn send(addr: SocketAddr, path: &str, length: usize, body: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n{body}"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

async fn read_all(mut stream: TcpStream) -> String {
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn a_disconnected_http1_handler_finishes() {
    let count = Count::default();
    let addr = serve(30_000, |r| count.route(r)).await;
    let stream = send(addr, "/work", 0, "").await;
    sleep(Duration::from_millis(100)).await;
    drop(stream);
    count.assert_one_finished().await;
}

async fn h2_client(addr: SocketAddr) -> h2::client::SendRequest<bytes::Bytes> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (client, connection) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(connection);
    client.ready().await.unwrap()
}

#[tokio::test]
async fn a_reset_http2_handler_finishes() {
    let count = Count::default();
    let addr = serve(30_000, |r| count.route(r)).await;
    let mut client = h2_client(addr).await;
    let request = http::Request::post(format!("http://{addr}/work"))
        .body(())
        .unwrap();
    let (_response, mut stream) = client.send_request(request, true).unwrap();
    sleep(Duration::from_millis(100)).await;
    stream.send_reset(h2::Reason::CANCEL);
    count.assert_one_finished().await;
}

#[tokio::test]
async fn a_reset_http2_body_is_an_error() {
    let seen = Seen::default();
    let addr = serve(30_000, |r| upload_route(&seen, r)).await;
    let mut client = h2_client(addr).await;
    // No `content-length`, so only the reset says the body is incomplete.
    let request = http::Request::post(format!("http://{addr}/upload"))
        .body(())
        .unwrap();
    let (_response, mut stream) = client.send_request(request, false).unwrap();
    stream.send_data("abc".into(), false).unwrap();
    sleep(Duration::from_millis(100)).await;
    stream.send_reset(h2::Reason::CANCEL);
    sleep(Duration::from_millis(300)).await;
    assert!(matches!(*seen.lock().unwrap(), Some(Err(_))), "{seen:?}");
}

#[tokio::test]
async fn a_timed_out_handler_finishes() {
    let count = Count::default();
    let addr = serve(100, |r| count.route(r)).await;
    let text = read_all(send(addr, "/work", 0, "").await).await;
    assert!(text.starts_with("HTTP/1.1 408"), "got: {text}");
    count.assert_one_finished().await;
}

#[tokio::test]
async fn a_panic_after_disconnect_leaves_the_server_up() {
    let panicked = Arc::new(AtomicUsize::new(0));
    let flag = panicked.clone();
    let addr = serve(30_000, move |r| {
        r.post("/boom", move |_c: Call| {
            let flag = flag.clone();
            async move {
                sleep(WORK).await;
                if flag.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("after the client left");
                }
                "not reached"
            }
        });
        r.get("/", |_c: Call| async { "up" });
    })
    .await;
    let stream = send(addr, "/boom", 0, "").await;
    sleep(Duration::from_millis(100)).await;
    drop(stream);
    sleep(WORK * 2).await;
    assert_eq!(
        panicked.load(Ordering::SeqCst),
        1,
        "the handler was cut off"
    );

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let text = read_all(stream).await;
    assert!(text.starts_with("HTTP/1.1 200"), "got: {text}");
}

#[tokio::test]
async fn a_half_sent_body_is_an_error() {
    let seen = Seen::default();
    let addr = serve(30_000, |r| upload_route(&seen, r)).await;
    let stream = send(addr, "/upload", 10, "abc").await;
    sleep(Duration::from_millis(100)).await;
    drop(stream);
    sleep(Duration::from_millis(300)).await;
    assert!(matches!(*seen.lock().unwrap(), Some(Err(_))), "{seen:?}");
}

#[tokio::test]
async fn a_stalled_body_fails_at_the_deadline() {
    let seen = Seen::default();
    let addr = serve(200, |r| upload_route(&seen, r)).await;
    let _stream = send(addr, "/upload", 10, "abc").await;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(*seen.lock().unwrap(), Some(Err(408)));
}

/// The least a subscriber can be while still knowing which span is current.
#[derive(Default)]
struct Spans {
    names: Mutex<Vec<&'static tracing::Metadata<'static>>>,
    entered: Mutex<Vec<u64>>,
    /// The `running` field of the last event that had one.
    running: Arc<Mutex<Option<u64>>>,
}

impl tracing::field::Visit for &Spans {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "running" {
            *self.running.lock().unwrap() = Some(value);
        }
    }
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl tracing::Subscriber for Spans {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut names = self.names.lock().unwrap();
        names.push(span.metadata());
        tracing::span::Id::from_u64(names.len() as u64)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut &*self);
    }
    fn enter(&self, span: &tracing::span::Id) {
        self.entered.lock().unwrap().push(span.into_u64());
    }
    fn exit(&self, _: &tracing::span::Id) {
        self.entered.lock().unwrap().pop();
    }
    fn current_span(&self) -> tracing_core::span::Current {
        match self.entered.lock().unwrap().last() {
            Some(&id) => tracing_core::span::Current::new(
                tracing::span::Id::from_u64(id),
                self.names.lock().unwrap()[id as usize - 1],
            ),
            None => tracing_core::span::Current::none(),
        }
    }
}

#[tokio::test]
async fn the_handler_keeps_the_callers_span() {
    use tracing::Instrument;

    let _guard = tracing::subscriber::set_default(Spans::default());
    let seen = Arc::new(Mutex::new(None));
    let inner = seen.clone();
    let app = Churust::server()
        .routing(move |r| {
            r.get("/", move |_c: Call| {
                let inner = inner.clone();
                async move {
                    *inner.lock().unwrap() = tracing::Span::current().id();
                    "ok"
                }
            });
        })
        .build();
    let span = tracing::info_span!("caller");
    let id = span.id();
    churust_core::TestClient::new(app)
        .get("/")
        .send()
        .instrument(span)
        .await;
    assert!(id.is_some());
    assert_eq!(*seen.lock().unwrap(), id);
}

#[tokio::test]
async fn a_drained_body_stream_can_be_polled_again() {
    use futures_util::StreamExt;

    let addr = serve(30_000, |r| {
        r.post("/drain", |mut c: Call| async move {
            let mut body = c.body_stream().expect("a body");
            while body.next().await.is_some() {}
            assert!(body.next().await.is_none());
            "drained"
        });
    })
    .await;
    let text = read_all(send(addr, "/drain", 3, "abc").await).await;
    assert!(text.starts_with("HTTP/1.1 200"), "got: {text}");
}

#[tokio::test]
async fn a_408_tells_an_http1_client_to_close() {
    let seen = Seen::default();
    let addr = serve(200, |r| {
        upload_route(&seen, r);
        r.post("/slow", |c: Call| async move {
            sleep(WORK * 4).await;
            drop(c);
            "late"
        });
    })
    .await;
    // A keep-alive request, so the header is the server's own choice.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!("POST /slow HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 10\r\n\r\nabc");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    // The socket itself stays open while the handler holds the unread body.
    let _ = tokio::time::timeout(WORK, stream.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).to_lowercase();
    assert!(text.starts_with("http/1.1 408"), "got: {text}");
    assert!(text.contains("connection: close"), "got: {text}");
}

#[tokio::test]
async fn a_streaming_echo_outlives_the_deadline() {
    let addr = serve(200, |r| {
        r.post("/echo", |mut c: Call| async move {
            let body = c.body_stream().expect("a body");
            Response::stream("text/plain", Body::from_stream(body))
        });
    })
    .await;
    let mut stream = send(addr, "/echo", 6, "abc").await;
    sleep(WORK).await;
    stream.write_all(b"def").await.unwrap();
    let text = read_all(stream).await;
    assert!(text.contains("abc") && text.contains("def"), "got: {text}");
    assert!(text.ends_with("0\r\n\r\n"), "cut off: {text}");
}

#[tokio::test]
async fn a_failed_body_stays_failed() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let inner = seen.clone();
    let addr = serve(200, move |r| {
        r.post("/twice", move |mut c: Call| {
            let inner = inner.clone();
            async move {
                for _ in 0..2 {
                    let got = c.try_receive_bytes().await;
                    let got = got.map(|b| b.len()).map_err(|e| e.status().as_u16());
                    inner.lock().unwrap().push(got);
                }
                "read"
            }
        });
    })
    .await;
    let _stream = send(addr, "/twice", 10, "abc").await;
    sleep(WORK).await;
    assert_eq!(*seen.lock().unwrap(), [Err(408), Err(408)]);
}

#[tokio::test]
async fn an_over_limit_body_stays_refused() {
    use futures_util::StreamExt;

    let app = Churust::server()
        .routing(|r| {
            r.post("/", |mut c: Call| async move {
                let first = c.try_receive_bytes_within(1).await.map_err(|e| e.status());
                let second = c.try_receive_bytes().await.map_err(|e| e.status());
                let third = match c.body_stream() {
                    Some(mut s) => s.next().await.map(|r| r.map_err(|e| e.status())),
                    None => None,
                };
                format!("{first:?} {second:?} {third:?}")
            });
        })
        .build();
    let res = churust_core::TestClient::new(app)
        .post("/")
        .body("abc")
        .send()
        .await;
    assert_eq!(res.text(), "Err(413) Err(413) Some(Err(413))");
}

/// A panic payload that panics again when the server drops it, which is past
/// the handler's own panic guard.
struct Bomb;

impl Drop for Bomb {
    fn drop(&mut self) {
        panic!("dropping the payload");
    }
}

#[tokio::test]
async fn a_failed_request_task_answers_500_with_security_headers() {
    let addr = serve(30_000, |r| {
        r.post("/bomb", |_c: Call| async {
            if true {
                std::panic::panic_any(Bomb);
            }
            "not reached"
        });
    })
    .await;
    let text = read_all(send(addr, "/bomb", 0, "").await)
        .await
        .to_lowercase();
    assert!(text.starts_with("http/1.1 500"), "got: {text}");
    assert!(
        text.contains("x-content-type-options: nosniff"),
        "got: {text}"
    );
}

/// Send a `/work` request and give it time to reach the handler.
async fn occupy(addr: SocketAddr) -> TcpStream {
    let stream = send(addr, "/work", 0, "").await;
    sleep(Duration::from_millis(100)).await;
    stream
}

async fn post_work(addr: SocketAddr) -> String {
    read_all(send(addr, "/work", 0, "").await)
        .await
        .to_lowercase()
}

#[tokio::test]
async fn a_full_server_answers_503() {
    let count = Count::default();
    let builder = Churust::server().max_in_flight_requests(1);
    let addr = start(builder, |r| count.route(r)).await;
    let _first = occupy(addr).await;
    let text = post_work(addr).await;
    assert!(text.starts_with("http/1.1 503"), "got: {text}");
    assert!(
        text.contains("x-content-type-options: nosniff"),
        "got: {text}"
    );
    count.assert_one_finished().await;
}

#[tokio::test]
async fn a_503_with_an_unread_body_closes_the_connection() {
    let count = Count::default();
    let builder = Churust::server().max_in_flight_requests(1);
    let addr = start(builder, |r| count.route(r)).await;
    let _first = occupy(addr).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!("POST /work HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 10\r\n\r\nabc");
    stream.write_all(head.as_bytes()).await.unwrap();
    let text = read_all(stream).await.to_lowercase();
    assert!(text.starts_with("http/1.1 503"), "got: {text}");
    assert!(text.contains("connection: close"), "got: {text}");
}

#[tokio::test]
async fn an_abandoned_handler_still_counts() {
    let count = Count::default();
    let builder = Churust::server().max_in_flight_requests(1);
    let addr = start(builder, |r| count.route(r)).await;
    drop(occupy(addr).await);
    let text = post_work(addr).await;
    assert!(text.starts_with("http/1.1 503"), "got: {text}");
    sleep(WORK).await;
    let text = post_work(addr).await;
    assert!(text.starts_with("http/1.1 200"), "got: {text}");
}

#[tokio::test]
async fn reset_streams_do_not_exceed_the_connection_cap() {
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (inner, top) = (running.clone(), peak.clone());
    let builder = Churust::server().h2_max_concurrent_streams(2);
    let addr = start(builder, move |r| {
        r.post("/work", move |_c: Call| {
            let (running, peak) = (inner.clone(), top.clone());
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                sleep(WORK).await;
                running.fetch_sub(1, Ordering::SeqCst);
                "done"
            }
        });
    })
    .await;
    let mut client = h2_client(addr).await;
    for _ in 0..20 {
        client = client.ready().await.unwrap();
        let request = http::Request::post(format!("http://{addr}/work"))
            .body(())
            .unwrap();
        let (_response, mut stream) = client.send_request(request, true).unwrap();
        sleep(Duration::from_millis(10)).await;
        stream.send_reset(h2::Reason::CANCEL);
    }
    sleep(WORK * 3).await;
    assert_eq!(peak.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_request_reset_while_waiting_never_starts() {
    let count = Count::default();
    let builder = Churust::server().h2_max_concurrent_streams(1);
    let addr = start(builder, |r| count.route(r)).await;
    let mut client = h2_client(addr).await;
    let request = || {
        http::Request::post(format!("http://{addr}/work"))
            .body(())
            .unwrap()
    };
    // The first is reset too: h2 frees its stream, not its handler's place.
    for _ in 0..2 {
        client = client.ready().await.unwrap();
        let (_response, mut stream) = client.send_request(request(), true).unwrap();
        sleep(Duration::from_millis(100)).await;
        stream.send_reset(h2::Reason::CANCEL);
    }
    count.assert_one_finished().await;
}

#[tokio::test]
async fn zero_means_unlimited() {
    let count = Count::default();
    let builder = Churust::server()
        .max_in_flight_requests(0)
        .h2_max_concurrent_streams(0);
    let addr = start(builder, |r| count.route(r)).await;
    let (a, b, c) = tokio::join!(post_work(addr), post_work(addr), post_work(addr));
    for text in [a, b, c] {
        assert!(text.starts_with("http/1.1 200"), "got: {text}");
    }
}

#[tokio::test]
async fn a_request_still_waiting_at_the_deadline_gets_408_and_never_starts() {
    let count = Count::default();
    let builder = Churust::server()
        .request_timeout_ms(100)
        .h2_max_concurrent_streams(1);
    let addr = start(builder, |r| count.route(r)).await;
    let mut client = h2_client(addr).await;
    for _ in 0..2 {
        client = client.ready().await.unwrap();
        let request = http::Request::post(format!("http://{addr}/work"))
            .body(())
            .unwrap();
        let (response, _stream) = client.send_request(request, true).unwrap();
        assert_eq!(response.await.unwrap().status(), 408);
    }
    count.assert_one_finished().await;
}

#[tokio::test]
async fn clones_of_an_app_share_one_total_cap() {
    let count = Count::default();
    let app = Churust::server()
        .max_in_flight_requests(1)
        .routing(|r| count.route(r))
        .build();
    let (first, second) = (listen(app.clone()).await, listen(app).await);
    let _first = occupy(first).await;
    let text = post_work(second).await;
    assert!(text.starts_with("http/1.1 503"), "got: {text}");
}

/// Leave a `/work` handler running with its client gone.
async fn abandon(addr: SocketAddr) {
    drop(occupy(addr).await);
    sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn shutdown_waits_for_a_handler_whose_client_left() {
    let count = Count::default();
    let app = Churust::server().routing(|r| count.route(r)).build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(app.start_on(listener, async move {
        let _ = stopped.await;
    }));
    abandon(addr).await;
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    assert_eq!(count.finished.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_does_not_wait_past_its_timeout() {
    // The only test here that reaches the warning, so no other thread can
    // register its callsite without this subscriber.
    let spans = Spans::default();
    let running = spans.running.clone();
    let _guard = tracing::subscriber::set_default(spans);
    let app = Churust::server()
        .shutdown_timeout_ms(200)
        .routing(|r| {
            r.post("/work", |_c: Call| async {
                sleep(Duration::from_secs(60)).await;
                "never"
            });
        })
        .build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(app.start_on(listener, async move {
        let _ = stopped.await;
    }));
    abandon(addr).await;
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("shutdown hung")
        .unwrap()
        .unwrap();
    assert_eq!(*running.lock().unwrap(), Some(1), "not in the warning");
}

/// A shard's runtime dies with its thread, taking any handler still on it.
#[tokio::test]
async fn a_sharded_shutdown_waits_for_an_abandoned_handler() {
    let count = Count::default();
    let app = Churust::server().routing(|r| count.route(r)).build();
    // `serve_sharded` takes an address, not a listener.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = std::thread::spawn(move || {
        churust_core::engine::serve_sharded(app, vec![addr], 2, async move {
            let _ = stopped.await;
        })
    });
    while TcpStream::connect(addr).await.is_err() {
        assert!(!server.is_finished(), "the server did not start");
        sleep(Duration::from_millis(25)).await;
    }
    abandon(addr).await;
    stop.send(()).unwrap();
    server.join().unwrap().unwrap();
    assert_eq!(count.finished.load(Ordering::SeqCst), 1);
}

/// Start a POST on `client` and queue `length` bytes of body on it.
fn h2_post(
    client: &mut h2::client::SendRequest<bytes::Bytes>,
    addr: SocketAddr,
    path: &str,
    length: usize,
) -> (h2::client::ResponseFuture, h2::SendStream<bytes::Bytes>) {
    let request = http::Request::post(format!("http://{addr}{path}"))
        .body(())
        .unwrap();
    let (response, mut stream) = client.send_request(request, false).unwrap();
    stream.send_data(vec![0u8; length].into(), true).unwrap();
    (response, stream)
}

#[tokio::test]
async fn an_abandoned_http2_upload_releases_the_connection_window() {
    let late = Arc::new(Mutex::new(Vec::new()));
    let reads = late.clone();
    let addr = serve(500, move |r| {
        r.post("/hold", move |mut c: Call| {
            let reads = reads.clone();
            async move {
                sleep(Duration::from_secs(2)).await;
                let got = c.try_receive_bytes().await;
                reads
                    .lock()
                    .unwrap()
                    .push(got.map(|b| b.len()).map_err(|e| e.status().as_u16()));
                "held"
            }
        });
        r.post("/sink", |mut c: Call| async move {
            c.try_receive_bytes().await.map(|b| b.len().to_string())
        });
    })
    .await;
    let mut client = h2_client(addr).await;
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(h2_post(&mut client, addr, "/hold", 400_000));
    }
    let mut streams = Vec::new();
    for (response, stream) in held {
        assert_eq!(response.await.unwrap().status(), 408);
        streams.push(stream);
    }
    let (response, _stream) = h2_post(&mut client, addr, "/sink", 500_000);
    let response = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .expect("the abandoned uploads still hold the window");
    assert_eq!(response.unwrap().status(), 200);
    // The abandoned handlers find a failed body, never a clean end.
    sleep(Duration::from_secs(2)).await;
    assert_eq!(*late.lock().unwrap(), [Err(408); 3]);
}

#[tokio::test]
async fn a_408_releases_the_http1_connection_slot() {
    let builder = Churust::server().request_timeout_ms(200).max_connections(1);
    let addr = start(builder, |r| {
        r.post("/slow", |c: Call| async move {
            sleep(WORK * 8).await;
            drop(c);
            "late"
        });
        r.get("/", |_c: Call| async { "up" });
    })
    .await;
    // The client keeps its side open and never finishes the body.
    let mut stalled = TcpStream::connect(addr).await.unwrap();
    let head = format!("POST /slow HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 10\r\n\r\nabc");
    stalled.write_all(head.as_bytes()).await.unwrap();
    sleep(WORK).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let text = read_all(stream).await;
    assert!(text.starts_with("HTTP/1.1 200"), "got: {text}");
}
