//! A model priced at `"0"` under a positive hard cap: it never uses up the
//! cap, but once other spending has reached the cap it is refused like any
//! other request (`store::check`'s "reached" rule).

use std::time::Duration;

use garmr::{
    budget::{Admission, AdmitError, AdmitFacts, AdmitRequest, BudgetGate, BudgetScope},
    identity::Identity,
    period::Period,
    provider::openai::ChatFacts,
    record::{UsageRecord, UsageSink},
    request_id::RequestId,
    store::{PgBudgetGate, PgStore, ledger},
    usage::{OpenAiUsage, Usage, UsageDetail},
};
use sqlx::PgPool;
use time::UtcDateTime;

use super::{
    ALICE_KEY, budget, completed, conn, detail::OLLAMA, detail::ollama_gate, fresh_outage,
    identity, spent_on, tenant,
};

const DOLLAR: i64 = 1_000_000;
const CAP_REACHED: i64 = 1_050_000;

async fn admit(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
    model: &str,
    at: UtcDateTime,
) -> Result<Admission, AdmitError> {
    let body = format!(r#"{{"model":"{model}","max_tokens":100,"messages":[]}}"#);
    let facts = ChatFacts::parse(body.as_bytes()).expect("facts");
    gate.admit(AdmitRequest {
        forwarded: false,
        alternates: &[],
        request_id: id,
        identity: who,
        provider: OLLAMA,
        facts: &AdmitFacts::from(facts),
        body_len: body.len(),
        started_at: at,
    })
    .await
}

fn chat_usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        detail: UsageDetail::OpenAi(OpenAiUsage::ZERO),
        ..Usage::OPENAI_ZERO
    }
}

/// Settles `admission` for `model` with `usage` through the real sink and
/// writer.
async fn settle(
    pool: &PgPool,
    who: &std::sync::Arc<Identity>,
    id: &RequestId,
    model: &str,
    admission: Admission,
    usage: Usage,
) {
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());
    sink.record(UsageRecord {
        provider: Some(OLLAMA.into()),
        model: Some(model.into()),
        alias: None,
        response_model: Some(model.into()),
        ..completed(who, id, admission, usage)
    });
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;
}

async fn settled_amount(pool: &PgPool, id: &RequestId) -> i64 {
    sqlx::query_scalar(
        "SELECT amount_micros FROM ledger_entries WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await
    .expect("settle row")
}

#[sqlx::test]
async fn a_free_model_is_admitted_under_a_positive_cap_and_settles_at_zero(pool: PgPool) {
    // Arrange: a $1 strict daily cap on the org.
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(&pool, acme.org, DOLLAR).await;
    let gate = ollama_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();

    // Act
    let admission = admit(&gate, &who, &id, "llama", now)
        .await
        .expect("a $0 model fits under a $1 cap");
    let held = admission.held;
    settle(&pool, &who, &id, "llama", admission, chat_usage(40, 12)).await;

    // Assert
    assert_eq!(held.get(), 0, "a $0 model holds no dollars");
    assert_eq!(settled_amount(&pool, &id).await, 0);
    let (micros, _tokens) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, 0, "the dollar counter never moved");
}

#[sqlx::test]
async fn a_free_model_is_refused_once_the_cap_is_reached(pool: PgPool) {
    // Arrange: a $1.05 strict daily cap on the org, reached exactly by
    // `big` ($15 per million output tokens: 70,000 of them cost $1.05), so
    // only the "reached" rule, not the charge, can refuse what follows.
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(&pool, acme.org, CAP_REACHED).await;
    let gate = ollama_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let spend = RequestId::generate();
    let admission = admit(&gate, &who, &spend, "big", now)
        .await
        .expect("big fits before anything is spent");
    settle(&pool, &who, &spend, "big", admission, chat_usage(0, 70_000)).await;
    let (micros, _tokens) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, CAP_REACHED, "the cap is reached exactly");

    // Act
    let refused = admit(&gate, &who, &RequestId::generate(), "llama", now).await;

    // Assert
    assert!(
        matches!(
            refused,
            Err(AdmitError::Exhausted {
                scope: BudgetScope::Org,
                period: Period::Daily,
            })
        ),
        "a reached cap refuses even a $0 model: {refused:?}"
    );
}
