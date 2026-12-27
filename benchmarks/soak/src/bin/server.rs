//! The server under soak: a small route, an echo, a slow handler, a streaming
//! upload and a WebSocket echo.

use churust::prelude::*;
use churust::ws::{Message, WebSocketUpgrade};
use churust::MultipartStream;
use std::time::Duration;

#[churust::main]
async fn main() -> std::io::Result<()> {
    Churust::server()
        .host("127.0.0.1")
        .port(8090)
        .routing(|r| {
            r.get("/", |_call: Call| async { "ok" });
            r.post("/echo", |body: String| async move { body });
            r.get("/slow", |_call: Call| async {
                churust::tokio::time::sleep(Duration::from_millis(200)).await;
                "slow"
            });
            r.post("/upload", |mut form: MultipartStream| async move {
                let mut total = 0;
                while let Some(mut field) = form.next_field().await? {
                    while let Some(chunk) = field.chunk().await? {
                        total += chunk.len();
                    }
                }
                Ok::<_, Error>(total.to_string())
            });
            r.get("/ws", |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(message)) = socket.recv().await {
                        if matches!(message, Message::Close) || socket.send(message).await.is_err()
                        {
                            break;
                        }
                    }
                })
            });
        })
        .start()
        .await
}
