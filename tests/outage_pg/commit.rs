//! A reservation whose `COMMIT` goes wrong at the relay: its answer late
//! or lost, or the `COMMIT` never delivered. Once the client can't tell
//! whether the hold committed, admission asks Postgres on another
//! connection; what nobody can confirm either way stays counted in memory
//! (over-count, never under).

use std::{sync::Arc, time::Duration};

use garmr::{
    admin::{self, BudgetLimit, BudgetTarget, NewBudget},
    budget::{Admission, AdmitError, BudgetGate},
    identity::Identity,
    money::Micros,
    period::Period,
    policy::{Enforcement, StoreUnavailable},
    record::UsageSink,
    request_id::RequestId,
};
use sqlx::PgPool;
use time::UtcDateTime;

use crate::{
    ALICE_KEY, Rig, Tenant, completed, conn, ctx, entries, org, org_spent, relay::AtCommit, usage,
    without_flags,
};

/// Later than the reservation timeout (250 ms), well within the wait for a
/// commit's answer.
const LATE: Duration = Duration::from_millis(600);
/// Later than the wait for a commit's answer (2 s).
const AFTER_THE_WAIT: Duration = Duration::from_secs(3);
/// Far longer than admission spends asking whether a commit went through
/// (1 s, once the 2 s commit wait is over), so a slow runner's late timers
/// still find Postgres silent. The tests never wait it out: the relay is
/// unplugged or dropped first.
const STALL: Duration = Duration::from_secs(10);
/// A team budget far below the org's, so `remaining` shows it.
const TEAM_BUDGET: i64 = 1_000_000_000;

/// What one request is estimated to cost, from a throwaway org's admission.
async fn one_estimate(pool: &PgPool) -> i64 {
    org(
        pool,
        "probe",
        "sk-garmr-probe",
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(pool, 8).await;
    let who = rig.identity("sk-garmr-probe");
    let held = rig
        .admit(&who, &RequestId::generate())
        .await
        .expect("admitted")
        .held
        .get();
    rig.finish().await;
    held
}

/// A strict org under `on_store_unavailable`, with a team budget of
/// [`TEAM_BUDGET`] (what `remaining` reports) under a far larger org cap.
async fn team_org(pool: &PgPool, on_store_unavailable: StoreUnavailable) -> Tenant {
    let acme = org(
        pool,
        "acme",
        ALICE_KEY,
        100 * TEAM_BUDGET,
        Enforcement::Strict,
        on_store_unavailable,
    )
    .await;
    let budget = NewBudget {
        org_id: acme.org,
        target: BudgetTarget::Team(acme.team),
        period: Period::Daily,
        limit: BudgetLimit::new(Some(Micros::new(TEAM_BUDGET)), None).expect("limit"),
        effective_from: None,
    };
    let mut conn = conn(pool).await;
    admin::create_budget(&mut conn, &ctx(), budget)
        .await
        .expect("team budget");
    acme
}

/// What the team has left, from memory: the relay is unplugged first, so
/// the gate can't read Postgres.
async fn left_in_memory(rig: &Rig, who: &Identity) -> Option<i64> {
    rig.relay.unplug();
    rig.gate
        .remaining(who, UtcDateTime::now())
        .await
        .expect("answered from memory")
        .tightest_usd()
        .map(|t| t.remaining.get())
}

/// The kinds of the org's ledger entries, in kind order.
async fn kinds(pool: &PgPool, acme: &Tenant) -> Vec<String> {
    without_flags(&entries(pool, acme.org).await)
        .into_iter()
        .map(|(kind, _, _)| kind)
        .collect()
}

/// Settles `admission` at a small usage and stops the rig.
async fn settle(rig: Rig, who: &Arc<Identity>, id: &RequestId, admission: Admission) {
    rig.sink
        .record(completed(who, id, admission, usage(10, 10)));
    rig.finish().await;
}

#[sqlx::test]
async fn a_commit_answered_after_the_reservation_timeout_is_admitted_not_left_holding(
    pool: PgPool,
) {
    // Arrange
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLate(LATE));

    // Act
    let id = RequestId::generate();
    let admitted = rig.admit(&who, &id).await;
    rig.relay.at_commit(AtCommit::Pass);
    let admission = admitted.expect("the hold committed, so the request is admitted");
    let held = admission.held.get();
    rig.sink
        .record(completed(&who, &id, admission, usage(10, 10)));
    rig.finish().await;

    // Assert: held once, then settled; nothing left standing.
    assert!(held > 0);
    assert_eq!(kinds(&pool, &acme).await, ["reserve", "settle"]);
    assert!(
        org_spent(&pool, acme.org).await.0 < held,
        "settled below the hold"
    );
}

#[sqlx::test]
async fn a_commit_answered_after_the_wait_is_found_committed_and_admitted(pool: PgPool) {
    // Arrange
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLate(AFTER_THE_WAIT));

    // Act
    let id = RequestId::generate();
    let admitted = rig.admit(&who, &id).await;
    rig.relay.at_commit(AtCommit::Pass);

    // Assert: asked on another connection, Postgres says it committed, so
    // the request goes ahead and settles; no hold is left standing.
    let admission = admitted.expect("found committed, so admitted");
    assert!(!admission.during_outage);
    settle(rig, &who, &id, admission).await;
    assert_eq!(kinds(&pool, &acme).await, ["reserve", "settle"]);
}

#[sqlx::test]
async fn a_commit_whose_answer_is_lost_is_found_committed_and_admitted(pool: PgPool) {
    // Arrange
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLost);

    // Act
    let id = RequestId::generate();
    let admitted = rig.admit(&who, &id).await;
    rig.relay.at_commit(AtCommit::Pass);

    // Assert: admitted through Postgres, not from memory as in an outage.
    let admission = admitted.expect("found committed, so admitted");
    assert!(
        !admission.during_outage,
        "the store answered on another connection: no outage"
    );
    settle(rig, &who, &id, admission).await;
    let entries = entries(&pool, acme.org).await;
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries.iter().all(|(_, _, _, flags)| flags.is_empty()));
}

#[sqlx::test]
async fn a_hold_whose_commit_outcome_stays_unknown_still_counts_in_memory(pool: PgPool) {
    // Arrange: room for one and a half estimates.
    let cost = one_estimate(&pool).await;
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        cost * 3 / 2,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLate(AFTER_THE_WAIT));
    rig.relay.then_stall(STALL);

    // Act: the commit's answer never comes in time, and nothing else
    // Postgres says gets through; then Postgres goes away and memory
    // judges the next request.
    let unknown = rig.admit(&who, &RequestId::generate()).await;
    rig.relay.at_commit(AtCommit::Pass);
    rig.relay.unplug();
    let next = rig.admit(&who, &RequestId::generate()).await;

    // Assert: the hold stands in Postgres, so memory counts it too and the
    // next request doesn't fit (over-count, never under).
    assert_eq!(unknown.err(), Some(AdmitError::StoreUnavailable));
    assert_eq!(
        org_spent(&pool, acme.org).await.0,
        cost,
        "Postgres holds it"
    );
    assert!(
        matches!(next, Err(AdmitError::Exhausted { .. })),
        "memory counts the hold whose commit outcome was unknown: {next:?}"
    );
}

#[sqlx::test]
async fn under_block_a_lost_commit_nobody_can_confirm_still_counts_in_memory(pool: PgPool) {
    // Arrange
    let acme = team_org(&pool, StoreUnavailable::Block).await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLost);
    rig.relay.then_stall(STALL);

    // Act
    let refused = rig.admit(&who, &RequestId::generate()).await;
    let left = left_in_memory(&rig, &who).await;

    // Assert: Postgres committed the hold; memory keeps counting it, though
    // the request was refused.
    let held = org_spent(&pool, acme.org).await.0;
    assert_eq!(refused.err(), Some(AdmitError::StoreUnavailable));
    assert!(held > 0, "Postgres holds it");
    assert_eq!(left, Some(TEAM_BUDGET - held));
}

#[sqlx::test]
async fn under_allow_a_lost_commit_nobody_can_confirm_is_admitted_from_memory_and_counted_once(
    pool: PgPool,
) {
    // Arrange: room for two and a half estimates.
    let cost = one_estimate(&pool).await;
    org(
        &pool,
        "acme",
        ALICE_KEY,
        cost * 5 / 2,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLost);
    rig.relay.then_stall(STALL);

    // Act
    let lost = rig.admit(&who, &RequestId::generate()).await;
    rig.relay.unplug();
    let second = rig.admit(&who, &RequestId::generate()).await;
    let third = rig.admit(&who, &RequestId::generate()).await;

    // Assert: the first is held in memory once, not twice.
    assert!(lost.expect("admitted from memory").during_outage);
    assert!(second.expect("one more fits").during_outage);
    assert!(
        matches!(third, Err(AdmitError::Exhausted { .. })),
        "{third:?}"
    );
}

#[sqlx::test]
async fn a_commit_that_never_reached_postgres_is_found_rolled_back_and_not_counted(pool: PgPool) {
    // Arrange
    let acme = team_org(&pool, StoreUnavailable::Block).await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::NeverSent);

    // Act
    let refused = rig.admit(&who, &RequestId::generate()).await;
    rig.relay.at_commit(AtCommit::Pass);
    let left = left_in_memory(&rig, &who).await;

    // Assert: Postgres rolled it back, so memory doesn't count it either.
    assert_eq!(refused.err(), Some(AdmitError::StoreUnavailable));
    assert_eq!(org_spent(&pool, acme.org).await, (0, 0));
    assert_eq!(entries(&pool, acme.org).await, []);
    assert_eq!(left, Some(TEAM_BUDGET));
}
