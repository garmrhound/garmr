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
    http::{HeaderMap, StatusCode},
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
    provider::{
        WireFormat,
        anthropic::headers::{
            ANTHROPIC_BETA, client_response_headers, upstream_request_headers, upstream_request_id,
        },
    },
    record::UsageRecorder,
    request_id::RequestId,
};

/// Largest request body accepted. Matches the Messages API limit; images and
/// PDFs make requests far bigger than axum's 2 MB default.
pub const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Bodies bigger than this are parsed on a blocking thread, so a 32 MiB
/// body doesn't stall other requests on the same worker.
const INLINE_PARSE_MAX_BYTES: usize = 1024 * 1024;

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
    let provider = state.providers.anthropic();
    let format = provider.format();
    match format {
        // The facts, header rules and request ID below are Anthropic's.
        WireFormat::AnthropicMessages => {}
        WireFormat::OpenAiChat => {
            // The registry refuses this, so it can't happen today: the
            // OpenAI edge arrives with `/v1/chat/completions`.
            tracing::error!(
                provider = provider.slug(),
                "no OpenAI Chat edge for /v1/messages"
            );
            return recorder.fail(GatewayError::Internal, None, false);
        }
    }
    let facts = match read_facts(&body, RequestFacts::parse).await {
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

    let upstream = provider.upstream();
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
    let meter = Meter::for_response(format, status, response.headers());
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

/// A request's facts, parsed by `parse` (one wire format's reader) on a
/// blocking thread if the body is large.
async fn read_facts<T, E>(body: &Bytes, parse: fn(&[u8]) -> Result<T, E>) -> Result<T, GatewayError>
where
    T: Send + 'static,
    E: Into<GatewayError> + Send + 'static,
{
    if body.len() <= INLINE_PARSE_MAX_BYTES {
        return parse(body).map_err(Into::into);
    }
    let body = body.clone();
    match tokio::task::spawn_blocking(move || parse(&body)).await {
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
                        // `/v1/messages` always goes to `anthropic`.
                        provider: crate::provider::ANTHROPIC,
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
    use crate::provider::openai::ChatFacts;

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

    #[tokio::test]
    async fn a_large_chat_body_is_read_on_a_blocking_thread() {
        // Arrange: past the inline limit, with an image part at the end.
        let padding = "a".repeat(INLINE_PARSE_MAX_BYTES);
        let body = Bytes::from(format!(
            r#"{{"model":"gpt-6-luna","n":2,"messages":[{{"role":"user","content":[
                {{"type":"text","text":"{padding}"}},{{"type":"image_url","image_url":{{"url":"u"}}}}
            ]}}]}}"#
        ));

        // Act
        let facts = read_facts(&body, ChatFacts::parse).await.expect("facts");

        // Assert
        assert!(body.len() > INLINE_PARSE_MAX_BYTES);
        assert_eq!(facts.n(), 2);
        assert!(facts.external_input());
    }

    #[tokio::test]
    async fn a_bad_chat_body_is_a_bad_request_at_any_size() {
        // Arrange
        let small = Bytes::from_static(br#"{"n":0}"#);
        let large = Bytes::from(format!(
            r#"{{"web_search_options":{{}},"x":"{}"}}"#,
            "a".repeat(INLINE_PARSE_MAX_BYTES)
        ));

        // Act
        let small = read_facts(&small, ChatFacts::parse).await;
        let large = read_facts(&large, ChatFacts::parse).await;

        // Assert
        assert!(matches!(small, Err(GatewayError::BadRequest(m)) if m.starts_with("n ")));
        assert!(matches!(
            large,
            Err(GatewayError::BadRequest(m)) if m.starts_with("web_search_options")
        ));
    }
}
