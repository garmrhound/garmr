//! The pre-flight cost read's gate side (milestone 5a slice 4, part D):
//! `BudgetGate::preview` plans what admission would hold and judges it
//! against the spend, holding and writing nothing, under the budget
//! endpoint's database read limit. Its outage path is in `outage_pg`.

use tokio::sync::Semaphore;

use super::*;
use garmr::budget::Preview;

async fn preview(
    gate: &dyn BudgetGate,
    who: &Identity,
    reads: &Semaphore,
) -> Result<Preview, AdmitError> {
    let facts = AdmitFacts::from(RequestFacts::parse(body().as_bytes()).expect("facts"));
    gate.preview(
        AdmitRequest {
            forwarded: false,
            alternates: &[],
            request_id: &RequestId::generate(),
            identity: who,
            provider: garmr::provider::ANTHROPIC,
            facts: &facts,
            body_len: body().len(),
            started_at: UtcDateTime::now(),
        },
        reads,
    )
    .await
}

#[sqlx::test]
async fn a_preview_holds_what_admission_then_holds_and_writes_nothing(pool: PgPool) {
    // Arrange: a strict daily member budget with room for several requests.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, tokens) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(cost * 10),
        None,
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let reads = Semaphore::new(1);

    // Act
    let previewed = preview(&gate, &who, &reads).await.expect("previewed");
    let written_by_preview = count(&pool, "SELECT count(*) FROM ledger_entries").await;
    let spent_after_preview = spent_today(&pool, &who).await;
    let admitted = admit(&gate, &who).await.expect("admitted");

    // Assert: nothing held or written, and the same plan as admission's.
    assert_eq!(previewed.refused, None);
    assert_eq!(written_by_preview, 0);
    assert_eq!(spent_after_preview.map_or(0, |(micros, _)| micros), 0);
    let shown = previewed.admission;
    assert_eq!(shown.enforcement, Enforcement::Strict);
    assert_eq!(shown.held.get(), cost);
    assert_eq!(i64::try_from(shown.held_tokens).unwrap(), tokens);
    assert_eq!(shown.estimate, admitted.estimate);
    assert_eq!(shown.estimated_cost, admitted.estimated_cost);
    assert_eq!(shown.held, admitted.held);
    assert_eq!(shown.held_tokens, admitted.held_tokens);
    assert_eq!(shown.view, admitted.view);
    assert_eq!(
        reads.available_permits(),
        1,
        "the read permit is given back"
    );
}

#[sqlx::test]
async fn a_preview_that_would_not_fit_is_refused_with_its_estimate(pool: PgPool) {
    // Arrange: a micro-dollar short of one request.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(cost - 1),
        None,
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let previewed = preview(&gate, &who, &Semaphore::new(1))
        .await
        .expect("previewed");

    // Assert: refused as admission would refuse, the estimate still shown,
    // and no budget shown (a refusal's headers show none).
    assert_eq!(
        previewed.refused,
        Some(AdmitError::Exhausted {
            scope: BudgetScope::Developer,
            period: Period::Daily,
        })
    );
    assert_eq!(previewed.admission.held.get(), cost);
    assert!(previewed.admission.view.budgets.is_empty());
    assert_eq!(admit(&gate, &who).await.err(), previewed.refused);
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
}

#[sqlx::test]
async fn a_preview_that_must_read_postgres_with_no_read_free_is_a_retryable_503(pool: PgPool) {
    // Arrange: a budget to read, and every read permit taken.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(cost * 10),
        None,
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let previewed = preview(&gate, &who, &Semaphore::new(0)).await;

    // Assert
    assert_eq!(previewed.err(), Some(AdmitError::StoreUnavailable));
}
