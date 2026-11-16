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

use crate::outage_pg::{
    ALICE_KEY, GATE_TIMING, RECOVERY, RESERVE_TIMEOUT, Rig, Tenant, completed, conn, ctx, entries,
    org, org_spent, relay::AtCommit, usage, within, without_flags,
};

/// The rig's wait for a commit's answer (1 s) and the lookup after it
/// (1 s): the faults below are timed from them.
const COMMIT_WAIT: Duration = GATE_TIMING.commit_wait;
const RESOLVE_WAIT: Duration = GATE_TIMING.resolve_wait;
/// Later than the reservation timeout, well within the wait for a
/// commit's answer.
const LATE: Duration = Duration::from_millis(600);
/// Later than the wait for a commit's answer.
const AFTER_THE_WAIT: Duration = COMMIT_WAIT.saturating_add(Duration::from_millis(500));
/// Far longer than admission spends asking whether a commit went through
/// (once the commit wait is over), so a slow runner's late timers still
/// find Postgres silent. The tests never wait it out: the relay is
/// unplugged or dropped first.
const STALL: Duration = Duration::from_secs(10);
/// A team budget far below the org's, so `remaining` shows it.
const TEAM_BUDGET: i64 = 1_000_000_000;
/// Later than the wait for a commit's answer, and well before the end of
/// the lookup that follows it: half a second from each, so a late timer on
/// a loaded runner still lands inside the window.
const SENT_LATE: Duration = COMMIT_WAIT.saturating_add(Duration::from_millis(500));
/// When another caller starts waiting for the gateway's pool: once the
/// reservation has its connection, well before its commit wait ends.
const QUEUED_AFTER: Duration = Duration::from_millis(500);
/// How long that caller keeps the connection it is given: past the
/// lookup's wait.
const KEPT_PAST_THE_LOOKUP: Duration = RESOLVE_WAIT.saturating_add(Duration::from_millis(500));
/// Longer than Postgres lets a reservation sit idle in its transaction
/// once the gateway has stopped waiting for its commit (the commit wait,
/// the lookup, then 500 ms: 2.5 s), counted from the gateway giving up.
const UNLOCKED_WITHIN: Duration = Duration::from_secs(3);

// The order the tests rely on, checked when they compile.
const _: () = {
    assert!(LATE.as_millis() > RESERVE_TIMEOUT.as_millis());
    assert!(LATE.as_millis() < COMMIT_WAIT.as_millis());
    assert!(SENT_LATE.as_millis() > COMMIT_WAIT.as_millis());
    assert!(SENT_LATE.as_millis() < COMMIT_WAIT.as_millis() + RESOLVE_WAIT.as_millis());
    assert!(QUEUED_AFTER.as_millis() < COMMIT_WAIT.as_millis());
    assert!(KEPT_PAST_THE_LOOKUP.as_millis() > RESOLVE_WAIT.as_millis());
    assert!(STALL.as_millis() > 4 * (COMMIT_WAIT.as_millis() + RESOLVE_WAIT.as_millis()));
};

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

/// Lifts every fault: open connections are cut (answers the stall holds
/// back go with them), then commits pass and nothing stalls. The relay
/// stays unplugged until [`Rig::recover`].
fn calm(rig: &Rig) {
    rig.relay.unplug();
    rig.relay.at_commit(AtCommit::Pass);
    rig.relay.then_stall(Duration::ZERO);
}

/// How a replay ended: what the team has left in memory, and the org's
/// (micros, tokens) in Postgres.
struct Ended {
    left_in_memory: Option<i64>,
    spent: (i64, i64),
}

/// Settles `admission` (admitted during the outage) at a small usage,
/// waits until the settle is written and its outage slot given back,
/// reads what memory counts, then stops the rig.
async fn settle_and_stop(
    rig: Rig,
    pool: &PgPool,
    acme: &Tenant,
    who: &Arc<Identity>,
    id: &RequestId,
    admission: Admission,
) -> Ended {
    rig.sink
        .record(completed(who, id, admission, usage(10, 10)));
    // The writer gives the slot back after it moves the in-memory counters,
    // which it does just after the settle commits.
    let outage = Arc::clone(&rig.outage);
    let settled = within(RECOVERY, || {
        let outage = Arc::clone(&outage);
        async move {
            outage.kept_slots() == 0 && kinds(pool, acme).await.iter().any(|kind| kind == "settle")
        }
    })
    .await;
    assert!(
        settled.is_some(),
        "settled, and its slot given back, within {RECOVERY:?}"
    );
    let left_in_memory = left_in_memory(&rig, who).await;
    rig.recover().await;
    rig.finish().await;
    Ended {
        left_in_memory,
        spent: org_spent(pool, acme.org).await,
    }
}

/// The org's one entry of `kind`: (amount, tokens, flags).
async fn the_entry(pool: &PgPool, acme: &Tenant, kind: &str) -> (i64, i64, Vec<String>) {
    let found: Vec<_> = entries(pool, acme.org)
        .await
        .into_iter()
        .filter(|(k, _, _, _)| k == kind)
        .map(|(_, amount, tokens, flags)| (amount, tokens, flags))
        .collect();
    assert_eq!(found.len(), 1, "one {kind}: {found:?}");
    found.into_iter().next().expect("one entry")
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

#[sqlx::test]
async fn a_hold_that_committed_with_its_answer_lost_is_not_held_twice_by_its_replay(pool: PgPool) {
    // Arrange: the commit goes through, its answer is lost, and nothing
    // else Postgres says gets through: admitted from memory, its hold
    // buffered under the same request ID.
    let acme = team_org(&pool, StoreUnavailable::Allow).await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::AnswerLost);
    rig.relay.then_stall(STALL);
    let id = RequestId::generate();
    let admission = rig.admit(&who, &id).await.expect("admitted from memory");

    // Act: Postgres is back, the hold is replayed, and the request settles.
    calm(&rig);
    rig.recover().await;
    let ended = settle_and_stop(rig, &pool, &acme, &who, &id, admission.clone()).await;

    // Assert: one reserve, the one that committed (unflagged): the replay
    // added nothing. Postgres and memory both count the settled amount.
    assert!(admission.during_outage);
    assert_eq!(kinds(&pool, &acme).await, ["reserve", "settle"]);
    let (_, _, reserve_flags) = the_entry(&pool, &acme, "reserve").await;
    assert!(reserve_flags.is_empty(), "{reserve_flags:?}");
    let (amount, tokens, _) = the_entry(&pool, &acme, "settle").await;
    assert_eq!(ended.spent, (amount, tokens), "held once, then settled");
    assert_eq!(ended.left_in_memory, Some(TEAM_BUDGET - amount));
}

#[sqlx::test]
async fn a_hold_whose_commit_never_reached_postgres_is_written_once_by_its_replay(pool: PgPool) {
    // Arrange: the connection is cut before the commit, so Postgres rolls
    // back, but nobody can say so: admitted from memory, its hold buffered.
    let acme = team_org(&pool, StoreUnavailable::Allow).await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::NeverSent);
    rig.relay.then_stall(STALL);
    let id = RequestId::generate();
    let admission = rig.admit(&who, &id).await.expect("admitted from memory");

    // Act
    let before = entries(&pool, acme.org).await;
    calm(&rig);
    rig.recover().await;
    let ended = settle_and_stop(rig, &pool, &acme, &who, &id, admission.clone()).await;

    // Assert: the replay wrote the hold Postgres lacked, once; Postgres
    // and memory both count the settled amount.
    assert!(admission.during_outage);
    assert_eq!(before, [], "rolled back");
    assert_eq!(kinds(&pool, &acme).await, ["reserve", "settle"]);
    let (_, _, reserve_flags) = the_entry(&pool, &acme, "reserve").await;
    assert_eq!(reserve_flags, ["during_outage"], "written by the replay");
    let (amount, tokens, _) = the_entry(&pool, &acme, "settle").await;
    assert_eq!(ended.spent, (amount, tokens), "held once, then settled");
    assert_eq!(ended.left_in_memory, Some(TEAM_BUDGET - amount));
}

#[sqlx::test]
async fn a_commit_still_in_progress_when_asked_about_is_asked_again_until_it_commits(pool: PgPool) {
    // Arrange
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Block,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::SentLate(SENT_LATE));

    // Act: when the wait for the answer ends, the commit hasn't reached
    // Postgres; it does while admission asks.
    let id = RequestId::generate();
    let admitted = rig.admit(&who, &id).await;
    rig.relay.at_commit(AtCommit::Pass);

    // Assert
    let admission = admitted.expect("asked again until it committed, so admitted");
    assert!(!admission.during_outage);
    settle(rig, &who, &id, admission).await;
    assert_eq!(kinds(&pool, &acme).await, ["reserve", "settle"]);
}

#[sqlx::test]
async fn a_commit_that_times_out_and_rolls_back_is_undone_in_memory(pool: PgPool) {
    // Arrange
    let acme = team_org(&pool, StoreUnavailable::Block).await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::Swallowed);

    // Act: no answer within the wait; the gateway closes the connection,
    // so Postgres rolls the transaction back.
    let refused = rig.admit(&who, &RequestId::generate()).await;
    rig.relay.at_commit(AtCommit::Pass);
    let left = left_in_memory(&rig, &who).await;

    // Assert: a retryable 503, and the hold counted nowhere.
    assert_eq!(refused.err(), Some(AdmitError::StoreUnavailable));
    assert_eq!(org_spent(&pool, acme.org).await, (0, 0));
    assert_eq!(entries(&pool, acme.org).await, []);
    assert_eq!(left, Some(TEAM_BUDGET));
}

#[sqlx::test]
async fn a_commit_is_asked_about_without_queueing_behind_admissions_waiting_for_the_pool(
    pool: PgPool,
) {
    // Arrange: a pool of two connections, one taken throughout.
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Block,
    )
    .await;
    let rig = Rig::start_with(&pool, 64, 2, Duration::from_secs(10)).await;
    let who = rig.identity(ALICE_KEY);
    let taken = rig.pool.acquire().await.expect("a connection");
    rig.relay.at_commit(AtCommit::AnswerLate(AFTER_THE_WAIT));

    // Act: while the commit waits for its answer, another caller queues
    // for the pool; the reservation's connection goes to it, past the
    // lookup's wait.
    let id = RequestId::generate();
    let queued = async {
        tokio::time::sleep(QUEUED_AFTER).await;
        let conn = rig.pool.acquire().await.expect("served in turn");
        tokio::time::sleep(KEPT_PAST_THE_LOOKUP).await;
        drop(conn);
    };
    let (admitted, ()) = tokio::join!(rig.admit(&who, &id), queued);
    rig.relay.at_commit(AtCommit::Pass);
    drop(taken);

    // Assert: asked without waiting for that pool, Postgres says it
    // committed.
    let admission = admitted.expect("found committed, so admitted");
    settle(rig, &who, &id, admission).await;
    assert_eq!(kinds(&pool, &acme).await, ["reserve", "settle"]);
}

#[sqlx::test]
async fn a_reservation_whose_commit_never_arrives_lets_go_of_its_counters(pool: PgPool) {
    // Arrange
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Block,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.at_commit(AtCommit::BlackHoled);

    // Act: the commit never arrives and Postgres never hears the gateway
    // close the connection, so the session sits idle in its transaction,
    // holding the counters' locks.
    let refused = rig.admit(&who, &RequestId::generate()).await;
    rig.relay.at_commit(AtCommit::Pass);
    let (rig_ref, who_ref) = (&rig, &who);
    let unlocked = within(UNLOCKED_WITHIN, || async move {
        rig_ref.admit(who_ref, &RequestId::generate()).await.is_ok()
    })
    .await;

    // Assert: Postgres ends that session and rolls it back, so a later
    // reservation on the same counters goes through.
    assert_eq!(refused.err(), Some(AdmitError::StoreUnavailable));
    assert!(unlocked.is_some(), "the counters stayed locked");
    assert_eq!(kinds(&pool, &acme).await, ["reserve"], "only the later one");
    rig.finish().await;
}
