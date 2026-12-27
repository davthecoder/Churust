//! Mixed load until killed: HTTP/1 keep-alive, HTTP/2, uploads, cancelled
//! requests and WebSockets. Once a second writes the `ok` and `failed` counts of
//! each kind, one CSV line under a header, to the file named by the first
//! argument.

use futures_util::{SinkExt, StreamExt};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

const BASE: &str = "http://127.0.0.1:8090";
const WORKERS: usize = 8;
const UPLOAD: usize = 512 * 1024;

/// The requests of one kind of load that worked and that did not.
struct Counter {
    ok: AtomicU64,
    failed: AtomicU64,
}

const KINDS: [&str; 6] = [
    "get_h1",
    "get_h2",
    "upload_h1",
    "upload_h2",
    "cancel",
    "websocket",
];
static COUNTS: [Counter; 6] = [const {
    Counter {
        ok: AtomicU64::new(0),
        failed: AtomicU64::new(0),
    }
}; 6];

type Outcome = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Run `step` for ever, counting how each one ends.
fn repeat<F, Fut>(kind: &'static str, step: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = Outcome> + Send + 'static,
{
    let at = KINDS.iter().position(|k| *k == kind).expect("a known kind");
    tokio::spawn(async move {
        loop {
            let pause = match step().await {
                Ok(()) => {
                    COUNTS[at].ok.fetch_add(1, Ordering::Relaxed);
                    5
                }
                Err(error) => {
                    COUNTS[at].failed.fetch_add(1, Ordering::Relaxed);
                    eprintln!("{kind}: {error}");
                    500
                }
            };
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
    });
}

async fn get(client: reqwest::Client) -> Outcome {
    let res = client
        .get(format!("{BASE}/"))
        .send()
        .await?
        .error_for_status()?;
    res.bytes().await?;
    Ok(())
}

async fn upload(client: reqwest::Client) -> Outcome {
    let mut body = b"--X\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\n".to_vec();
    body.resize(body.len() + UPLOAD, b'x');
    body.extend_from_slice(b"\r\n--X--\r\n");
    let res = client
        .post(format!("{BASE}/upload"))
        .header("content-type", "multipart/form-data; boundary=X")
        .body(body)
        .send()
        .await?
        .error_for_status()?;
    let seen = res.text().await?;
    if seen != UPLOAD.to_string() {
        return Err(format!("upload counted {seen}").into());
    }
    Ok(())
}

/// Give up on a slow request part-way: a closed connection over HTTP/1, a reset
/// stream over HTTP/2.
async fn cancel(client: reqwest::Client) -> Outcome {
    let request = client.get(format!("{BASE}/slow")).send();
    match tokio::time::timeout(Duration::from_millis(20), request).await {
        Err(_) => Ok(()),
        Ok(res) => res?.error_for_status().map(drop).map_err(Into::into),
    }
}

async fn websocket() -> Outcome {
    let (mut socket, _) = tokio_tungstenite::connect_async("ws://127.0.0.1:8090/ws").await?;
    for _ in 0..100 {
        socket.send(Message::text("ping")).await?;
        let echo = socket.next().await.ok_or("socket ended")??;
        if echo.to_text()? != "ping" {
            return Err("wrong echo".into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    socket.close(None).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Outcome {
    let stats = std::env::args().nth(1).ok_or("usage: load STATS_FILE")?;
    let timeout = Duration::from_secs(10);
    let http1 = reqwest::Client::builder()
        .timeout(timeout)
        .http1_only()
        .build()?;
    let http2 = reqwest::Client::builder()
        .timeout(timeout)
        .http2_prior_knowledge()
        .build()?;

    for _ in 0..WORKERS {
        for (kind, client) in [("get_h1", &http1), ("get_h2", &http2)] {
            let c = client.clone();
            repeat(kind, move || get(c.clone()));
        }
        repeat("websocket", websocket);
    }
    for (kind, client) in [("upload_h1", &http1), ("upload_h2", &http2)] {
        for _ in 0..2 {
            let c = client.clone();
            repeat(kind, move || upload(c.clone()));
            let c = client.clone();
            repeat("cancel", move || cancel(c.clone()));
        }
    }

    let header: Vec<String> = KINDS
        .iter()
        .map(|kind| format!("{kind}_ok,{kind}_failed"))
        .collect();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let counts: Vec<String> = COUNTS
            .iter()
            .map(|c| {
                format!(
                    "{},{}",
                    c.ok.load(Ordering::Relaxed),
                    c.failed.load(Ordering::Relaxed)
                )
            })
            .collect();
        // Renamed into place so the sampler never reads half a file.
        let next = format!("{stats}.next");
        std::fs::write(
            &next,
            format!("{}\n{}\n", header.join(","), counts.join(",")),
        )?;
        std::fs::rename(&next, &stats)?;
    }
}
