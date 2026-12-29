#![cfg(feature = "tls")]
//! `rustls` is reachable through the facade, at the version the server uses.

use churust::prelude::*;
use churust::rustls;

#[test]
fn a_config_built_with_the_re_exported_rustls_is_accepted() {
    let _set: fn(std::sync::Arc<rustls::ServerConfig>) -> churust::AppBuilder =
        |config| Churust::server().tls_config(config);
}
