//! Forwards `POST /v1/messages` to the `anthropic` provider with the
//! operator's key.
//!
//! Security rules (from the review of Tasks 3–4; the upstream's own, such as
//! never following redirects, are in [`crate::provider::Upstream`]):
//! - The upstream URL is fixed at startup; nothing from the client changes it.
//! - Only allowlisted request headers go upstream, so the gateway key, cookies
//!   and proxy headers never leave the gateway.
//! - Upstream 401/403 means the *operator's* key is wrong, so clients get 502.
//! - Only allowlisted response headers come back, so operator details (such as
//!   the Anthropic organisation id) stay private.

use std::sync::Arc;

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{State, rejection::BytesRejection},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use time::UtcDateTime;

use crate::{
    AppState,
    budget::{
        AdmitRequest, BudgetGate, BudgetView, RequestFacts,
        headers::{refusal_headers, view_headers},
    },
    error::GatewayError,
    identity::Identity,
    metering::{Meter, MeteredBody},
    metrics::Metrics,
    record::UsageRecorder,
    request_id::RequestId,
};

/// Largest request body accepted. Matches the Messages API limit; images and
/// PDFs make requests far bigger than axum's 2 MB default.
pub const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

const UPSTREAM_REQUEST_ID: HeaderName = HeaderName::from_static("request-id");
const ANTHROPIC_BETA: HeaderName = HeaderName::from_static("anthropic-beta");
/// Bodies bigger than this are parsed on a blocking thread, so a 32 MiB
/// body doesn't stall other requests on the same worker.
const INLINE_PARSE_MAX_BYTES: usize = 1024 * 1024;

/// Client headers forwarded to Anthropic. Everything else is dropped.
const FORWARDED_REQUEST_HEADERS: [HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    ANTHROPIC_BETA,
];

/// Anthropic headers returned to the client, plus any rate-limit header
/// (`anthropic-ratelimit-*`), which SDKs use for backoff.
/// `content-encoding` is returned because the body is passed through as-is
/// (reqwest has no decompression features enabled).
const RETURNED_RESPONSE_HEADERS: [HeaderName; 5] = [
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::RETRY_AFTER,
    UPSTREAM_REQUEST_ID,
    HeaderName::from_static("x-should-retry"),
];
const RATE_LIMIT_HEADER_PREFIX: &str = "anthropic-ratelimit-";

/// `POST /v1/messages`. Runs after [`crate::auth::require_identity`], so the
/// identity and request ID are in the request extensions.
///
/// Owns the request's [`UsageRecorder`]; every exit path hands it on, so
/// exactly one usage record is written. Before sending, the body's facts are
/// read (a bad body is a 400) and the budget gate admits the request (or
/// refuses it with 403 or 503); nothing reaches Anthropic before both.
pub async fn messages(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let started_at = UtcDateTime::now();
    let recorder = UsageRecorder::start(
        Arc::clone(&state.usage_sink),
        request_id.clone(),
        Arc::clone(&identity),
    );
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return recorder.fail(body_rejection(rejection), None, false),
    };
    let facts = match read_facts(&body).await {
        // `anthropic-beta` can raise a model's limits.
        Ok(facts) => RequestFacts {
            beta: headers.contains_key(ANTHROPIC_BETA),
            ..facts
        },
        Err(error) => return recorder.fail(error, None, false),
    };
    let recorder = recorder.with_model(facts.model.clone());
    let admission = AdmissionTask {
        gate: Arc::clone(&state.budget),
        metrics: Arc::clone(&state.metrics),
        request_id,
        identity,
        facts,
        body_len: body.len(),
        started_at,
    };
    let (recorder, view) = match admission.run(recorder).await {
        Ok((recorder, view)) => (recorder.sent_upstream(), view),
        Err(refused) => return *refused,
    };

    let upstream = state.providers.anthropic().upstream();
    let sent = upstream
        .client()
        .post(upstream.endpoint().clone())
        .headers(upstream_request_headers(&headers, upstream.auth_header()))
        .body(body)
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) => {
            let (error, usage_uncertain) = upstream_send_error(error);
            return with_view(recorder.fail(error, None, usage_uncertain), &view);
        }
    };

    let recorder = recorder.with_upstream_request_id(upstream_request_id(response.headers()));
    let status = response.status();
    if let Err(error) = check_upstream_status(status) {
        // Anthropic answered with a status it does not bill for.
        return with_view(recorder.fail(error, Some(status), false), &view);
    }

    let headers = client_response_headers(response.headers());
    let meter = Meter::for_response(status, response.headers());
    // Stream the body through as it arrives, metering each chunk on the way.
    let upstream_body = Box::pin(response.bytes_stream().map_err(reqwest::Error::without_url));
    let metered = MeteredBody::new(upstream_body, meter, status, recorder);
    let mut client_response = Response::new(Body::from_stream(metered));
    *client_response.status_mut() = status;
    *client_response.headers_mut() = headers;
    // After the upstream allowlist, so only Garmr sets these.
    with_view(client_response, &view)
}

/// Adds the remaining-budget headers for an admitted request.
fn with_view(mut response: Response, view: &BudgetView) -> Response {
    response.headers_mut().extend(view_headers(view));
    response
}

/// The request's facts, parsed on a blocking thread if the body is large.
async fn read_facts(body: &Bytes) -> Result<RequestFacts, GatewayError> {
    if body.len() <= INLINE_PARSE_MAX_BYTES {
        return RequestFacts::parse(body).map_err(Into::into);
    }
    let body = body.clone();
    match tokio::task::spawn_blocking(move || RequestFacts::parse(&body)).await {
        Ok(facts) => facts.map_err(Into::into),
        Err(error) => {
            tracing::error!(%error, "request body parse task failed");
            Err(GatewayError::Internal)
        }
    }
}

/// Everything the gate needs, owned, so admission can run in its own task.
struct AdmissionTask {
    gate: Arc<dyn BudgetGate>,
    metrics: Arc<Metrics>,
    request_id: RequestId,
    identity: Arc<Identity>,
    facts: RequestFacts,
    body_len: usize,
    started_at: UtcDateTime,
}

impl AdmissionTask {
    /// Asks the gate, in a task that owns the recorder. If the client leaves
    /// while the gate decides, the handler is dropped but the task finishes:
    /// a ticket the gate issued (a strict hold already written) still lands
    /// in the recorder, whose record then settles it. Returns the recorder,
    /// ticket attached, with what the caller has left; or the refusal
    /// response (record written).
    async fn run(
        self,
        recorder: UsageRecorder,
    ) -> Result<(UsageRecorder, BudgetView), Box<Response>> {
        // In the request's span, so the gate's log lines carry its ID.
        let task = tokio::spawn(tracing::Instrument::instrument(
            async move {
                let asked = std::time::Instant::now();
                let admitted = self
                    .gate
                    .admit(AdmitRequest {
                        request_id: &self.request_id,
                        identity: &self.identity,
                        facts: &self.facts,
                        body_len: self.body_len,
                        started_at: self.started_at,
                    })
                    .await;
                self.metrics.admission_took(asked.elapsed());
                match admitted {
                    Ok(admission) => {
                        let view = admission.view.clone();
                        Ok((recorder.with_admission(admission), view))
                    }
                    // No ticket: nothing was held, so nothing is settled.
                    Err(error) => {
                        let mut refused = recorder.fail(error.into(), None, false);
                        refused.headers_mut().extend(refusal_headers(&error));
                        Err(Box::new(refused))
                    }
                }
            },
            tracing::Span::current(),
        ));
        task.await.unwrap_or_else(|error| {
            // The recorder was dropped in the task, writing the record.
            tracing::error!(%error, "budget admission task failed");
            Err(Box::new(GatewayError::Internal.into_response()))
        })
    }
}

/// Longest Anthropic `request-id` kept; theirs are about 30 characters.
const MAX_UPSTREAM_REQUEST_ID_LEN: usize = 128;
/// Kept in place of a malformed `request-id`.
const INVALID_UPSTREAM_REQUEST_ID: &str = "invalid";

/// Anthropic's `request-id` header, to store with the record. Upstream
/// controls it, so anything but a short `[A-Za-z0-9_-]` value is replaced by
/// `invalid` before it reaches logs or the ledger.
fn upstream_request_id(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(UPSTREAM_REQUEST_ID)?;
    let well_formed = value.to_str().ok().filter(|id| {
        !id.is_empty()
            && id.len() <= MAX_UPSTREAM_REQUEST_ID_LEN
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    });
    Some(
        well_formed
            .unwrap_or(INVALID_UPSTREAM_REQUEST_ID)
            .to_string(),
    )
}

/// The allowlisted client headers, plus the operator's key.
fn upstream_request_headers(
    client_headers: &HeaderMap,
    auth: Option<(&HeaderName, &HeaderValue)>,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in &FORWARDED_REQUEST_HEADERS {
        for value in client_headers.get_all(name) {
            headers.append(name, value.clone());
        }
    }
    if let Some((name, value)) = auth {
        headers.insert(name, value.clone());
    }
    headers
}

fn client_response_headers(upstream_headers: &HeaderMap) -> HeaderMap {
    upstream_headers
        .iter()
        .filter(|(name, _)| {
            RETURNED_RESPONSE_HEADERS.contains(name)
                || name.as_str().starts_with(RATE_LIMIT_HEADER_PREFIX)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Rejects upstream statuses that must not reach the client as-is.
///
/// 403 is mapped too, although Anthropic sometimes uses it for request-level
/// permission errors: telling those apart needs the body, which is streamed.
fn check_upstream_status(status: StatusCode) -> Result<(), GatewayError> {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        tracing::error!(%status, "upstream rejected the operator's Anthropic key");
        return Err(GatewayError::UpstreamUnavailable);
    }
    if status.is_redirection() {
        tracing::error!(%status, "upstream sent a redirect; check upstream.base_url");
        return Err(GatewayError::UpstreamUnavailable);
    }
    Ok(())
}

/// Turns axum's plain-text body rejection into an Anthropic-shaped error.
fn body_rejection(rejection: BytesRejection) -> GatewayError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        GatewayError::PayloadTooLarge
    } else {
        tracing::info!(error = %rejection.body_text(), "cannot read request body");
        GatewayError::BadRequest("cannot read request body")
    }
}

/// Maps a failed upstream call to the client error, plus whether Anthropic
/// may have spent tokens: anything but a failed connection means the request
/// may have been delivered.
fn upstream_send_error(error: reqwest::Error) -> (GatewayError, bool) {
    // `without_url`: the base URL may carry credentials for an internal proxy.
    let error = error.without_url();
    let maybe_delivered = !error.is_connect();
    if error.is_timeout() {
        tracing::warn!(error = ?error, "upstream timed out");
        (GatewayError::UpstreamTimeout, maybe_delivered)
    } else {
        tracing::warn!(error = ?error, "upstream request failed");
        (GatewayError::UpstreamUnavailable, maybe_delivered)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use crate::{
        config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
        provider::Upstream,
    };

    /// Config for an upstream at `base_url`, with a fake operator key.
    pub fn upstream_config(base_url: &str) -> crate::config::UpstreamConfig {
        let source = format!(
            "[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{base_url}\""
        );
        Config::parse(&source, |name| match name {
            ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
            DATABASE_URL_ENV => Some("postgres://unused/garmr".to_string()),
            _ => None,
        })
        .unwrap()
        .upstream
    }

    /// An upstream for tests that never reach it.
    pub fn unused_upstream() -> Arc<Upstream> {
        Arc::new(Upstream::new(&upstream_config("http://127.0.0.1:9")).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_name::{INVALID_MODEL_LABEL, MAX_MODEL_LEN};

    const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");

    /// The model label a body yields (with `max_tokens` added).
    fn requested_model(model: &serde_json::Value) -> Option<String> {
        let body = serde_json::json!({ "model": model, "max_tokens": 1 }).to_string();
        RequestFacts::parse(body.as_bytes()).unwrap().model
    }

    #[test]
    fn long_model_name_is_cut_to_the_limit() {
        let model = requested_model(&"m".repeat(1000).into()).unwrap();

        assert_eq!(model.len(), MAX_MODEL_LEN);
    }

    #[test]
    fn model_names_from_all_providers_are_kept() {
        for model in [
            "claude-sonnet-5-5",
            "anthropic.claude-v2:1",
            "claude@20250101",
            "org/model_1",
        ] {
            assert_eq!(requested_model(&model.into()).as_deref(), Some(model));
        }
    }

    #[test]
    fn model_name_with_other_characters_is_labelled_invalid() {
        for model in ["é", "a b", "a\nb", "a\"b", ""] {
            assert_eq!(
                requested_model(&model.into()).as_deref(),
                Some(INVALID_MODEL_LABEL)
            );
        }
        assert_eq!(
            requested_model(&7.into()).as_deref(),
            Some(INVALID_MODEL_LABEL)
        );
        assert_eq!(requested_model(&serde_json::Value::Null), None);
    }

    #[test]
    fn upstream_request_ids_are_kept_only_when_well_formed() {
        // Arrange
        let header = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(UPSTREAM_REQUEST_ID, HeaderValue::from_str(value).unwrap());
            headers
        };
        let cases = [
            ("req_011CUpstream-1", "req_011CUpstream-1"),
            ("req 1", "invalid"),
            ("req_1\"x", "invalid"),
            ("", "invalid"),
        ];

        for (value, expected) in cases {
            // Act + Assert
            assert_eq!(
                upstream_request_id(&header(value)).as_deref(),
                Some(expected),
                "{value}"
            );
        }
        assert_eq!(
            upstream_request_id(&header(&"a".repeat(129))).as_deref(),
            Some("invalid")
        );
        assert_eq!(
            upstream_request_id(&header(&"a".repeat(128))).map(|id| id.len()),
            Some(128)
        );
        assert_eq!(upstream_request_id(&HeaderMap::new()), None);
    }

    #[test]
    fn only_allowlisted_request_headers_are_forwarded() {
        let mut client = HeaderMap::new();
        client.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        client.insert(header::HOST, HeaderValue::from_static("gateway.internal"));
        client.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_static("Basic x"),
        );
        client.insert("forwarded", HeaderValue::from_static("for=1.2.3.4"));
        client.insert(X_API_KEY, HeaderValue::from_static("sk-garmr-client"));
        client.append("anthropic-beta", HeaderValue::from_static("a"));
        client.append("anthropic-beta", HeaderValue::from_static("b"));

        let operator_key = HeaderValue::from_static("sk-ant");
        let forwarded = upstream_request_headers(&client, Some((&X_API_KEY, &operator_key)));

        assert_eq!(forwarded.len(), 4); // content-type, 2x anthropic-beta, x-api-key
        assert_eq!(forwarded[X_API_KEY], "sk-ant");
        assert_eq!(forwarded.get_all("anthropic-beta").iter().count(), 2);
    }

    #[test]
    fn hop_by_hop_response_headers_are_dropped() {
        let mut upstream = HeaderMap::new();
        upstream.insert(header::CONNECTION, HeaderValue::from_static("close"));
        upstream.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        upstream.insert("request-id", HeaderValue::from_static("req_1"));

        let returned = client_response_headers(&upstream);

        assert_eq!(returned.len(), 1);
        assert_eq!(returned["request-id"], "req_1");
    }
}
