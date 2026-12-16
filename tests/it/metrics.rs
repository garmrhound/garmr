//! The metrics listener: a Prometheus scrape of memory only, on its own
//! port, with an optional bearer token.

use crate::common;

use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use common::{ALICE_KEY, gate::allow_all, gateway_with_metrics};
use garmr::{
    config::Secret,
    control::{ControlCache, ControlSnapshot},
    metrics::{CONTENT_TYPE, Metrics},
    metrics_api::{MetricsState, build_metrics_app},
    store::Outage,
    store_mode::StoreMode,
};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const TOKEN: &str = "metrics-token-0123456789abcdef-0123456789";

fn app(metrics: Arc<Metrics>, outage: Option<Arc<Outage>>, token: Option<&str>) -> Router {
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    let token = token.map(Secret::new);
    build_metrics_app(MetricsState::new(metrics, outage, cache, token.as_ref()))
}

fn get(path: &str, bearer: Option<&str>) -> Request<Body> {
    let builder = Request::get(path);
    let builder = match bearer {
        Some(token) => builder.header(header::AUTHORIZATION, format!("Bearer {token}")),
        None => builder,
    };
    builder.body(Body::empty()).unwrap()
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, Option<String>, String) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        content_type,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn a_scrape_is_prometheus_text_with_the_live_gauges() {
    // Arrange
    let outage = Arc::new(Outage::new(64));

    // Act
    let (status, content_type, text) = send(
        app(Arc::new(Metrics::new(false)), Some(outage), None),
        get("/metrics", None),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some(CONTENT_TYPE));
    assert!(text.contains("garmr_store_health 0\n"), "{text}");
    assert!(
        text.contains("garmr_outage_buffer_capacity_slots 64\n"),
        "{text}"
    );
    assert!(
        text.contains("# TYPE garmr_snapshot_age_seconds gauge\n"),
        "{text}"
    );
    assert!(text.ends_with('\n'));
}

#[tokio::test]
async fn a_scrape_names_the_store_mode() {
    for (mode, line) in [
        (
            StoreMode::Ephemeral,
            "garmr_store_mode{mode=\"ephemeral\"} 1\n",
        ),
        (StoreMode::Durable, "garmr_store_mode{mode=\"durable\"} 1\n"),
    ] {
        // Arrange
        let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
        let state = MetricsState::new(Arc::new(Metrics::new(false)), None, cache, None)
            .with_store_mode(mode);

        // Act
        let (status, _, text) = send(build_metrics_app(state), get("/metrics", None)).await;

        // Assert: one series, the mode in force.
        assert_eq!(status, StatusCode::OK);
        assert!(text.contains(line), "{text}");
        assert_eq!(text.matches("garmr_store_mode{").count(), 1, "{text}");
        assert!(text.contains("# TYPE garmr_store_mode gauge\n"), "{text}");
    }
}

#[tokio::test]
async fn a_scrape_without_a_store_mode_has_no_store_mode_series() {
    // Act
    let (_, _, text) = send(
        app(Arc::new(Metrics::new(false)), None, None),
        get("/metrics", None),
    )
    .await;

    // Assert
    assert!(!text.contains("garmr_store_mode"), "{text}");
}

#[tokio::test]
async fn with_a_token_a_scrape_needs_it() {
    for (case, bearer, expected) in [
        ("no token", None, StatusCode::UNAUTHORIZED),
        (
            "wrong token",
            Some("not-the-metrics-token-0123456789abcdef"),
            StatusCode::UNAUTHORIZED,
        ),
        ("the token", Some(TOKEN), StatusCode::OK),
    ] {
        // Arrange
        let app = app(Arc::new(Metrics::new(false)), None, Some(TOKEN));

        // Act
        let (status, _, body) = send(app, get("/metrics", bearer)).await;

        // Assert
        assert_eq!(status, expected, "{case}");
        assert!(!body.contains(TOKEN), "{case}: the token is never echoed");
    }
}

#[tokio::test]
async fn nothing_else_is_served_on_the_metrics_port() {
    // Act
    let (other, _, _) = send(
        app(Arc::new(Metrics::new(false)), None, None),
        get("/v1/messages", None),
    )
    .await;
    let post = Request::post("/metrics").body(Body::empty()).unwrap();
    let (posted, _, _) = send(app(Arc::new(Metrics::new(false)), None, None), post).await;

    // Assert
    assert_eq!(other, StatusCode::NOT_FOUND);
    assert_eq!(posted, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn a_request_through_the_gateway_shows_in_the_next_scrape() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-sonnet-5-5",
            "usage": {"input_tokens": 3, "output_tokens": 2},
        })))
        .mount(&upstream)
        .await;
    let metrics = Arc::new(Metrics::new(false));
    let gateway = gateway_with_metrics(&upstream.uri(), allow_all(), Arc::clone(&metrics));
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "claude-sonnet-5-5",
                "max_tokens": 100,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string(),
        ))
        .unwrap();

    // Act
    let response = gateway.oneshot(request).await.unwrap();
    response.into_body().collect().await.unwrap();
    let (_, _, text) = send(app(metrics, None, None), get("/metrics", None)).await;

    // Assert
    assert!(
        text.contains("model=\"claude-sonnet-5-5\",provider=\"anthropic\",status=\"200\""),
        "{text}"
    );
    assert!(
        text.contains("garmr_admission_duration_seconds_count 1\n"),
        "{text}"
    );
    assert!(
        text.contains("garmr_request_duration_seconds_count 1\n"),
        "{text}"
    );
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("not poisoned")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

#[tokio::test]
async fn a_refused_scrape_logs_a_throttled_warning_with_peer_and_never_the_token() {
    // Arrange
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(captured.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let router = app(Arc::new(Metrics::new(false)), None, Some(TOKEN));
    let wrong_token = "wrong-secret-metrics-token-9876543210";
    let peer: SocketAddr = "127.0.0.1:43210".parse().unwrap();
    let make_req = |bearer: Option<&str>| {
        let mut req = get("/metrics?secret_query=do-not-log", bearer);
        req.extensions_mut().insert(ConnectInfo(peer));
        req
    };

    // Act: a burst of three refused requests in the same second.
    let (s1, _, _) = send(router.clone(), make_req(None)).await;
    let (s2, _, _) = send(router.clone(), make_req(Some(wrong_token))).await;
    let (s3, _, _) = send(router, make_req(Some(wrong_token))).await;

    // Assert
    assert_eq!(s1, StatusCode::UNAUTHORIZED);
    assert_eq!(s2, StatusCode::UNAUTHORIZED);
    assert_eq!(s3, StatusCode::UNAUTHORIZED);

    let bytes = captured.0.lock().expect("not poisoned").clone();
    let logged = String::from_utf8(bytes).expect("utf-8");
    let lines: Vec<_> = logged.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "burst of three should throttle to one warning: {logged}"
    );
    assert!(logged.contains("WARN"), "{logged}");
    assert!(
        logged.contains("peer=\"127.0.0.1\"") || logged.contains("peer=127.0.0.1"),
        "{logged}"
    );
    assert!(logged.contains("suppressed=0"), "{logged}");
    assert!(!logged.contains(TOKEN), "configured token logged: {logged}");
    assert!(
        !logged.contains(wrong_token),
        "supplied token logged: {logged}"
    );
    assert!(
        !logged.contains("do-not-log"),
        "query string logged: {logged}"
    );
}
