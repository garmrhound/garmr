//! Scripted HTTP upstream for Milestone 17 MCP gateway acceptance tests.
//!
//! Binds a real loopback HTTP listener (`127.0.0.1:0`), replays one or more
//! recorded [`RecordedExchange`] responses (both JSON and raw SSE string
//! bodies), and records every HTTP request it receives so tests can assert
//! exact forwarding counts, headers, paths, queries, and bodies.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderName, HeaderValue, StatusCode},
    response::Response,
};
use serde_json::Value;
use tokio::{net::TcpListener, task::JoinHandle};

use super::fixtures::{RecordedExchange, RecordedResponse};

/// Hop-by-hop and framing headers that hyper computes for the replayed body.
const SKIPPED_RESPONSE_HEADERS: &[&str] = &["content-length", "transfer-encoding", "connection"];

/// One HTTP request captured by [`ScriptedUpstream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceivedRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Vec<u8>,
}

impl ReceivedRequest {
    /// Looks up a captured request header case-insensitively.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers.get(&lower).map(String::as_str)
    }
}

#[derive(Clone)]
struct UpstreamState {
    responses: Arc<Mutex<VecDeque<RecordedResponse>>>,
    received: Arc<Mutex<Vec<ReceivedRequest>>>,
}

/// Loopback HTTP server that replays recorded MCP exchanges and captures every
/// incoming request.
pub(crate) struct ScriptedUpstream {
    url: String,
    received: Arc<Mutex<Vec<ReceivedRequest>>>,
    task: JoinHandle<()>,
}

impl ScriptedUpstream {
    /// Starts a scripted upstream that replays a single recorded exchange.
    pub(crate) async fn single(exchange: RecordedExchange) -> Self {
        Self::sequence([exchange]).await
    }

    /// Starts a scripted upstream that replays recorded exchanges in order.
    pub(crate) async fn sequence(exchanges: impl IntoIterator<Item = RecordedExchange>) -> Self {
        let responses: VecDeque<RecordedResponse> =
            exchanges.into_iter().map(|e| e.response).collect();
        let received = Arc::new(Mutex::new(Vec::new()));
        let state = UpstreamState {
            responses: Arc::new(Mutex::new(responses)),
            received: Arc::clone(&received),
        };

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind scripted MCP upstream listener");
        let addr = listener
            .local_addr()
            .expect("read scripted MCP upstream address");

        let app = Router::new().fallback(handle_request).with_state(state);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            url: format!("http://{addr}"),
            received,
            task,
        }
    }

    /// Base URL (`http://127.0.0.1:<port>`) of this scripted upstream.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// Snapshot of every HTTP request received so far, in arrival order.
    pub(crate) fn received(&self) -> Vec<ReceivedRequest> {
        self.received
            .lock()
            .expect("lock received requests")
            .clone()
    }

    /// Number of HTTP requests received so far.
    pub(crate) fn received_count(&self) -> usize {
        self.received.lock().expect("lock received requests").len()
    }
}

impl Drop for ScriptedUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_request(State(state): State<UpstreamState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let method = parts.method.to_string();
    let path = parts.uri.path().to_owned();
    let query = parts.uri.query().map(str::to_owned);

    let mut headers = BTreeMap::new();
    for (name, value) in &parts.headers {
        let key = name.as_str().to_ascii_lowercase();
        let val = String::from_utf8_lossy(value.as_bytes()).into_owned();
        headers.insert(key, val);
    }

    let body_bytes = to_bytes(body, usize::MAX)
        .await
        .expect("read scripted upstream request body")
        .to_vec();

    state
        .received
        .lock()
        .expect("lock received requests")
        .push(ReceivedRequest {
            method,
            path,
            query,
            headers,
            body: body_bytes,
        });

    let next = state
        .responses
        .lock()
        .expect("lock scripted responses")
        .pop_front();

    let Some(recorded) = next else {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("scripted MCP upstream exhausted"))
            .expect("build exhausted response");
    };

    build_recorded_response(recorded)
}

fn build_recorded_response(recorded: RecordedResponse) -> Response {
    let status = StatusCode::from_u16(recorded.status).expect("valid recorded HTTP status");
    let mut builder = Response::builder().status(status);

    for (name, value) in &recorded.headers {
        let lower = name.to_ascii_lowercase();
        if SKIPPED_RESPONSE_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        let header_name = HeaderName::from_bytes(lower.as_bytes()).expect("valid header name");
        let header_value = HeaderValue::from_str(value).expect("valid header value");
        builder = builder.header(header_name, header_value);
    }

    let body_bytes = match recorded.body {
        Value::String(raw) => raw.into_bytes(),
        json => serde_json::to_vec(&json).expect("serialise recorded JSON response body"),
    };

    builder
        .body(Body::from(body_bytes))
        .expect("build scripted response")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::ScriptedUpstream;
    use crate::mcp::fixtures::{
        PROTOCOL_VERSION, RecordedExchange, RecordedRequest, RecordedResponse,
    };

    fn sample_exchange(response: RecordedResponse) -> RecordedExchange {
        let mut req_headers = BTreeMap::new();
        req_headers.insert("content-type".to_owned(), "application/json".to_owned());
        req_headers.insert(
            "mcp-protocol-version".to_owned(),
            PROTOCOL_VERSION.to_owned(),
        );
        req_headers.insert("mcp-method".to_owned(), "tools/call".to_owned());
        req_headers.insert("mcp-name".to_owned(), "web".to_owned());

        RecordedExchange {
            sdk: "@modelcontextprotocol/server".to_owned(),
            sdk_version: "2.5.0".to_owned(),
            revision: PROTOCOL_VERSION.to_owned(),
            recorded_at: "2026-12-13T00:00:00Z".to_owned(),
            recorder: "scripts/mcp/record-fixtures.sh".to_owned(),
            server: "search".to_owned(),
            description: "Self-test exchange for ScriptedUpstream".to_owned(),
            scrubbed: Vec::new(),
            request: RecordedRequest {
                method: "POST".to_owned(),
                path: "/mcp".to_owned(),
                headers: req_headers,
                body: json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": "web", "arguments": { "q": "rust" } }
                }),
            },
            response,
        }
    }

    #[tokio::test]
    async fn replays_json_fixture_and_records_exact_request() {
        // Arrange
        let mut resp_headers = BTreeMap::new();
        resp_headers.insert("content-type".to_owned(), "application/json".to_owned());
        resp_headers.insert("x-mcp-upstream".to_owned(), "search-v1".to_owned());
        let expected_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "resultType": "complete", "isError": false, "content": [] }
        });
        let exchange = sample_exchange(RecordedResponse {
            status: 200,
            headers: resp_headers,
            body: expected_body.clone(),
        });
        let req_headers = exchange.request.headers.clone();
        let req_body_bytes = serde_json::to_vec(&exchange.request.body).unwrap();
        let req_path = exchange.request.path.clone();

        let upstream = ScriptedUpstream::single(exchange).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Act
        let mut builder = client.post(format!("{}{}?trace=1", upstream.url(), req_path));
        for (k, v) in &req_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        let response = builder.body(req_body_bytes.clone()).send().await.unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let upstream_header = response
            .headers()
            .get("x-mcp-upstream")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body: Value = response.json().await.unwrap();

        // Assert
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("application/json"));
        assert_eq!(upstream_header.as_deref(), Some("search-v1"));
        assert_eq!(body, expected_body);

        assert_eq!(upstream.received_count(), 1);
        let recorded = upstream.received();
        let captured = &recorded[0];
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/mcp");
        assert_eq!(captured.query.as_deref(), Some("trace=1"));
        assert_eq!(
            captured.header("mcp-protocol-version"),
            Some(PROTOCOL_VERSION)
        );
        assert_eq!(captured.header("mcp-method"), Some("tools/call"));
        assert_eq!(captured.header("mcp-name"), Some("web"));
        assert_eq!(captured.body, req_body_bytes);
    }

    #[tokio::test]
    async fn replays_raw_sse_string_body_verbatim() {
        // Arrange
        let sse_payload = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"resultType\":\"complete\",\"isError\":false}}\n\n",
        );
        let mut resp_headers = BTreeMap::new();
        resp_headers.insert("content-type".to_owned(), "text/event-stream".to_owned());
        let exchange = sample_exchange(RecordedResponse {
            status: 200,
            headers: resp_headers,
            body: Value::String(sse_payload.to_owned()),
        });
        let upstream = ScriptedUpstream::single(exchange).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Act
        let response = client
            .post(format!("{}/mcp", upstream.url()))
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call"}"#)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let text = response.text().await.unwrap();

        // Assert
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("text/event-stream"));
        assert_eq!(text, sse_payload);
        assert_eq!(upstream.received_count(), 1);
    }

    #[tokio::test]
    async fn records_zero_requests_when_nothing_is_sent() {
        // Arrange
        let mut resp_headers = BTreeMap::new();
        resp_headers.insert("content-type".to_owned(), "application/json".to_owned());
        let exchange = sample_exchange(RecordedResponse {
            status: 200,
            headers: resp_headers,
            body: json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
        });
        let upstream = ScriptedUpstream::single(exchange).await;

        // Act: send nothing to the upstream.

        // Assert
        assert_eq!(upstream.received_count(), 0);
        assert!(upstream.received().is_empty());
    }
}
