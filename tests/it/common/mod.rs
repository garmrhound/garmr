//! Helpers shared by the integration tests.

pub mod coverage;
pub mod gate;
pub mod openai;
pub mod relay;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::Router;
use garmr::{
    AppState,
    budget::BudgetGate,
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, UpstreamConfig},
    control::{ControlCache, ControlSnapshot, KeyRecord},
    identity::{Identity, hash_key},
    provider::Upstream,
    record::{UsageRecord, UsageSink},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// A gateway key that the test config accepts.
pub const ALICE_KEY: &str = "sk-garmr-test-alice";
/// The operator's Anthropic key; only the upstream may ever see it.
pub const REAL_ANTHROPIC_KEY: &str = "sk-ant-real-operator-key";

/// Builds the gateway against `base_url` (usually a wiremock server).
/// `upstream_extra` is appended to the `[upstream]` table, e.g. timeouts.
pub fn gateway(base_url: &str, upstream_extra: &str) -> Router {
    build_app(state(base_url, upstream_extra))
}

/// Like [`gateway`], but usage reports go to the returned recording sink.
pub fn gateway_with_sink(base_url: &str, upstream_extra: &str) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let app = build_app(state(base_url, upstream_extra).with_usage_sink(sink.clone()));
    (app, sink)
}

/// Like [`gateway_with_sink`], with `timeout` as the upstream's connect
/// and read timeouts: below the config's whole seconds, so a test of them
/// needn't wait seconds.
pub fn gateway_with_timeouts(base_url: &str, timeout: Duration) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let state = state_tuned(base_url, "", gate::allow_all(), |upstream| {
        upstream.connect_timeout = timeout;
        upstream.read_timeout = timeout;
    });
    (build_app(state.with_usage_sink(sink.clone())), sink)
}

/// Like [`gateway_with_gate`], counting into `metrics` as `main` does.
pub fn gateway_with_metrics(
    base_url: &str,
    budget: Arc<dyn BudgetGate>,
    metrics: Arc<garmr::metrics::Metrics>,
) -> Router {
    let catalog = garmr::pricing::Catalog::built_in().expect("catalog");
    let sink = Arc::new(garmr::record::outbox::Outbox::gateway(
        Some(Arc::new(garmr::metrics::MetricsSink::new(
            Arc::clone(&metrics),
            Arc::new(garmr::metrics::ModelLabels::from_catalog(&catalog)),
        ))),
        Arc::new(garmr::record::outbox::Forward(Arc::new(
            RecordingSink::default(),
        ))),
    ));
    build_app(
        state_with(base_url, "", budget)
            .with_usage_sink(sink)
            .with_metrics(metrics),
    )
}

/// Like [`gateway_with_sink`], with `deadline` as the whole-body deadline
/// (`server.body_deadline_ms`), so a test of it needn't wait a minute.
pub fn gateway_with_body_deadline(
    base_url: &str,
    deadline: Duration,
) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let app = build_app(
        state(base_url, "")
            .with_usage_sink(sink.clone())
            .with_body_deadline(deadline),
    );
    (app, sink)
}

/// Like [`gateway_with_sink`], with `budget` deciding admission.
pub fn gateway_with_gate(
    base_url: &str,
    budget: Arc<dyn BudgetGate>,
) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let app = build_app(state_with(base_url, "", budget).with_usage_sink(sink.clone()));
    (app, sink)
}

/// The state [`gateway_with_gate`] builds, for tests that set more on it.
pub fn state_with_gate(base_url: &str, budget: Arc<dyn BudgetGate>) -> AppState {
    state_with(base_url, "", budget)
}

fn state(base_url: &str, upstream_extra: &str) -> AppState {
    state_with(base_url, upstream_extra, gate::allow_all())
}

fn state_with(base_url: &str, upstream_extra: &str, budget: Arc<dyn BudgetGate>) -> AppState {
    state_tuned(base_url, upstream_extra, budget, |_| {})
}

/// As [`state_with`], with `tune` changing the parsed `[upstream]` first.
fn state_tuned(
    base_url: &str,
    upstream_extra: &str,
    budget: Arc<dyn BudgetGate>,
    tune: impl FnOnce(&mut UpstreamConfig),
) -> AppState {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[upstream]
base_url = "{base_url}"
{upstream_extra}
"#
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("test config is valid");

    let mut upstream = config.upstream.expect("test config has [upstream]");
    tune(&mut upstream);
    let keys = Arc::new(alice_store());
    let upstream = Upstream::new(&upstream).expect("upstream builds");
    AppState::new(keys, upstream, budget).expect("state builds")
}

/// Alice's laptop key in Payments at Acme, with fixed ids.
pub fn alice() -> Identity {
    Identity {
        key_id: uuid::Uuid::from_u128(0xa1),
        key_label: "laptop".to_string(),
        membership_id: uuid::Uuid::from_u128(0xa2),
        org_id: uuid::Uuid::from_u128(0xa3),
        org: "acme".to_string(),
        team_id: uuid::Uuid::from_u128(0xa4),
        team: "payments".to_string(),
        developer_id: uuid::Uuid::from_u128(0xa5),
        developer: "alice".to_string(),
    }
}

/// A key store that knows only [`ALICE_KEY`].
pub fn alice_store() -> ControlCache {
    ControlCache::new(ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key(ALICE_KEY),
        identity: Arc::new(alice()),
        expires_at: None,
    }]))
}

/// Keeps every usage report so tests can inspect them.
#[derive(Default)]
pub struct RecordingSink {
    reports: Mutex<Vec<UsageRecord>>,
}

impl RecordingSink {
    pub fn reports(&self) -> Vec<UsageRecord> {
        self.reports.lock().unwrap().clone()
    }
}

impl UsageSink for RecordingSink {
    fn record(&self, report: UsageRecord) {
        self.reports.lock().unwrap().push(report);
    }
}

/// One step of a [`scripted_upstream`] response body.
pub enum Step {
    Send(String),
    Pause(Duration),
    /// Keep the connection open and send nothing more.
    Hang,
}

/// A fake Anthropic that answers one request with a 200 whose body follows
/// `steps`, so tests control exactly when bytes arrive. wiremock cannot.
pub async fn scripted_upstream(content_type: &'static str, steps: Vec<Step>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        let head =
            format!("HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n");
        socket.write_all(head.as_bytes()).await.unwrap();
        for step in steps {
            match step {
                Step::Send(bytes) => {
                    if socket.write_all(bytes.as_bytes()).await.is_err() {
                        return; // the gateway hung up
                    }
                }
                Step::Pause(duration) => tokio::time::sleep(duration).await,
                Step::Hang => std::future::pending::<()>().await,
            }
        }
    });
    format!("http://{addr}")
}

/// A fake Anthropic that reads one request and then never answers.
/// The returned receiver fires once the request has fully arrived.
pub async fn silent_upstream() -> (String, tokio::sync::oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (arrived, arrived_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        let _ = arrived.send(());
        std::future::pending::<()>().await;
    });
    (format!("http://{addr}"), arrived_rx)
}

/// A fake Anthropic that reads one request, then closes the connection
/// without answering: the request was delivered, the response never came.
pub async fn closing_upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        drop(socket);
    });
    format!("http://{addr}")
}

/// An upstream address nothing listens on, for as long as it is held.
///
/// The port is bound (without `SO_REUSEADDR`) but never listened on, so a
/// connection to it is refused, and no other test's server can be given
/// the port while this value lives. Binding a listener and dropping it
/// instead frees the port, which a parallel test's server can take: the
/// "unreachable" upstream then answers (#71's review, LOW 4).
pub struct RefusingUpstream {
    _socket: tokio::net::TcpSocket,
    url: String,
}

impl RefusingUpstream {
    pub fn bind() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        Self {
            _socket: socket,
            url,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

/// Reads one HTTP/1.1 request (headers plus `content-length` body).
async fn read_request(socket: &mut TcpStream) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap();
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
            let body_len: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |value| value.trim().parse().unwrap());
            if buffer.len() >= end + 4 + body_len {
                return;
            }
        }
        if read == 0 {
            return;
        }
    }
}

#[cfg(test)]
mod refusing_upstream_tests {
    use super::RefusingUpstream;

    #[tokio::test]
    async fn a_refusing_upstream_refuses_connections_and_keeps_its_port() {
        // Arrange
        let refusing = RefusingUpstream::bind();
        let addr = refusing.url().trim_start_matches("http://").to_owned();

        // Act
        let connect = tokio::net::TcpStream::connect(&addr).await;
        let rebind = std::net::TcpListener::bind(&addr);

        // Assert
        assert_eq!(
            connect.unwrap_err().kind(),
            std::io::ErrorKind::ConnectionRefused
        );
        assert!(rebind.is_err(), "no other server can take the port");
    }
}
