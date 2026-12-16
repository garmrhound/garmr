//! Forwards `POST /v1/messages` to the `anthropic` provider and
//! `POST /v1/chat/completions` ([`chat_completions`]) to the OpenAI Chat provider its
//! model routes to, each with the operator's key for that provider.
//!
//! Both routes run the same fixed phases ([`kernel`]: pin, read, route,
//! prepare, admit, rewrite, send) and share one core (`Exchange`):
//! admission in its own task, the send, the status check, metering and the
//! budget headers. Only the edge differs, by [`WireFormat`]: which facts
//! are read, how the provider is chosen, the body rewrite (OpenAI Chat
//! only), the header allowlists, the upstream request ID and the error
//! shape.
//!
//! Security rules (from the review of Tasks 3–4; the upstream's own, such as
//! never following redirects, are in [`crate::provider::Upstream`]):
//! - The upstream URL is fixed at startup; nothing from the client changes it.
//!   A client's model name only picks among configured providers, by exact
//!   name, with no fallback.
//! - Only allowlisted request headers go upstream, so the gateway key, cookies
//!   and proxy headers never leave the gateway. `Content-Length` is never
//!   forwarded: it is set from the body actually sent.
//! - Upstream 401/403 means the *operator's* key is wrong, so clients get 502.
//! - Only allowlisted response headers come back, so operator details (such as
//!   the Anthropic organisation id) stay private.

mod chat;
pub mod context;
mod estimate;
mod kernel;
mod large_body;

use std::sync::Arc;

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{State, rejection::BytesRejection},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::Response,
};
use futures_util::{StreamExt, TryStreamExt};
use time::UtcDateTime;

pub use self::chat::chat_completions;
pub use self::estimate::{estimate_chat_completions, estimate_messages};
pub use self::large_body::{LARGE_BODY_WAIT, LargeBodies, MAX_CONCURRENT_LARGE_BODIES};
use self::{
    context::{Decision, Outcome, Phase},
    kernel::{Endpoint, Kernel},
};
use crate::{
    AppState,
    budget::{
        AdmitFacts, AdmitRequest, Alternate, BudgetGate, BudgetView,
        headers::{Cost, cost_headers, refusal_headers, view_headers},
    },
    error::{ErrorShape, GatewayError, REASON_HEADER, ReasonCode, reason_header},
    identity::Identity,
    logging::LogThrottle,
    metering::{Meter, MeteredBody, ReadBody},
    metrics::Metrics,
    provider::{Provider, WireFormat, anthropic, openai},
    record::UsageRecorder,
    request_id::{self, RequestId},
};

/// Largest request body accepted. Matches the Messages API limit; images and
/// PDFs make requests far bigger than axum's 2 MB default.
pub const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// `POST /v1/messages`. Runs after [`crate::auth::require_identity`], so the
/// identity and request ID are in the request extensions.
///
/// Always the `anthropic` provider: this route never routes by model.
/// Without one, every request is a 404, recorded with no provider. The
/// kernel's phases ([`kernel`]) do the rest: exactly one usage record is
/// written, and nothing reaches Anthropic before the body's facts are read
/// (a bad body is a 400) and the budget gate admits the request (or
/// refuses it with 403 or 503).
pub async fn messages(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    Kernel::new(&state, Endpoint::Messages, request_id, identity)
        .run(headers, body)
        .await
}

/// One authenticated request to one provider, from admission to the
/// response: what both routes share.
struct Exchange<'a> {
    state: &'a AppState,
    provider: &'a Provider,
    request_id: RequestId,
    identity: Arc<Identity>,
    started_at: UtcDateTime,
    shape: ErrorShape,
}

/// Who is asking and when the request arrived: its handler's entry, so
/// its budget period and price are as of then.
type Caller = (RequestId, Arc<Identity>, UtcDateTime);

impl<'a> Exchange<'a> {
    fn new(
        state: &'a AppState,
        provider: &'a Provider,
        (request_id, identity, started_at): Caller,
        shape: ErrorShape,
    ) -> Self {
        Self {
            state,
            provider,
            request_id,
            identity,
            started_at,
            shape,
        }
    }

    /// Asks the gate to admit the request to this provider (see
    /// [`AdmissionTask`]).
    async fn admit(
        &self,
        recorder: UsageRecorder,
        facts: AdmitFacts,
        alternates: Vec<Alternate>,
        body_len: usize,
        forwarded: bool,
        end_user: Option<crate::identity::AssertedEndUser>,
    ) -> Result<(UsageRecorder, BudgetView), Box<Response>> {
        AdmissionTask {
            gate: Arc::clone(&self.state.budget),
            metrics: Arc::clone(&self.state.metrics),
            request_id: self.request_id.clone(),
            identity: Arc::clone(&self.identity),
            provider: self.provider.slug().to_owned(),
            facts,
            alternates,
            body_len,
            started_at: self.started_at,
            forwarded,
            shape: self.shape,
            end_user,
        }
        .run(recorder)
        .await
    }

    /// Sends `body` with the provider's key and the allowlisted client
    /// headers, and streams the answer back, metered. `body` is what goes
    /// upstream, so reqwest sets `Content-Length` from it. `on_failure`
    /// says what a failure before the first byte becomes: the provider's
    /// answer, or, for an alias's only target, ADR 0006's retryable 503.
    async fn send(
        &self,
        recorder: UsageRecorder,
        view: &BudgetView,
        body: Bytes,
        client_headers: &HeaderMap,
        on_failure: OnFailure,
    ) -> Response {
        match self
            .try_send(recorder, view, body, client_headers, on_failure)
            .await
        {
            Ok(response) => response,
            // Unreachable: `try_send` hands the recorder back only on
            // `OnFailure::FallBack`, which no caller of `send` passes.
            Err(recorder) => {
                tracing::error!("a send that may not fall back handed its recorder back");
                with_view(
                    recorder.fail(GatewayError::UpstreamUnavailable, None, false),
                    view,
                )
            }
        }
    }

    /// [`Self::send`], except that on [`OnFailure::FallBack`] (an alias
    /// with a later target its ticket can price, 5a slice 5, part 3c) an
    /// attempt that fails before the first byte in a way the next target
    /// may be tried after ([`falls_back`]) sends nothing to the client: the
    /// failed answer is dropped unread, the send's decision record says
    /// `fell_back` and why, and the recorder comes back for the next
    /// target. On [`OnFailure::Refuse`] (an alias's last target) the same
    /// failure is ADR 0006's retryable 503 instead ([`Self::refuse`]),
    /// except a refused operator key (401, 403), which stays the 502.
    /// Either way the attempt costs nothing: nothing was generated. The
    /// recorder comes back boxed: it is large, and only a fallback moves it.
    async fn try_send(
        &self,
        recorder: UsageRecorder,
        view: &BudgetView,
        body: Bytes,
        client_headers: &HeaderMap,
        on_failure: OnFailure,
    ) -> Result<Response, Box<UsageRecorder>> {
        let mut recorder = recorder.sent_upstream();
        let slug = Some(self.provider.slug());
        let response = match self.post(body, client_headers).await {
            Ok(response) => response,
            Err(error) => {
                let (error, usage_uncertain) = upstream_send_error(error);
                // Only a request that never reached the provider: one
                // that may have been delivered may have been generated.
                if !usage_uncertain {
                    match on_failure {
                        OnFailure::FallBack => {
                            self.fell_back(error.reason(), None);
                            Decision::passed(Phase::Send, Outcome::FellBack, slug)
                                .because(error.reason())
                                .write(&mut recorder);
                            return Err(Box::new(recorder));
                        }
                        OnFailure::Refuse => {
                            return Ok(with_view(
                                self.refuse(recorder, error.reason(), None, None),
                                view,
                            ));
                        }
                        OnFailure::Answer => {}
                    }
                }
                Decision::passed(Phase::Send, Outcome::Failed, slug)
                    .because(error.reason())
                    .write(&mut recorder);
                return Ok(with_view(recorder.fail(error, None, usage_uncertain), view));
            }
        };
        let format = self.provider.format();
        let mut recorder =
            recorder.with_upstream_request_id(upstream_request_id(format, response.headers()));
        let status = response.status();
        if let Some(reason) = falls_back(status) {
            match on_failure {
                OnFailure::FallBack => {
                    self.fell_back(reason, Some(status));
                    // Dropped unread: the connection closes, nothing is
                    // buffered.
                    drop(response);
                    Decision::passed(Phase::Send, Outcome::FellBack, slug)
                        .because(reason)
                        .with_status(status.as_u16())
                        .write(&mut recorder);
                    return Err(Box::new(recorder));
                }
                // A key the provider refused is the operator's to fix, not
                // an outage: it stays the 502 below, with its error log,
                // so clients aren't told to retry what can't succeed.
                OnFailure::Refuse if !refused_key(status) => {
                    let after = retry_after_seconds(response.headers());
                    // Dropped unread, as for a fallback.
                    drop(response);
                    return Ok(with_view(
                        self.refuse(recorder, reason, Some(status), after),
                        view,
                    ));
                }
                OnFailure::Refuse | OnFailure::Answer => {}
            }
        }
        if let Err(error) = check_upstream_status(status, self.provider.slug()) {
            // The provider answered with a status it does not bill for.
            Decision::passed(Phase::Send, Outcome::Failed, slug)
                .because(error.reason())
                .with_status(status.as_u16())
                .write(&mut recorder);
            return Ok(with_view(recorder.fail(error, Some(status), false), view));
        }
        Decision::passed(Phase::Send, Outcome::Answered, slug)
            .with_status(status.as_u16())
            .write(&mut recorder);
        // After the upstream allowlist, so only Garmr sets these.
        Ok(with_view(self.relay(response, recorder).await, view))
    }

    /// An alias's last target failed before the first byte for `reason`
    /// (with the provider's `status`, if it answered): ADR 0006's
    /// retryable 503, [`GatewayError::AliasUnavailable`], never another
    /// provider and never the provider's own answer, whose body is dropped
    /// unread. It costs $0 like any failure before generation (the record
    /// keeps the provider's status). The send's decision record says
    /// `failed` with the provider's reason and status, so the last failure
    /// is on the record; `retry-after` is the provider's when it gave one
    /// in seconds ([`retry_after_seconds`]), else Garmr's one second. Not
    /// for a refused key (401, 403), which stays the 502.
    fn refuse(
        &self,
        mut recorder: UsageRecorder,
        reason: ReasonCode,
        status: Option<StatusCode>,
        retry_after: Option<HeaderValue>,
    ) -> Response {
        static REFUSAL_LOG: LogThrottle = LogThrottle::new();
        if let Some(suppressed) = REFUSAL_LOG.allow() {
            tracing::warn!(
                request_id = self.request_id.as_str(),
                provider = self.provider.slug(),
                reason = reason.as_str(),
                status = status.map(|status| status.as_u16()),
                suppressed,
                "an alias's last target failed before the first byte; answering 503"
            );
        }
        let mut decision =
            Decision::passed(Phase::Send, Outcome::Failed, Some(self.provider.slug()))
                .because(reason);
        if let Some(status) = status {
            decision = decision.with_status(status.as_u16());
        }
        decision.write(&mut recorder);
        let mut response = recorder.fail(GatewayError::AliasUnavailable, status, false);
        if let Some(after) = retry_after {
            response.headers_mut().insert(RETRY_AFTER, after);
        }
        response
    }

    /// An alias attempt at this provider failed before the first byte
    /// for `reason` (with the provider's `status`, if it answered) and the
    /// next target will be tried: logged with the request ID, so one
    /// request's attempts can be found, and counted in
    /// `garmr_alias_fallbacks_total`, so a provider failing behind an
    /// alias shows in the metrics although every request succeeds.
    ///
    /// The warning is throttled to one a second across the gateway (with
    /// the number left out since), since a target that is down fails every
    /// request behind its alias; the counter carries the volume.
    fn fell_back(&self, reason: ReasonCode, status: Option<StatusCode>) {
        static FALLBACK_LOG: LogThrottle = LogThrottle::new();
        if let Some(suppressed) = FALLBACK_LOG.allow() {
            tracing::warn!(
                request_id = self.request_id.as_str(),
                provider = self.provider.slug(),
                reason = reason.as_str(),
                status = status.map(|status| status.as_u16()),
                suppressed,
                "alias target failed before the first byte; trying the next"
            );
        }
        self.state
            .metrics
            .alias_fell_back(self.provider.slug(), reason);
    }

    /// The request to the provider's fixed endpoint.
    async fn post(
        &self,
        body: Bytes,
        client_headers: &HeaderMap,
    ) -> reqwest::Result<reqwest::Response> {
        let upstream = self.provider.upstream();
        let headers = upstream_request_headers(
            self.provider.format(),
            client_headers,
            upstream.auth_header(),
        );
        upstream
            .client()
            .post(upstream.endpoint().clone())
            .headers(headers)
            .body(body)
            .send()
            .await
    }

    /// The provider's answer, metered on the way, with the format's
    /// allowlisted headers and Garmr's cost headers (see [`costed`]). An
    /// error from a provider whose error bodies aren't passed on
    /// ([`Provider::passes_upstream_error_bodies`]) gets a static body.
    async fn relay(&self, response: reqwest::Response, recorder: UsageRecorder) -> Response {
        let format = self.provider.format();
        let status = response.status();
        let headers = client_response_headers(format, response.headers());
        let meter = Meter::for_response(format, status, response.headers());
        if !status.is_success() && !self.provider.passes_upstream_error_bodies() {
            tracing::warn!(
                %status,
                provider = self.provider.slug(),
                "upstream error; its body is not passed on"
            );
            // Dropped unread: the connection closes, nothing is buffered.
            drop(response);
            let body = openai::error::upstream_error_body(status).to_string();
            let body =
                futures_util::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from(body))]);
            let headers = replaced_error_headers(&headers);
            return costed(
                MeteredBody::new(body, meter, status, recorder),
                status,
                headers,
            )
            .await;
        }
        let upstream_body = Box::pin(response.bytes_stream().map_err(reqwest::Error::without_url));
        let metered = MeteredBody::new(upstream_body, meter, status, recorder);
        costed(metered, status, headers).await
    }
}

/// The response for a metered body, with `x-garmr-cost-usd` (Decision 3
/// of the milestone 4b plan):
/// - an error status: what it settles at (nothing), known before the body;
/// - a JSON body: read whole first (up to `MAX_METERED_JSON_BYTES`), so the
///   header is what it settles at; it is then sent once, whole;
/// - anything else (a stream, a body past the cap, a failed read): the
///   admission estimate, and the body streams as it arrives.
async fn costed<S, E>(body: MeteredBody<S>, status: StatusCode, headers: HeaderMap) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Unpin + Send + 'static,
    E: Into<axum::BoxError> + std::fmt::Debug + Send + 'static,
{
    if let Some(cost) = body.cost_before_body() {
        return with_cost(streamed(body, status, headers), cost);
    }
    let estimate = body.estimated_cost();
    if !body.reads_whole() {
        return with_cost(streamed(body, status, headers), estimate);
    }
    match body.read_whole().await {
        ReadBody::Whole { body, cost } => {
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            with_cost(response, cost)
        }
        ReadBody::Partial { read, rest } => {
            let body = futures_util::stream::iter(read).chain(rest);
            with_cost(streamed(body, status, headers), estimate)
        }
    }
}

/// Adds the cost headers, replacing any already there.
fn with_cost(mut response: Response, cost: Cost) -> Response {
    for (name, value) in cost_headers(cost) {
        if let Some(name) = name {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// A response whose body is `body`, streamed.
fn streamed<S, E>(body: S, status: StatusCode, headers: HeaderMap) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<axum::BoxError> + 'static,
{
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// The headers kept with a replaced upstream error: those a client backs
/// off by (`retry-after`, `x-ratelimit-*`) and the provider's request ID,
/// from the already allowlisted set, plus the new body's type and its
/// reason code (`upstream_error`).
fn replaced_error_headers(allowlisted: &HeaderMap) -> HeaderMap {
    let mut headers: HeaderMap = allowlisted
        .iter()
        .filter(|(name, _)| {
            let name = name.as_str();
            name == "retry-after" || name == "x-request-id" || name.starts_with("x-ratelimit-")
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(REASON_HEADER, reason_header(ReasonCode::UpstreamError));
    headers
}

/// The client headers that go upstream, by the provider's format.
fn upstream_request_headers(
    format: WireFormat,
    client_headers: &HeaderMap,
    auth: Option<(&HeaderName, &HeaderValue)>,
) -> HeaderMap {
    match format {
        WireFormat::AnthropicMessages => {
            anthropic::headers::upstream_request_headers(client_headers, auth)
        }
        WireFormat::OpenAiChat => openai::headers::upstream_request_headers(client_headers, auth),
    }
}

/// The provider's request ID, by its format.
fn upstream_request_id(format: WireFormat, headers: &HeaderMap) -> Option<String> {
    match format {
        WireFormat::AnthropicMessages => anthropic::headers::upstream_request_id(headers),
        WireFormat::OpenAiChat => openai::headers::upstream_request_id(headers),
    }
}

/// The provider headers that come back, by its format.
fn client_response_headers(format: WireFormat, headers: &HeaderMap) -> HeaderMap {
    match format {
        WireFormat::AnthropicMessages => anthropic::headers::client_response_headers(headers),
        WireFormat::OpenAiChat => openai::headers::client_response_headers(headers),
    }
}

/// Adds the remaining-budget headers for an admitted request.
fn with_view(mut response: Response, view: &BudgetView) -> Response {
    response.headers_mut().extend(view_headers(view));
    response
}

/// A request's facts, parsed by `parse` (one wire format's reader); on a
/// blocking thread, bounded by `large`, if the body is large.
async fn read_facts<T, E>(
    large: &LargeBodies,
    body: &Bytes,
    parse: fn(&[u8]) -> Result<T, E>,
) -> Result<T, GatewayError>
where
    T: Send + 'static,
    E: Into<GatewayError> + Send + 'static,
{
    let body = body.clone();
    large
        .run(body.len(), move || parse(&body))
        .await?
        .map_err(Into::into)
}

/// Everything the gate needs, owned, so admission can run in its own task.
struct AdmissionTask {
    gate: Arc<dyn BudgetGate>,
    metrics: Arc<Metrics>,
    request_id: RequestId,
    identity: Arc<Identity>,
    /// The slug of the provider the request goes to.
    provider: String,
    facts: AdmitFacts,
    /// An alias's later targets, held for too ([`AdmitRequest::alternates`]).
    alternates: Vec<Alternate>,
    body_len: usize,
    started_at: UtcDateTime,
    /// Routed only because its provider forwards unlisted models.
    forwarded: bool,
    shape: ErrorShape,
    /// Optional end user asserted by a trusted key (carrying only id + hash).
    end_user: Option<crate::identity::AssertedEndUser>,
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
        let shape = self.shape;
        let request_id = self.request_id.clone();
        let provider = self.provider.clone();
        // In the request's span, so the gate's log lines carry its ID, and
        // its request-ID scope, so a refusal's body does.
        let task = tokio::spawn(tracing::Instrument::instrument(
            request_id::scope(request_id, async move {
                let asked = std::time::Instant::now();
                let admitted = self
                    .gate
                    .admit_with_end_user(
                        AdmitRequest {
                            forwarded: self.forwarded,
                            alternates: &self.alternates,
                            request_id: &self.request_id,
                            identity: &self.identity,
                            provider: &self.provider,
                            facts: &self.facts,
                            body_len: self.body_len,
                            started_at: self.started_at,
                        },
                        self.end_user.as_ref(),
                    )
                    .await;
                self.metrics.admission_took(asked.elapsed());
                match admitted {
                    Ok(admission) => {
                        let mut recorder = recorder;
                        Decision::passed(Phase::Admit, Outcome::Admitted, Some(&self.provider))
                            .write(&mut recorder);
                        let view = admission.view.clone();
                        Ok((recorder.with_admission(admission), view))
                    }
                    // No ticket: nothing was held, so nothing is settled.
                    Err(error) => {
                        let client = error.into_gateway_error(self.started_at);
                        let mut recorder = recorder;
                        Decision::refused(Phase::Admit, Some(&self.provider), client.reason())
                            .write(&mut recorder);
                        let mut refused = recorder.fail(client, None, false);
                        refused.headers_mut().extend(refusal_headers(&error));
                        Err(Box::new(refused))
                    }
                }
            }),
            tracing::Span::current(),
        ));
        task.await.unwrap_or_else(|error| {
            // The recorder was dropped in the task, writing the record.
            tracing::error!(%error, "budget admission task failed");
            let failure = GatewayError::Internal;
            // The recorder went with the task: this one is logged only.
            Decision::refused(Phase::Admit, Some(&provider), failure.reason()).log();
            Err(Box::new(failure.into_response_as(shape)))
        })
    }
}

/// Whether an alias's next target is tried after a provider answered
/// `status` (5a slice 5, part 3c), and the reason its decision record
/// gives: a status that means this provider can't serve the request now
/// (429, any 5xx) or that Garmr can't use it (401, 403: the operator's
/// key), all before generation, so the attempt costs nothing. Any other
/// status is the provider's answer, passed on.
fn falls_back(status: StatusCode) -> Option<ReasonCode> {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        Some(ReasonCode::UpstreamUnavailable)
    } else if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        Some(ReasonCode::UpstreamError)
    } else {
        None
    }
}

/// What a send does when its provider fails before the first byte in a
/// way [`falls_back`] (or a refused connection) names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnFailure {
    /// Not an alias: the provider's answer, as it always was.
    Answer,
    /// An alias with a later target its ticket can price: try that one.
    FallBack,
    /// An alias's last target, or a pinned alias's only one: a retryable
    /// 503 (ADR 0006).
    Refuse,
}

const RETRY_AFTER: HeaderName = HeaderName::from_static("retry-after");

/// The longest `retry-after` passed on with an alias's 503, in seconds.
const MAX_RETRY_AFTER_SECS: u32 = 3_600;

/// A provider's `retry-after` when it is a plain count of seconds from 1
/// to [`MAX_RETRY_AFTER_SECS`], to pass on with an alias's 503; `None`
/// for anything else (an HTTP date, 0, too long, junk), so Garmr's own
/// one second stands. Never 0: with `x-should-retry: true` that would be
/// a hot loop.
fn retry_after_seconds(headers: &HeaderMap) -> Option<HeaderValue> {
    let value = headers.get(RETRY_AFTER)?;
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 4 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let seconds: u32 = value.to_str().ok()?.parse().ok()?;
    (1..=MAX_RETRY_AFTER_SECS)
        .contains(&seconds)
        .then(|| HeaderValue::from(seconds))
}

/// The provider refused the operator's key: `401` or `403`.
fn refused_key(status: StatusCode) -> bool {
    status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN
}

/// Rejects upstream statuses that must not reach the client as-is.
///
/// 403 is mapped too, although a provider sometimes uses it for
/// request-level permission errors: telling those apart needs the body,
/// which is streamed.
fn check_upstream_status(status: StatusCode, provider: &str) -> Result<(), GatewayError> {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        tracing::error!(%status, provider, "upstream rejected the operator's key");
        return Err(GatewayError::UpstreamUnavailable);
    }
    if status.is_redirection() {
        tracing::error!(%status, provider, "upstream sent a redirect; check its base_url");
        return Err(GatewayError::UpstreamUnavailable);
    }
    Ok(())
}

/// Turns axum's plain-text body rejection into a gateway error.
fn body_rejection(rejection: BytesRejection) -> GatewayError {
    if crate::body_deadline::is_deadline(&rejection) {
        tracing::info!("request body not received before the deadline");
        GatewayError::RequestTimeout
    } else if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        GatewayError::PayloadTooLarge
    } else {
        tracing::info!(error = %rejection.body_text(), "cannot read request body");
        GatewayError::BadRequest("cannot read request body")
    }
}

/// Maps a failed upstream call to the client error, plus whether the
/// provider may have spent tokens: anything but a failed connection means
/// the request may have been delivered.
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
            DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
            _ => None,
        })
        .unwrap()
        .upstream
        .expect("[upstream] configures anthropic")
    }

    /// An upstream for tests that never reach it.
    pub fn unused_upstream() -> Upstream {
        Upstream::new(&upstream_config("http://127.0.0.1:9")).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_retry_after_of_one_second_to_an_hour_is_passed_on() {
        let cases = [
            ("1", Some("1")),
            ("30", Some("30")),
            ("3600", Some("3600")),
            ("0030", Some("30")),
            ("0", None),
            ("0000", None),
            ("3601", None),
            ("99999", None),
            ("", None),
            ("-1", None),
            (" 5", None),
            ("1.5", None),
            ("Wed, 21 Oct 2026 07:28:00 GMT", None),
        ];
        for (sent, kept) in cases {
            // Arrange
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, HeaderValue::from_str(sent).unwrap());

            // Act
            let passed = retry_after_seconds(&headers);

            // Assert
            assert_eq!(
                passed.as_ref().map(|value| value.to_str().unwrap()),
                kept,
                "{sent:?}"
            );
        }
        assert_eq!(retry_after_seconds(&HeaderMap::new()), None);
    }
    use crate::budget::RequestFacts;
    use crate::model_name::{INVALID_MODEL_LABEL, MAX_MODEL_LEN};
    use crate::provider::{INLINE_PARSE_MAX_BYTES, openai::ChatFacts};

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
    fn only_statuses_that_mean_try_elsewhere_fall_back() {
        // Arrange
        let falling = [401, 403, 429, 500, 502, 503, 504, 599];
        let answering = [200, 201, 204, 301, 400, 404, 408, 409, 413, 422];

        // Act
        let fell = |code: u16| falls_back(StatusCode::from_u16(code).unwrap());

        // Assert
        for code in falling {
            assert!(fell(code).is_some(), "{code}");
        }
        for code in answering {
            assert_eq!(fell(code), None, "{code}");
        }
        assert_eq!(fell(401), Some(ReasonCode::UpstreamUnavailable));
        assert_eq!(fell(403), Some(ReasonCode::UpstreamUnavailable));
        assert_eq!(fell(429), Some(ReasonCode::UpstreamError));
        assert_eq!(fell(503), Some(ReasonCode::UpstreamError));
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
        let facts = read_facts(&LargeBodies::default(), &body, ChatFacts::parse)
            .await
            .expect("facts");

        // Assert
        assert!(body.len() > INLINE_PARSE_MAX_BYTES);
        assert_eq!(facts.n(), 2);
        assert!(facts.external_input());
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_body_with_no_permit_in_time_is_busy_and_a_small_one_is_read() {
        // Arrange
        let (large, _held) = LargeBodies::exhausted().await;
        let big = Bytes::from(format!(
            r#"{{"model":"m","x":"{}"}}"#,
            "a".repeat(INLINE_PARSE_MAX_BYTES)
        ));
        let small = Bytes::from_static(br#"{"model":"m"}"#);

        // Act
        let refused = read_facts(&large, &big, ChatFacts::parse).await;
        let read = read_facts(&large, &small, ChatFacts::parse).await;

        // Assert
        assert!(matches!(refused, Err(GatewayError::Busy)));
        assert!(read.is_ok());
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
        let small = read_facts(&LargeBodies::default(), &small, ChatFacts::parse).await;
        let large = read_facts(&LargeBodies::default(), &large, ChatFacts::parse).await;

        // Assert
        assert!(matches!(
            small,
            Err(GatewayError::InvalidField { message, param: "n" }) if message.starts_with("n ")
        ));
        assert!(matches!(
            large,
            Err(GatewayError::InvalidField {
                param: "web_search_options",
                ..
            })
        ));
    }
}
