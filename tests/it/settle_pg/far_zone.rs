//! Settling a request admitted from memory in strict's far zone (milestone
//! 5a slice 3, part 3b-i): Postgres held nothing for it, so its `reserve`
//! is written with its `settle` (the amount held in memory, flagged
//! `far_zone`), the counters move by the final amount, and its hold
//! leaves the gateway's memory only once that has committed.
//!
//! Admission doesn't take the far zone yet (part 3b-ii), so these tests
//! mark a ticket the gate issued as a far-zone one, and hold it in a
//! `FarZone` themselves.

use garmr::{
    budget::BudgetScope,
    store::{
        BudgetKey, Claim, ClaimOutcome, FAR_ZONE_FLAG, Failpoint, Failpoints, FarZone, Held,
        WriterTiming, ledger_with_failpoints,
    },
};

use super::*;

/// What one ticket holds: room for a few in the claim below.
fn far_claim() -> Claim {
    Claim {
        micros: Some(1_000_000_000),
        tokens: None,
        #[cfg(feature = "mcp")]
        tool_calls: None,
        open: true,
    }
}

/// `who`'s daily member budget, the one the far zone holds under here.
pub(super) fn member_key(who: &Identity, at: UtcDateTime) -> BudgetKey {
    BudgetKey {
        scope: BudgetScope::Developer,
        subject: who.membership_id,
        period: Period::Daily,
        start: at.date(),
    }
}

/// An open far zone with a claim on `key`.
pub(super) fn claimed_zone(key: BudgetKey) -> Arc<FarZone> {
    let zone = Arc::new(FarZone::new());
    zone.unfence();
    let renewal = zone
        .begin_renewal(key, std::time::Instant::now(), Duration::from_secs(1))
        .expect("a claim is due");
    assert!(zone.finish_renewal(renewal, ClaimOutcome::Written(far_claim())));
    zone
}

/// `admission`, as if admitted from memory under `zone`'s claim on `key`
/// for request `id`.
pub(super) fn far(
    zone: &FarZone,
    key: BudgetKey,
    id: &RequestId,
    admission: &Admission,
) -> Admission {
    let amount = Held {
        micros: admission.held.get(),
        tokens: i64::try_from(admission.held_tokens).expect("tokens"),
        #[cfg(feature = "mcp")]
        tool_calls: i64::try_from(admission.held_tool_calls).expect("tool_calls"),
    };
    assert!(zone.admit_request(id.as_str(), &[key], amount));
    Admission {
        far_zone: true,
        ..admission.clone()
    }
}

/// A strict ticket from the gate, whose own hold in Postgres the tests
/// leave in place: `(ticket, what it holds on the counter)`.
async fn ticket(pool: &PgPool, who: &Identity, at: UtcDateTime) -> (Admission, i64) {
    let gate = gate(pool).await;
    let admission = admit_at(&gate, who, &RequestId::generate(), at)
        .await
        .expect("admitted");
    let held = admission.held.get();
    (admission, held)
}

pub(super) async fn reserve_of(pool: &PgPool, id: &RequestId) -> (i64, i64, String, Vec<String>) {
    sqlx::query_as(
        "SELECT amount_micros, tokens, enforcement, flags FROM ledger_entries
         WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await
    .expect("reserve")
}

#[sqlx::test]
async fn a_far_zone_settlement_writes_its_reserve_and_counts_the_final_amount(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (base, base_held) = ticket(&pool, &who, now).await;
    let key = member_key(&who, now);
    let zone = claimed_zone(key);
    let id = RequestId::generate();
    let admission = far(&zone, key, &id, &base);
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let outage = fresh_outage();
    outage
        .attach_far_zone(Arc::clone(&zone))
        .expect("one far zone");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, outage);

    // Act
    sink.record(completed(&who, &id, admission.clone(), used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let (micros, tokens) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(
        micros,
        base_held + cost,
        "moved by the final amount, not final − held"
    );
    assert_eq!(
        tokens,
        i64::try_from(base.held_tokens).expect("tokens") + 52
    );
    assert_eq!(
        reserve_of(&pool, &id).await,
        (
            admission.held.get(),
            i64::try_from(admission.held_tokens).expect("tokens"),
            "strict".into(),
            vec![FAR_ZONE_FLAG.to_owned()],
        )
    );
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, 1);
    assert_eq!(zone.held(key), Held::default(), "the hold left memory");
}

#[sqlx::test]
async fn far_zone_settlements_queued_together_write_their_reserves_and_counts(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (base, base_held) = ticket(&pool, &who, now).await;
    let key = member_key(&who, now);
    let zone = claimed_zone(key);
    let tickets: Vec<(RequestId, Admission)> = (0..BATCHED)
        .map(|_| {
            let id = RequestId::generate();
            let admission = far(&zone, key, &id, &base);
            (id, admission)
        })
        .collect();
    let cost = actual(&base, &usage(40, 12));
    let outage = fresh_outage();
    outage
        .attach_far_zone(Arc::clone(&zone))
        .expect("one far zone");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, outage);
    let held = hold_counters(&pool, &who).await;

    // Act
    for (id, admission) in tickets {
        sink.record(completed(&who, &id, admission, usage(40, 12)));
    }
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let far_reserves = "SELECT count(*) FROM ledger_entries
                        WHERE kind = 'reserve' AND 'far_zone' = ANY (flags)
                          AND enforcement = 'strict' AND amount_micros > 0";
    assert_eq!(count(&pool, far_reserves).await, BATCHED as i64);
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, base_held + cost * BATCHED as i64);
    let transactions = count(
        &pool,
        "SELECT count(DISTINCT at) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await;
    assert!(
        transactions < BATCHED as i64 / 2,
        "{transactions} transactions: written in batches"
    );
    assert_eq!(zone.held(key), Held::default());
}

#[sqlx::test]
async fn a_far_zone_settlement_replayed_after_a_lost_commit_counts_once(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (base, base_held) = ticket(&pool, &who, now).await;
    let key = member_key(&who, now);
    let zone = claimed_zone(key);
    let id = RequestId::generate();
    let admission = far(&zone, key, &id, &base);
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let outage = fresh_outage();
    outage
        .attach_far_zone(Arc::clone(&zone))
        .expect("one far zone");
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        16,
        outage,
        WriterTiming {
            write_timeout: Duration::from_millis(500),
            probe_every: Duration::from_millis(50),
        },
        Failpoints::once(&[Failpoint::SettleCommitAnswerLost]),
    );

    // Act
    sink.record(completed(&who, &id, admission, used));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while zone.held(key) != Held::default() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the hold never left memory"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, base_held + cost, "counted once");
    let reserves = "SELECT count(*) FROM ledger_entries WHERE 'far_zone' = ANY (flags)";
    assert_eq!(count(&pool, reserves).await, 1);
}

#[sqlx::test]
async fn a_lost_far_zone_settlement_keeps_its_hold_in_memory(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (base, _) = ticket(&pool, &who, now).await;
    let key = member_key(&who, now);
    let zone = claimed_zone(key);
    let id = RequestId::generate();
    let admission = far(&zone, key, &id, &base);
    let outage = fresh_outage();
    outage
        .attach_far_zone(Arc::clone(&zone))
        .expect("one far zone");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, outage);
    writer.finish(Duration::from_secs(5)).await;

    // Act: the writer is gone, so the settlement is lost.
    sink.record(completed(&who, &id, admission.clone(), usage(40, 12)));

    // Assert
    assert_eq!(
        zone.held(key).micros,
        admission.held.get(),
        "Postgres never counted it, so its room stays out of the next claim"
    );
}

#[sqlx::test]
async fn far_zone_holds_buffered_by_a_failed_batch_leave_memory_once_replayed(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (base, base_held) = ticket(&pool, &who, now).await;
    let key = member_key(&who, now);
    let zone = claimed_zone(key);
    let tickets: Vec<(RequestId, Admission)> = (0..4)
        .map(|_| {
            let id = RequestId::generate();
            let admission = far(&zone, key, &id, &base);
            (id, admission)
        })
        .collect();
    let cost = actual(&base, &usage(40, 12));
    let outage = fresh_outage();
    outage
        .attach_far_zone(Arc::clone(&zone))
        .expect("one far zone");
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        16,
        outage,
        WriterTiming {
            write_timeout: Duration::from_millis(500),
            probe_every: Duration::from_millis(50),
        },
        Failpoints::once(&[Failpoint::BatchCommitUnsent]),
    );
    let held = hold_counters(&pool, &who).await;

    // Act: the batch's connection dies, so it is buffered and replayed.
    for (id, admission) in tickets {
        sink.record(completed(&who, &id, admission, usage(40, 12)));
    }
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while zone.held(key) != Held::default() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the holds never left memory"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, base_held + cost * 4, "each counted once");
}
