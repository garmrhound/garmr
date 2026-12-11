//! Strict's near zone (milestone 5a slice 3, part 2): a hard-cap admission
//! through Postgres counts every live budget claim on its counters beside
//! the counted spend (`counters + every live claim + estimate <= cap`), so
//! what gateways may admit from memory within their claims and what is
//! admitted through Postgres never pass the cap together.
//!
//! The claims are read inside the reservation's own transaction, after its
//! counters are locked, so a claim written while it waited for the lock
//! counts. A dead gateway's claims don't count, and the admission deletes
//! them.

use time::Date;

use super::*;

/// Every test heartbeat's window.
const LIVE_MS: i64 = 5_000;
/// The org's daily cap: $10.
const CAP: i64 = 10_000_000;

/// A gateway's heartbeat, `age` old on Postgres's clock.
async fn heartbeat(pool: &PgPool, age: Duration) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO gateway_heartbeats (gateway_id, started_at, last_seen, live_for_ms)
         VALUES ($1, now() - $2 * interval '1 millisecond', now() - $2 * interval '1 millisecond',
                 $3)",
    )
    .bind(id)
    .bind(i64::try_from(age.as_millis()).expect("small"))
    .bind(LIVE_MS)
    .execute(pool)
    .await
    .expect("heartbeat");
    id
}

/// `gateway`'s claim on `subject`'s daily counter for `day`.
async fn claim(
    pool: &PgPool,
    gateway: Uuid,
    (kind, subject): (&str, Uuid),
    day: Date,
    micros: Option<i64>,
    tokens: Option<i64>,
) {
    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period, period_start,
                                    claim_micros, claim_tokens)
         VALUES ($1, $2, $3, 'daily', $4, $5, $6)",
    )
    .bind(gateway)
    .bind(kind)
    .bind(subject)
    .bind(day)
    .bind(micros)
    .bind(tokens)
    .execute(pool)
    .await
    .expect("claim");
}

/// The org with a $10 daily hard cap, and what one request holds there
/// (measured by admitting one, so the counter starts at that hold).
struct Org {
    id: Uuid,
    gate: PgBudgetGate,
    who: Arc<Identity>,
    now: UtcDateTime,
    held: i64,
}

async fn org_with_one_hold(pool: &PgPool) -> Org {
    let mut conn = conn(pool).await;
    let id = tenant(&mut conn, "acme", ALICE_KEY).await.org;
    budget(pool, id, CAP).await;
    let gate = gate(pool).await;
    let who = identity(pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let first = admit_at(&gate, &who, &RequestId::generate(), now)
        .await
        .expect("the first request fits");
    Org {
        id,
        gate,
        who,
        now,
        held: first.held.get(),
    }
}

async fn stored_claims(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM budget_claims")
        .fetch_one(pool)
        .await
        .expect("count")
}

#[sqlx::test]
async fn a_live_claim_that_leaves_exactly_room_for_the_hold_admits(pool: PgPool) {
    // Arrange: counted H; a live claim of cap − 2H leaves exactly H.
    let org = org_with_one_hold(&pool).await;
    let other = heartbeat(&pool, Duration::ZERO).await;
    let room = CAP - 2 * org.held;
    claim(
        &pool,
        other,
        ("org", org.id),
        org.now.date(),
        Some(room),
        None,
    )
    .await;

    // Act
    let admitted = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;

    // Assert
    assert!(admitted.is_ok(), "{admitted:?}");
    assert_eq!(
        spent_on(&pool, &org.who, org.now).await.map(|(m, _)| m),
        Some(2 * org.held)
    );
}

#[sqlx::test]
async fn a_live_claim_one_micro_dollar_larger_refuses_and_holds_nothing(pool: PgPool) {
    // Arrange: counted H; a live claim of cap − 2H + 1.
    let org = org_with_one_hold(&pool).await;
    let other = heartbeat(&pool, Duration::ZERO).await;
    let room = CAP - 2 * org.held + 1;
    claim(
        &pool,
        other,
        ("org", org.id),
        org.now.date(),
        Some(room),
        None,
    )
    .await;

    // Act
    let refused = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;

    // Assert: the org's cap refuses, and the counter holds only the first.
    assert!(
        matches!(
            refused,
            Err(AdmitError::Exhausted {
                scope: BudgetScope::Org,
                period: Period::Daily
            })
        ),
        "{refused:?}"
    );
    assert_eq!(
        spent_on(&pool, &org.who, org.now).await.map(|(m, _)| m),
        Some(org.held)
    );
}

#[sqlx::test]
async fn a_dead_gateways_claim_does_not_count_and_the_admission_deletes_it(pool: PgPool) {
    // Arrange: a claim on the whole cap, from a gateway past its window.
    let org = org_with_one_hold(&pool).await;
    let dead = heartbeat(
        &pool,
        Duration::from_millis(u64::try_from(LIVE_MS).expect("ms") * 2),
    )
    .await;
    claim(
        &pool,
        dead,
        ("org", org.id),
        org.now.date(),
        Some(CAP),
        None,
    )
    .await;

    // Act
    let admitted = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;

    // Assert
    assert!(admitted.is_ok(), "{admitted:?}");
    assert_eq!(stored_claims(&pool).await, 0, "the dead claim is gone");
}

#[sqlx::test]
async fn claims_on_other_budgets_or_days_do_not_count(pool: PgPool) {
    // Arrange: claims on the whole cap, but on another org's counter and on
    // yesterday's.
    let org = org_with_one_hold(&pool).await;
    let other = heartbeat(&pool, Duration::ZERO).await;
    let today = org.now.date();
    claim(
        &pool,
        other,
        ("org", Uuid::new_v4()),
        today,
        Some(CAP),
        None,
    )
    .await;
    let yesterday = today.previous_day().expect("a day before");
    claim(&pool, other, ("org", org.id), yesterday, Some(CAP), None).await;

    // Act
    let admitted = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;

    // Assert: admitted, and live claims elsewhere are left alone.
    assert!(admitted.is_ok(), "{admitted:?}");
    assert_eq!(stored_claims(&pool).await, 2);
}

#[sqlx::test]
async fn a_live_claim_with_no_room_in_a_capped_measure_is_a_retryable_refusal(pool: PgPool) {
    // Arrange: a live claim written while dollars were uncapped (tokens
    // only): its exposure in dollars is unbounded until it is renewed.
    let org = org_with_one_hold(&pool).await;
    let other = heartbeat(&pool, Duration::ZERO).await;
    claim(&pool, other, ("org", org.id), org.now.date(), None, Some(1)).await;

    // Act
    let refused = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;

    // Assert: a 503 to retry, never a budget refusal, and nothing held.
    assert!(
        matches!(refused, Err(AdmitError::StoreUnavailable)),
        "{refused:?}"
    );
    assert_eq!(
        spent_on(&pool, &org.who, org.now).await.map(|(m, _)| m),
        Some(org.held)
    );
}

#[sqlx::test]
async fn loose_admission_ignores_claims(pool: PgPool) {
    // Arrange: a soft cap, and a live claim on all of it.
    let mut conn = conn(&pool).await;
    let id = tenant(&mut conn, "acme", ALICE_KEY).await.org;
    budget(&pool, id, CAP).await;
    loose(&pool, id).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let other = heartbeat(&pool, Duration::ZERO).await;
    claim(&pool, other, ("org", id), now.date(), Some(CAP), None).await;

    // Act
    let admitted = admit_at(&gate, &who, &RequestId::generate(), now).await;

    // Assert: claims bound strict's far zone only.
    assert!(admitted.is_ok(), "{admitted:?}");
}

#[sqlx::test]
async fn a_claim_committed_while_the_admission_waited_for_the_lock_counts(pool: PgPool) {
    // Arrange: another gateway's claim, written under the org counter's lock
    // the way `BudgetClaims::claim` writes it, and not yet committed.
    let org = org_with_one_hold(&pool).await;
    let other = heartbeat(&pool, Duration::ZERO).await;
    let mut claimer = pool.begin().await.expect("begin");
    sqlx::query(
        "SELECT 1 FROM spend_counters
         WHERE subject_kind = 'org' AND subject_id = $1 AND period = 'daily'
           AND period_start = $2
         FOR NO KEY UPDATE",
    )
    .bind(org.id)
    .bind(org.now.date())
    .execute(&mut *claimer)
    .await
    .expect("lock");
    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period, period_start,
                                    claim_micros)
         VALUES ($1, 'org', $2, 'daily', $3, $4)",
    )
    .bind(other)
    .bind(org.id)
    .bind(org.now.date())
    .bind(CAP - 2 * org.held + 1)
    .execute(&mut *claimer)
    .await
    .expect("claim");

    // Act: the admission waits on the lock; the claim commits meanwhile.
    let id = RequestId::generate();
    let admission = admit_at(&org.gate, &org.who, &id, org.now);
    let commit = async {
        // Commit only once the admission is waiting on the counter's lock.
        for _ in 0..500 {
            let waiting: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE NOT granted")
                    .fetch_one(&pool)
                    .await
                    .expect("locks");
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        claimer.commit().await.expect("commit");
    };
    let (refused, ()) = tokio::join!(admission, commit);

    // Assert
    assert!(
        matches!(refused, Err(AdmitError::Exhausted { .. })),
        "{refused:?}"
    );
}

#[sqlx::test]
async fn a_claim_unbounded_only_in_a_measure_the_budget_does_not_cap_counts_its_other_measure(
    pool: PgPool,
) {
    // Arrange: the budget caps dollars only; a live claim with no token
    // measure and a dollar claim leaving exactly room for the hold.
    let org = org_with_one_hold(&pool).await;
    let other = heartbeat(&pool, Duration::ZERO).await;
    let room = CAP - 2 * org.held;
    claim(
        &pool,
        other,
        ("org", org.id),
        org.now.date(),
        Some(room),
        None,
    )
    .await;

    // Act
    let first = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;
    let second = admit_at(&org.gate, &org.who, &RequestId::generate(), org.now).await;

    // Assert: no 503 for the uncapped measure; the dollar claim still binds.
    assert!(first.is_ok(), "{first:?}");
    assert!(
        matches!(second, Err(AdmitError::Exhausted { .. })),
        "{second:?}"
    );
}

#[sqlx::test]
async fn the_budget_headers_count_spend_and_holds_but_never_a_live_claim(pool: PgPool) {
    // Arrange: a team cap (the headers show team budgets, never the org's),
    // one request held on it, and another gateway's live claim of $3 on the
    // team's counter. A claim is room a gateway may spend, not spend.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    team_budget(&pool, t.org, t.team, CAP).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let first = admit_at(&gate, &who, &RequestId::generate(), now)
        .await
        .expect("the first request fits");
    let other = heartbeat(&pool, Duration::ZERO).await;
    claim(
        &pool,
        other,
        ("team", t.team),
        now.date(),
        Some(3_000_000),
        None,
    )
    .await;

    // Act: a second request fits beside the claim. Then a third gateway
    // claims all but one micro-dollar less than a third hold needs, so a
    // third request fits the counters alone but not with the claims.
    let second = admit_at(&gate, &who, &RequestId::generate(), now)
        .await
        .expect("the second request fits beside the claim");
    let held = first.held.get();
    let third_gateway = heartbeat(&pool, Duration::ZERO).await;
    claim(
        &pool,
        third_gateway,
        ("team", t.team),
        now.date(),
        Some(CAP - 3 * held - 3_000_000 + 1),
        None,
    )
    .await;
    let third = admit_at(&gate, &who, &RequestId::generate(), now).await;

    // Assert: the cap less both holds; the claim is not subtracted from
    // what the headers show, but it still judges the request.
    assert_eq!(second.held.get(), held, "the same request holds the same");
    assert_eq!(headers_left(&second), CAP - 2 * held);
    assert!(
        matches!(third, Err(AdmitError::Exhausted { .. })),
        "the claims still refuse: {third:?}"
    );
}
