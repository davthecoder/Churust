//! A `CHURUST_*` value that cannot be read must stop the boot, as the same
//! mistake in `churust.toml` does.

use churust_core::Config;

fn apply(key: &str, value: &str) -> Config {
    let mut config = Config::default();
    config.apply_env(|k| (k == key).then(|| value.to_string()));
    config
}

#[test]
#[should_panic(expected = "CHURUST_SERVER_PORT")]
fn a_mistyped_number_is_refused() {
    apply("CHURUST_SERVER_PORT", "808O");
}

#[test]
#[should_panic(expected = "CHURUST_SERVER_PATH_POLICY")]
fn a_mistyped_policy_is_refused() {
    apply("CHURUST_SERVER_PATH_POLICY", "strcit");
}

#[test]
fn an_empty_value_means_unset() {
    let config = apply("CHURUST_SERVER_PORT", "");
    assert_eq!(config.server.port, Config::default().server.port);
}

#[test]
fn an_empty_host_means_unset() {
    let config = apply("CHURUST_SERVER_HOST", "");
    assert_eq!(config.server.host, Config::default().server.host);
}
