//! Helpers shared by the integration tests.
#![allow(dead_code)] // each test binary uses a different subset

use std::sync::Arc;

use axum::Router;
use garmr::{
    AppState, build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config},
    identity::{ConfigKeyStore, hash_key},
    proxy::Upstream,
};

/// A gateway key that the test config accepts.
pub const ALICE_KEY: &str = "sk-garmr-test-alice";
/// The operator's Anthropic key; only the upstream may ever see it.
pub const REAL_ANTHROPIC_KEY: &str = "sk-ant-real-operator-key";

/// Builds the gateway against `base_url` (usually a wiremock server).
/// `upstream_extra` is appended to the `[upstream]` table, e.g. timeouts.
pub fn gateway(base_url: &str, upstream_extra: &str) -> Router {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[upstream]
base_url = "{base_url}"
{upstream_extra}

[[keys]]
id = "alice-laptop"
key_sha256 = "{hash}"
developer = "alice"
team = "payments"
org = "acme"
"#,
        hash = hex::encode(hash_key(ALICE_KEY)),
    );
    let config = Config::parse(&source, |name| {
        (name == ANTHROPIC_API_KEY_ENV).then(|| REAL_ANTHROPIC_KEY.to_string())
    })
    .expect("test config is valid");

    let keys = Arc::new(ConfigKeyStore::new(&config.keys));
    let upstream = Arc::new(Upstream::new(&config.upstream).expect("upstream builds"));
    build_app(AppState::new(keys, upstream))
}
