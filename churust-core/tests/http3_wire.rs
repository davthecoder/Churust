//! HTTP/3 seen from the wire: what a client is told about its requests, and what
//! one that does not behave can cost.

#![cfg(feature = "http3")]

#[path = "support/raw_h3.rs"]
mod raw_h3;

use churust_core::{App, Call, Churust};
use raw_h3::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

fn slow_app(gate: &Arc<Semaphore>, builder: churust_core::AppBuilder) -> App {
    let gate = gate.clone();
    builder
        .routing(move |r| {
            r.get("/", |_c: Call| async { "hi" });
            r.get("/slow", move |_c: Call| {
                let gate = gate.clone();
                async move {
                    let _open = gate.acquire().await.unwrap();
                    "done"
                }
            });
        })
        .build()
}

async fn pause() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

async fn next_goaway(client: &mut Client) -> u64 {
    tokio::time::timeout(Duration::from_secs(5), client.goaway.recv())
        .await
        .expect("a GOAWAY")
        .expect("the control stream")
}

/// RFC 9114 §5.2: a client may retry anything at or above the GOAWAY id.
#[tokio::test]
async fn shutdown_goaway_is_above_every_request_being_served() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(0));
    let server = start(slow_app(&gate, Churust::server()), quic_config(&pki));
    let mut client = connect(server.addr, &pki, 100).await;
    let first = get(&client, "/slow").await; // stream 0
    let second = get(&client, "/slow").await; // stream 4
    let (_half, unfinished) = open(&client, &[0x01]).await; // stream 8
    pause().await;
    server.stop.send(()).unwrap();

    let goaway = next_goaway(&mut client).await;
    assert!(goaway >= 8, "GOAWAY {goaway} disowns a running request");
    // Never dispatched, so it must be safe to retry.
    assert!(goaway <= 8 || outcome(unfinished).await == Outcome::Reset(REJECTED));

    // Sent after the GOAWAY, at or above its id: never dispatched.
    let late = get(&client, "/").await;
    assert_eq!(outcome(late).await, Outcome::Reset(REJECTED));

    gate.add_permits(2);
    for recv in [first, second] {
        let got = outcome(recv).await;
        assert!(is_ok(&got, "done"), "{got:?}");
    }
    server.done.await.unwrap();
}

#[tokio::test]
async fn shutdown_goaway_with_nothing_served_is_zero_and_nothing_is_dispatched() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let server = start(slow_app(&gate, Churust::server()), quic_config(&pki));
    let mut client = connect(server.addr, &pki, 100).await;
    pause().await;
    server.stop.send(()).unwrap();
    assert_eq!(next_goaway(&mut client).await, 0);
}

#[tokio::test]
async fn idle_close_goaway_covers_what_was_served_and_rejects_the_rest() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let app = slow_app(&gate, Churust::server().keep_alive_ms(1000));
    let server = start(app, quic_config(&pki));
    let mut client = connect(server.addr, &pki, 100).await;
    let served = outcome(get(&client, "/").await).await;
    assert!(is_ok(&served, "hi"), "{served:?}");
    let (_half, unfinished) = open(&client, &[0x01]).await;

    assert!(next_goaway(&mut client).await >= 4);
    assert_eq!(outcome(unfinished).await, Outcome::Reset(REJECTED));
}

/// h3 answers a client's GOAWAY with one of its own.
#[tokio::test]
async fn answering_a_client_goaway_does_not_disown_what_was_served() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let server = start(slow_app(&gate, Churust::server()), quic_config(&pki));
    let mut client = connect(server.addr, &pki, 100).await;
    let served = outcome(get(&client, "/").await).await;
    assert!(is_ok(&served, "hi"), "{served:?}");
    client.control.write_all(&[0x07, 0x01, 0x00]).await.unwrap();
    assert!(next_goaway(&mut client).await >= 4);
}

#[tokio::test]
async fn a_request_still_queued_at_shutdown_is_rejected() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(0));
    let builder = Churust::server()
        .h2_max_concurrent_streams(1)
        .request_timeout_ms(1000);
    let server = start(slow_app(&gate, builder), quic_config(&pki));
    let client = connect(server.addr, &pki, 100).await;
    // Answered `408`, while its handler keeps the connection's only place.
    outcome(get(&client, "/slow").await).await;
    let queued = get(&client, "/").await;
    pause().await;
    server.stop.send(()).unwrap();
    assert_eq!(outcome(queued).await, Outcome::Reset(REJECTED));
    gate.add_permits(1);
    server.done.await.unwrap();
}

#[tokio::test]
async fn headers_that_never_finish_are_rejected() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let app = slow_app(&gate, Churust::server().header_read_timeout_ms(300));
    let server = start(app, quic_config(&pki));
    let client = connect(server.addr, &pki, 100).await;
    let (_half, unfinished) = open(&client, &[0x01]).await;
    assert_eq!(outcome(unfinished).await, Outcome::Reset(REJECTED));
}

/// The declared length alone is enough to refuse: nothing is buffered first.
#[tokio::test]
async fn a_header_block_far_over_the_limit_is_refused_from_its_length() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let server = start(slow_app(&gate, Churust::server()), quic_config(&pki));
    let client = connect(server.addr, &pki, 100).await;
    let mut huge = vec![0x01];
    varint((1 << 20) - 1, &mut huge);
    let (_send, recv) = open(&client, &huge).await;
    let got = tokio::time::timeout(Duration::from_secs(3), outcome(recv)).await;
    assert_eq!(got.expect("refused at once"), Outcome::Reset(REJECTED));
}

#[tokio::test]
async fn unread_headers_are_bounded_per_connection() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let app = slow_app(&gate, Churust::server().header_read_timeout_ms(1500));
    let server = start(app, quic_config(&pki));
    let client = connect(server.addr, &pki, 100).await;
    let mut held = Vec::new();
    for _ in 0..32 {
        held.push(open(&client, &[0x01]).await);
    }
    pause().await;
    let began = std::time::Instant::now();
    let got = outcome(get(&client, "/").await).await;
    assert!(is_ok(&got, "hi"), "{got:?}");
    assert!(
        began.elapsed() > Duration::from_millis(700),
        "a 33rd stream was read beside 32 unresolved ones"
    );
}

#[tokio::test]
async fn an_idle_connection_closes_when_the_write_timeout_is_off() {
    let pki = pki();
    let gate = Arc::new(Semaphore::new(1));
    let app = slow_app(
        &gate,
        Churust::server().keep_alive_ms(1000).write_timeout_ms(0),
    );
    let server = start(app, quic_config(&pki));
    // Enough streams for the server's own, none left for the final wait.
    let client = connect(server.addr, &pki, 3).await;
    tokio::time::timeout(Duration::from_secs(8), client.quic.closed())
        .await
        .expect("the connection was held open");
}

type Log = Arc<Mutex<Vec<String>>>;

fn body_app(log: &Log) -> App {
    let log = log.clone();
    Churust::server()
        .routing(move |r| {
            r.post("/pay", move |mut c: Call| {
                let log = log.clone();
                async move {
                    let read = c.try_receive_bytes().await;
                    log.lock().unwrap().push(match read {
                        Ok(body) => format!("paid {}", body.len()),
                        Err(_) => "refused".into(),
                    });
                    "ok"
                }
            });
        })
        .build()
}

/// The `:status 400` a refusal carries.
fn is_bad_request(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Answered(b) if b.windows(2).any(|w| w == [0xff, 0x04]))
}

#[tokio::test]
async fn a_content_length_that_is_not_one_number_is_refused() {
    let pki = pki();
    let log = Log::default();
    let server = start(body_app(&log), quic_config(&pki));
    for lengths in [
        &["5", "100"][..],
        &["abc"],
        &["+5"],
        &[""],
        &["5, 5"],
        &["99999999999999999999"],
    ] {
        let client = connect(server.addr, &pki, 100).await;
        let (mut send, recv) = open(&client, &head(true, "/pay", lengths)).await;
        let _ = send.write_all(&frame(0, b"aaaaa")).await;
        let _ = send.finish();
        let got = outcome(recv).await;
        assert!(is_bad_request(&got), "{lengths:?}: {got:?}");
    }
    assert!(log.lock().unwrap().is_empty(), "{log:?}");

    let client = connect(server.addr, &pki, 100).await;
    let (mut send, recv) = open(&client, &head(true, "/pay", &["5", "5"])).await;
    send.write_all(&frame(0, b"aaaaa")).await.unwrap();
    send.finish().unwrap();
    outcome(recv).await;
    assert_eq!(*log.lock().unwrap(), ["paid 5"]);
}

#[tokio::test]
async fn data_after_trailers_is_refused_not_dropped() {
    let pki = pki();
    let log = Log::default();
    let server = start(body_app(&log), quic_config(&pki));
    let trailers = frame(1, &[0, 0]);
    let mut huge_trailers = vec![0x01];
    varint((1 << 20) - 1, &mut huge_trailers);
    for tail in [
        [trailers.clone(), frame(0, b"evil")].concat(),
        huge_trailers,
    ] {
        let client = connect(server.addr, &pki, 100).await;
        let (mut send, _recv) = open(&client, &head(true, "/pay", &[])).await;
        send.write_all(&frame(0, b"aaaaa")).await.unwrap();
        pause().await;
        send.write_all(&tail).await.unwrap();
        let _ = send.finish();
        pause().await;
        let got: Vec<String> = log.lock().unwrap().drain(..).collect();
        assert_eq!(got, ["refused"]);
    }

    // Trailers on their own are fine.
    let client = connect(server.addr, &pki, 100).await;
    let (mut send, recv) = open(&client, &head(true, "/pay", &[])).await;
    send.write_all(&[frame(0, b"aaaaa"), trailers].concat())
        .await
        .unwrap();
    send.finish().unwrap();
    outcome(recv).await;
    assert_eq!(*log.lock().unwrap(), ["paid 5"]);
}
