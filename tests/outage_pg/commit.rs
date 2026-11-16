//! A reservation whose `COMMIT` is answered late: Postgres commits at once,
//! but its answer is held back by the relay, as a starved runner or a slow
//! disk would hold it.

use std::time::Duration;

use garmr::{
    budget::AdmitError,
    policy::{Enforcement, StoreUnavailable},
    record::UsageSink,
    request_id::RequestId,
};
use sqlx::PgPool;

use crate::{ALICE_KEY, Rig, completed, entries, org, org_spent, usage, without_flags};

/// Later than the reservation timeout (250 ms), well within the wait for a
/// commit's answer.
const LATE: Duration = Duration::from_millis(600);
/// Later than the wait for a commit's answer: its outcome stays unknown.
const NEVER_IN_TIME: Duration = Duration::from_secs(3);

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
    rig.relay.delay_commit_replies(LATE);

    // Act
    let id = RequestId::generate();
    let admitted = rig.admit(&who, &id).await;
    rig.relay.delay_commit_replies(Duration::ZERO);
    let admission = admitted.expect("the hold committed, so the request is admitted");
    let held = admission.held.get();
    rig.sink
        .record(completed(&who, &id, admission, usage(10, 10)));
    rig.finish().await;

    // Assert: held once, then settled; nothing left standing.
    assert!(held > 0);
    let kinds: Vec<String> = without_flags(&entries(&pool, acme.org).await)
        .into_iter()
        .map(|(kind, _, _)| kind)
        .collect();
    assert_eq!(kinds, ["reserve", "settle"]);
    assert!(
        org_spent(&pool, acme.org).await.0 < held,
        "settled below the hold"
    );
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
    rig.relay.delay_commit_replies(NEVER_IN_TIME);

    // Act: the commit's answer never comes in time; then Postgres goes away
    // and memory judges the next request.
    let unknown = rig.admit(&who, &RequestId::generate()).await;
    rig.relay.delay_commit_replies(Duration::ZERO);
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
