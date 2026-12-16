//! `POST /garmr/v1/estimate/messages` and
//! `POST /garmr/v1/estimate/chat/completions`: the pre-flight cost read
//! (milestone 5a slice 4, part D). The body is the request the client would
//! send to `/v1/messages` or `/v1/chat/completions`; the answer is what
//! Garmr would estimate and hold for it, and whether it would be admitted
//! now. It runs the kernel's phases up to admission ([`Kernel::estimate`])
//! and holds, sends and writes nothing.
//!
//! It reveals only what that request's own response headers would: the
//! estimate (`x-garmr-cost-usd` with basis `estimate` or `unpriced`), what
//! is left of the caller's own and team budgets once the hold is counted
//! (`x-garmr-budget-*`, never the org's), or the refusal's reason, message
//! and reset time. Advisory: the real request is admitted afresh.

use std::sync::Arc;

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{State, rejection::BytesRejection},
    http::{HeaderMap, HeaderValue, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use time::{OffsetDateTime, UtcDateTime};

use super::kernel::{Endpoint, Kernel};
use crate::{
    AppState,
    budget::{AdmitError, BudgetView, Preview, headers::Cost},
    error::GatewayError,
    identity::Identity,
    metrics::EstimateOutcome,
    my_budget::Left,
    rate_limit::RateLimitExceeded,
    request_id::RequestId,
};

/// `POST /garmr/v1/estimate/messages`: what `POST /v1/messages` with this
/// body would be estimated at and hold. Errors in Anthropic's shape.
pub async fn estimate_messages(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    Kernel::new(&state, Endpoint::Messages, request_id, identity)
        .estimate(headers, body)
        .await
}

/// `POST /garmr/v1/estimate/chat/completions`: what
/// `POST /v1/chat/completions` with this body would be estimated at and
/// hold. Errors in OpenAI's shape.
pub async fn estimate_chat_completions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    Kernel::new(&state, Endpoint::ChatCompletions, request_id, identity)
        .estimate(headers, body)
        .await
}

/// What the gate said about a routed request.
pub(super) enum Answer {
    /// Judged against the budgets: admitted or refused, with its estimate.
    Previewed(Preview),
    /// Refused before it could be priced (an unpriced model under `block`,
    /// a provider with no prices, an unpriceable estimate): no estimate.
    Unpriced(AdmitError),
    /// Refused by a rate limit (without counting anything).
    RateLimited(RateLimitExceeded),
    /// Denied by a `policy` callout before the gate (5c decision 4): the
    /// refusal the request would get, with the entry's name and the
    /// callout's code, and no estimate, as nothing reached the gate.
    Callout(GatewayError),
}

/// The answer's body: money as decimal-dollar strings, like the budget read.
#[derive(Serialize)]
struct Estimated<'a> {
    admitted: bool,
    provider: &'a str,
    /// The requested model, as a label (as on the usage record).
    model: Option<&'a str>,
    estimate: Option<EstimateBody>,
    hold: Option<Hold>,
    /// An `alert` policy would let it past one of the caller's own or team
    /// budgets (`x-garmr-budget-over-limit`): the view's flag, never the
    /// org's. Neither the enforcement nor an outage is said outright, as
    /// the response's headers say neither, though `hold` shows the
    /// enforcement (nothing is held under `loose`).
    over_limit: bool,
    /// What would be left once the hold is counted; empty when refused.
    #[serde(flatten)]
    left: Left,
    refusal: Option<Refusal>,
}

#[derive(Serialize)]
struct EstimateBody {
    input_tokens: u64,
    output_tokens: u64,
    /// What `x-garmr-cost-usd` says for a response whose usage comes later.
    cost_usd: String,
    /// `estimate`, or `unpriced` for a forwarded model nothing prices
    /// (`cost_usd` is then `0.00`; the hold still is not).
    basis: &'static str,
}

#[derive(Serialize)]
struct Hold {
    usd: String,
    tokens: u64,
}

#[derive(Serialize)]
struct Refusal {
    /// The reason code the request itself would get (`x-garmr-reason`).
    reason: &'static str,
    message: String,
    #[serde(with = "time::serde::rfc3339::option")]
    resets_at: Option<OffsetDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_secs: Option<u64>,
    /// The `policy` entry that denied it, and the callout's code, as the
    /// request's error body's `garmr` object would carry them (5c).
    #[serde(skip_serializing_if = "Option::is_none")]
    callout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callout_reason: Option<String>,
}

impl Refusal {
    fn of(error: AdmitError, started_at: UtcDateTime) -> Self {
        Self::of_gateway(&error.into_gateway_error(started_at))
    }

    fn of_gateway(error: &GatewayError) -> Self {
        let garmr = error.garmr_object();
        let text = |key: &str| garmr.get(key).and_then(|v| v.as_str()).map(str::to_owned);
        Self {
            reason: error.reason().as_str(),
            message: error.to_string(),
            resets_at: error.resets_at().map(OffsetDateTime::from),
            retry_after_secs: None,
            callout: text("callout"),
            callout_reason: text("callout_reason"),
        }
    }

    fn rate_limited(exceeded: RateLimitExceeded) -> Self {
        let error = exceeded.into_gateway_error();
        Self {
            reason: error.reason().as_str(),
            message: error.to_string(),
            resets_at: None,
            retry_after_secs: Some(exceeded.retry_after_secs),
            callout: None,
            callout_reason: None,
        }
    }
}

/// The 200 answer, and how to count it.
pub(super) fn render(
    answer: Answer,
    provider: &str,
    model: Option<&str>,
    started_at: UtcDateTime,
) -> (Response, EstimateOutcome) {
    let body = match &answer {
        Answer::Previewed(Preview { admission, refused }) => {
            let basis = Cost::estimate(admission).basis;
            Estimated {
                admitted: refused.is_none(),
                provider,
                model,
                estimate: Some(EstimateBody {
                    input_tokens: admission.estimate.input_tokens,
                    output_tokens: admission.estimate.output_tokens,
                    cost_usd: admission.estimated_cost.to_string(),
                    basis: basis.as_str(),
                }),
                hold: Some(Hold {
                    usd: admission.held.to_string(),
                    tokens: admission.held_tokens,
                }),
                over_limit: admission.view.over_limit,
                left: Left::new(&admission.view),
                refusal: refused.map(|error| Refusal::of(error, started_at)),
            }
        }
        Answer::Unpriced(error) => Estimated {
            admitted: false,
            provider,
            model,
            estimate: None,
            hold: None,
            over_limit: false,
            left: Left::new(&BudgetView::default()),
            refusal: Some(Refusal::of(*error, started_at)),
        },
        Answer::RateLimited(exceeded) => Estimated {
            admitted: false,
            provider,
            model,
            estimate: None,
            hold: None,
            over_limit: false,
            left: Left::new(&BudgetView::default()),
            refusal: Some(Refusal::rate_limited(*exceeded)),
        },
        Answer::Callout(error) => Estimated {
            admitted: false,
            provider,
            model,
            estimate: None,
            hold: None,
            over_limit: false,
            left: Left::new(&BudgetView::default()),
            refusal: Some(Refusal::of_gateway(error)),
        },
    };
    let outcome = if body.admitted {
        EstimateOutcome::Admitted
    } else {
        EstimateOutcome::Refused
    };
    // Personal, like the budget read: no shared cache may keep it.
    let response = (
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
        .into_response();
    (response, outcome)
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use serde_json::Value;

    use super::*;
    use crate::budget::test_support::admission;

    async fn body(answer: Answer) -> Value {
        let (response, _) = render(answer, "anthropic", Some("m"), UtcDateTime::now());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn an_org_alert_limit_passed_is_never_shown_as_over_limit() {
        // Arrange: the org's `alert` limit is passed (the ticket's flag, which
        // the ledger records), but none of the caller's own or team budgets
        // (the view's flag, which the header shows).
        let mut passed_org = admission();
        passed_org.over_limit = true;
        passed_org.during_outage = true;
        passed_org.view.over_limit = false;
        let mut passed_own = admission();
        passed_own.view.over_limit = true;

        // Act
        let org = body(Answer::Previewed(Preview::admitted(passed_org))).await;
        let own = body(Answer::Previewed(Preview::admitted(passed_own))).await;

        // Assert: as `x-garmr-budget-over-limit` would say; and no field the
        // headers don't carry.
        assert_eq!(org["over_limit"], false);
        assert_eq!(own["over_limit"], true);
        assert!(org.get("during_outage").is_none());
        assert!(org.get("enforcement").is_none());
    }
}
