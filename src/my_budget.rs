//! `GET /garmr/v1/budget`: what the caller has left of their own and their
//! team's budgets now, from the same spend and the same rule admission
//! judges by. The response headers also subtract that request's own hold
//! (strict), so they can show less than this. Never the org's.
//! Authenticated by the gateway key, like `/v1/messages`.
//!
//! At most [`MAX_CONCURRENT_BUDGET_READS`] run at once; more get a
//! retryable 503 straight away, so a client looping on it can't take the
//! connections admission needs (there is no rate limiting yet).

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderValue, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use time::OffsetDateTime;

use crate::{
    AppState,
    budget::{AdmitError, BudgetView, Remaining},
    error::GatewayError,
    identity::Identity,
};

/// Most budget reads handled at once on one gateway. `main` lowers it to a
/// quarter of the database pool, so reads can never take the connections
/// admission needs.
pub const MAX_CONCURRENT_BUDGET_READS: usize = 4;

/// The concurrent budget reads for a database pool of `connections`: a
/// quarter of it, at least one, at most [`MAX_CONCURRENT_BUDGET_READS`].
#[must_use]
pub fn budget_reads_for(connections: u32) -> usize {
    usize::try_from(connections / 4)
        .unwrap_or(MAX_CONCURRENT_BUDGET_READS)
        .clamp(1, MAX_CONCURRENT_BUDGET_READS)
}

/// The endpoint's answer: money as decimal dollars, like the headers.
#[derive(Serialize)]
struct MyBudget {
    #[serde(with = "time::serde::rfc3339")]
    as_of: OffsetDateTime,
    #[serde(flatten)]
    left: Left,
}

/// What is left, as `budgets` and `tightest`: this endpoint's fields, and
/// the pre-flight cost read's (`crate::proxy`), so both say it alike.
#[derive(Serialize)]
pub(crate) struct Left {
    budgets: Vec<Budget>,
    tightest: Tightest,
}

#[derive(Serialize)]
struct Budget {
    scope: &'static str,
    period: &'static str,
    limit_usd: Option<String>,
    remaining_usd: Option<String>,
    limit_tokens: Option<u64>,
    remaining_tokens: Option<u64>,
}

#[derive(Serialize)]
struct Tightest {
    usd: Option<TightestUsd>,
    tokens: Option<TightestTokens>,
}

#[derive(Serialize)]
struct TightestUsd {
    scope: &'static str,
    period: &'static str,
    remaining_usd: String,
}

#[derive(Serialize)]
struct TightestTokens {
    scope: &'static str,
    period: &'static str,
    remaining_tokens: u64,
}

impl Left {
    pub(crate) fn new(view: &BudgetView) -> Self {
        Self {
            budgets: view.budgets.iter().map(Budget::from).collect(),
            tightest: Tightest {
                usd: view.tightest_usd().map(|tightest| TightestUsd {
                    scope: tightest.scope.as_str(),
                    period: tightest.period.as_str(),
                    remaining_usd: tightest.remaining.to_string(),
                }),
                tokens: view.tightest_tokens().map(|tightest| TightestTokens {
                    scope: tightest.scope.as_str(),
                    period: tightest.period.as_str(),
                    remaining_tokens: tightest.remaining,
                }),
            },
        }
    }
}

impl MyBudget {
    fn new(as_of: OffsetDateTime, view: &BudgetView) -> Self {
        Self {
            as_of,
            left: Left::new(view),
        }
    }
}

impl From<&Remaining> for Budget {
    fn from(budget: &Remaining) -> Self {
        Self {
            scope: budget.scope.as_str(),
            period: budget.period.as_str(),
            limit_usd: budget.limit_micros.map(|micros| micros.to_string()),
            remaining_usd: budget.remaining_micros.map(|micros| micros.to_string()),
            limit_tokens: budget.limit_tokens,
            remaining_tokens: budget.remaining_tokens,
        }
    }
}

/// `GET /garmr/v1/budget`. Runs after [`crate::auth::require_identity`].
pub async fn my_budget(
    State(state): State<AppState>,
    Extension(identity): Extension<Arc<Identity>>,
) -> Response {
    let now = OffsetDateTime::now_utc();
    // From memory while the gate can (the resync's fresh copy, or
    // ephemeral mode): no database connection, so no read limit either.
    if let Some(read) = state.budget.remaining_in_memory(&identity, now.to_utc()) {
        return answer(read.map(|read| (OffsetDateTime::from(read.as_of), read.view)));
    }
    let Ok(_permit) = state.budget_reads.try_acquire() else {
        return GatewayError::BudgetUnavailable.into_response();
    };
    answer(
        state
            .budget
            .remaining(&identity, now.to_utc())
            .await
            .map(|view| (now, view)),
    )
}

fn answer(read: Result<(OffsetDateTime, BudgetView), AdmitError>) -> Response {
    match read {
        // Personal: no shared cache may keep it.
        Ok((as_of, view)) => (
            [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(MyBudget::new(as_of, &view)),
        )
            .into_response(),
        Err(error) => GatewayError::from(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_reads_take_at_most_a_quarter_of_the_pool() {
        assert_eq!(budget_reads_for(4), 1);
        assert_eq!(budget_reads_for(8), 2);
        assert_eq!(budget_reads_for(16), MAX_CONCURRENT_BUDGET_READS);
        assert_eq!(budget_reads_for(1000), MAX_CONCURRENT_BUDGET_READS);
        assert_eq!(budget_reads_for(0), 1);
    }
}
