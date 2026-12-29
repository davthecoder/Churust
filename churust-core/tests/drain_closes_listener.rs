//! While graceful shutdown drains, new connections must be refused rather than
//! accepted into the backlog and then reset, and the request in hand must finish.

use churust_core::{engine, App, Call, Churust};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Notify};

/// A server whose `/slow` handler says when it has started, then waits to be
/// released.
struct Slow {
    app: App,
    started: std::sync::Arc<Notify>,
    release: std::sync::Arc<Notify>,
}

fn slow(max_connections: Option<usize>) -> Slow {
    let started = std::sync::Arc::new(Notify::new());
    let release = std::sync::Arc::new(Notify::new());
    let (s, r) = (started.clone(), release.clone());
    let mut builder = Churust::server();
    if let Some(n) = max_connections {
        builder = builder.max_connections(n);
    }
    let app = builder
        .routing(move |routes| {
            routes.get("/slow", move |_c: Call| {
                let (s, r) = (s.clone(), r.clone());
                async move {
                    s.notify_one();
                    r.notified().await;
                    "done"
                }
            });
        })
        .build();
    Slow {
        app,
        started,
        release,
    }
}

fn free_addr() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn connect(addr: SocketAddr) -> TcpStream {
    for _ in 0..200 {
        if let Ok(sock) = TcpStream::connect(addr).await {
            return sock;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nothing came up on {addr}");
}

/// Start a request and wait until its handler is running.
async fn start_request<S: AsyncWrite + Unpin>(sock: &mut S, started: &Notify) {
    sock.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    started.notified().await;
}

async fn finish_request<S: AsyncRead + Unpin>(mut sock: S, release: &Notify) {
    release.notify_one();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), sock.read_to_end(&mut buf))
        .await
        .expect("client read timed out")
        .expect("client read failed");
    let text = String::from_utf8_lossy(&buf);
    assert!(
        text.ends_with("done"),
        "in-flight response was lost: {text}"
    );
}

async fn assert_refused(addr: SocketAddr) {
    tokio::time::sleep(Duration::from_millis(200)).await;
    let kind = TcpStream::connect(addr)
        .await
        .map(|_| ())
        .map_err(|e| e.kind());
    assert_eq!(
        kind,
        Err(ErrorKind::ConnectionRefused),
        "{addr} during drain"
    );
}

#[tokio::test]
async fn serve_on_refuses_new_connections_while_draining() {
    let s = slow(None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(engine::serve_on(s.app, listener, async {
        let _ = rx.await;
    }));

    let mut sock = connect(addr).await;
    start_request(&mut sock, &s.started).await;
    tx.send(()).unwrap();

    assert_refused(addr).await;
    finish_request(sock, &s.release).await;
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn serve_refuses_new_connections_while_draining() {
    let s = slow(None);
    let addr = free_addr();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(engine::serve(s.app, addr, async {
        let _ = rx.await;
    }));

    let mut sock = connect(addr).await;
    start_request(&mut sock, &s.started).await;
    tx.send(()).unwrap();

    assert_refused(addr).await;
    finish_request(sock, &s.release).await;
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn serve_many_refuses_new_connections_on_every_address_while_draining() {
    let s = slow(None);
    let addrs = [free_addr(), free_addr()];
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(engine::serve_many(s.app, addrs.to_vec(), async {
        let _ = rx.await;
    }));

    let mut sock = connect(addrs[0]).await;
    start_request(&mut sock, &s.started).await;
    tx.send(()).unwrap();

    assert_refused(addrs[0]).await;
    assert_refused(addrs[1]).await;
    finish_request(sock, &s.release).await;
    server.await.unwrap().unwrap();
}

/// On Linux the default cap gives each worker its own listener, and a cap of one
/// forces the central acceptor; elsewhere both take the central acceptor.
async fn sharded(max_connections: Option<usize>) {
    let s = slow(max_connections);
    let addr = free_addr();
    let (tx, rx) = oneshot::channel::<()>();
    let app = s.app;
    let server = std::thread::spawn(move || {
        engine::serve_sharded(app, vec![addr], 2, async {
            let _ = rx.await;
        })
    });

    let mut sock = connect(addr).await;
    start_request(&mut sock, &s.started).await;
    tx.send(()).unwrap();

    assert_refused(addr).await;
    finish_request(sock, &s.release).await;
    server.join().unwrap().unwrap();
}

#[tokio::test]
async fn sharded_refuses_new_connections_while_draining() {
    sharded(None).await;
}

#[tokio::test]
async fn sharded_with_a_small_cap_refuses_new_connections_while_draining() {
    sharded(Some(1)).await;
}

#[cfg(unix)]
mod unix {
    use super::*;
    use tokio::net::UnixStream;

    fn socket_path(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("churust-{}-{tag}.s", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    async fn connect(path: &std::path::Path) -> UnixStream {
        for _ in 0..200 {
            if let Ok(sock) = UnixStream::connect(path).await {
                return sock;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("nothing came up on {}", path.display());
    }

    #[tokio::test]
    async fn refuses_new_connections_while_draining_and_spares_a_successor() {
        let path = socket_path("drain");
        let s = slow(None);
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(engine::serve_unix(s.app, path.clone(), async {
            let _ = rx.await;
        }));

        let mut sock = connect(&path).await;
        start_request(&mut sock, &s.started).await;
        tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert!(
            UnixStream::connect(&path).await.is_err(),
            "accepted during drain"
        );
        assert!(!path.exists(), "the draining instance kept its node");

        // A newer instance takes the path over while the old one still drains.
        let (stop, stopped) = oneshot::channel::<()>();
        let successor = tokio::spawn(engine::serve_unix(slow(None).app, path.clone(), async {
            let _ = stopped.await;
        }));
        drop(connect(&path).await);

        finish_request(sock, &s.release).await;
        server.await.unwrap().unwrap();
        assert!(path.exists(), "the old instance unlinked its successor");

        stop.send(()).unwrap();
        successor.await.unwrap().unwrap();
        assert!(!path.exists());
    }
}
