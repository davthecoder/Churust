//! The `_with_shutdown` entry points leave the process's signals alone.

#![cfg(all(feature = "http3", unix))]

#[path = "support/raw_h3.rs"]
mod raw_h3;

use churust_core::{http3::Http3Server, Churust};
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

const CHILD: &str = "CHURUST_H3_NO_SIGNALS_CHILD";

#[tokio::test]
async fn sigterm_still_kills_after_serving_with_a_shutdown_future() {
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(15), "{status}");
        return;
    }
    let pki = raw_h3::pki();
    let any = || "127.0.0.1:0".parse().unwrap();
    let server = Http3Server::bind(any(), raw_h3::quic_config(&pki)).unwrap();
    let app = Churust::server().port(0).build();
    server.serve_with_shutdown(app.clone(), async {}).await;
    app.start_with_http3_config_and_shutdown(any(), raw_h3::quic_config(&pki), async {})
        .await
        .unwrap();
    Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
}
