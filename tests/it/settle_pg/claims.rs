//! Budget claims (milestone 5a slice 3, part 1): the locked rule that sizes,
//! renews and shrinks a gateway's claim on a hard-cap budget. Admission does
//! not use claims yet; these tests hold the rule the far zone will rest on:
//! counted spend plus every live claim never passes the cap.

use garmr::{
    budget::rules::Limit,
    store::{BudgetClaims, BudgetKey, Claim, Held, SpendResync},
};
use time::macros::date;
use uuid::Uuid;

use super::*;

/// Every test heartbeat's window.
const LIVE_MS: i64 = 5_000;
/// $100.
const CAP: i64 = 100_000_000;

fn key(subject: Uuid) -> BudgetKey {
    BudgetKey {
        scope: BudgetScope::Org,
        subject,
        period: Period::Daily,
        start: date!(2026 - 12 - 02),
    }
}

fn dollars(micros: i64) -> Limit {
    Limit {
        scope: BudgetScope::Org,
        period: Period::Daily,
        micros: Some(Micros::new(micros)),
        tokens: None,
        #[cfg(feature = "mcp")]
        tool_calls: None,
    }
}

/// A gateway with a heartbeat `age` old on Postgres's clock.
async fn gateway(pool: &PgPool, age: Duration) -> BudgetClaims {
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
    BudgetClaims::new(&PgStore::from_pool(pool.clone()), id)
}

async fn spend(pool: &PgPool, key: BudgetKey, micros: i64) {
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start, spent_micros)
         VALUES ('org', $1, 'daily', $2, $3)",
    )
    .bind(key.subject)
    .bind(key.start)
    .bind(micros)
    .execute(pool)
    .await
    .expect("counter");
}

/// Counted spend plus every stored claim on `key`, live or not.
async fn committed(pool: &PgPool, key: BudgetKey) -> i64 {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT spent_micros FROM spend_counters
                          WHERE subject_id = $1 AND period = 'daily' AND period_start = $2), 0)
              + coalesce((SELECT sum(claim_micros) FROM budget_claims
                          WHERE subject_id = $1 AND period = 'daily' AND period_start = $2), 0)::bigint",
    )
    .bind(key.subject)
    .bind(key.start)
    .fetch_one(pool)
    .await
    .expect("read")
}

async fn stored_claims(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM budget_claims")
        .fetch_one(pool)
        .await
        .expect("count")
}

#[sqlx::test]
async fn a_first_claim_far_from_the_cap_is_half_the_headroom_over_the_live_gateways(pool: PgPool) {
    // Arrange: one live gateway (N = 1 + 1), nothing spent.
    let claims = gateway(&pool, Duration::ZERO).await;
    let budget = key(Uuid::new_v4());

    // Act
    let claim = claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Assert: $100 / (2 × 2), written, with room.
    assert_eq!(
        claim,
        Claim {
            micros: Some(CAP / 4),
            tokens: None,
            #[cfg(feature = "mcp")]
            tool_calls: None,
            open: true,
        }
    );
    assert_eq!(committed(&pool, budget).await, CAP / 4);
}

#[sqlx::test]
async fn a_claim_counts_every_other_live_claim_and_the_counter(pool: PgPool) {
    // Arrange: $40 spent; gateway A claims first.
    let budget = key(Uuid::new_v4());
    spend(&pool, budget, 40_000_000).await;
    let a = gateway(&pool, Duration::ZERO).await;
    let b = gateway(&pool, Duration::ZERO).await;
    let first = a
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("a");

    // Act
    let second = b
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("b");

    // Assert: A gets $60 / (2 × 3) = $10; B gets ($60 − $10) / 6.
    assert_eq!(first.micros, Some(10_000_000));
    assert_eq!(second.micros, Some(50_000_000 / 6));
    assert!(committed(&pool, budget).await <= CAP);
    assert_eq!(
        b.live_total(budget).await.expect("total").micros,
        Some(10_000_000 + 50_000_000 / 6)
    );
}

#[sqlx::test]
async fn a_dead_gateways_claim_is_dropped_once_its_heartbeat_is_past_its_window(pool: PgPool) {
    // Arrange: a gateway claims, then its heartbeat ages past the window.
    let budget = key(Uuid::new_v4());
    let dead = gateway(&pool, Duration::ZERO).await;
    dead.claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");
    sqlx::query("UPDATE gateway_heartbeats SET started_at = now() - interval '1 minute', last_seen = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .expect("age");
    let live = gateway(&pool, Duration::ZERO).await;

    // Act
    let claim = live
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Assert: only the live gateway counts (N = 1 + 1), and the dead
    // gateway's claim is gone: it must never count again.
    assert_eq!(claim.micros, Some(CAP / 4));
    assert_eq!(
        live.live_total(budget).await.expect("total").micros,
        Some(CAP / 4)
    );
    assert_eq!(stored_claims(&pool).await, 1);
}

#[sqlx::test]
async fn a_dead_gateways_claim_still_counts_inside_the_window(pool: PgPool) {
    // Arrange: a heartbeat 2 s old, inside the 5 s window.
    let budget = key(Uuid::new_v4());
    let quiet = gateway(&pool, Duration::from_secs(2)).await;
    // A gateway whose heartbeat is 2 s old is still live, so it may claim.
    let first = quiet
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");
    let other = gateway(&pool, Duration::ZERO).await;

    // Act
    let claim = other
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Assert
    let first = first.micros.expect("claimed");
    assert_eq!(claim.micros, Some((CAP - first) / 6));
}

#[sqlx::test]
async fn a_renewal_that_does_not_fit_shrinks_to_the_holds_and_closes_the_far_zone(pool: PgPool) {
    // Arrange: a claim, then the counter reaches the cap; $3 still held.
    let budget = key(Uuid::new_v4());
    let claims = gateway(&pool, Duration::ZERO).await;
    claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");
    sqlx::query("UPDATE spend_counters SET spent_micros = $1")
        .bind(CAP)
        .execute(&pool)
        .await
        .expect("spend");

    // Act
    let renewed = claims
        .claim(
            budget,
            &dollars(CAP),
            Held {
                micros: 3_000_000,
                tokens: 0,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            },
        )
        .await
        .expect("renew");

    // Assert
    assert_eq!(
        renewed,
        Claim {
            micros: Some(3_000_000),
            tokens: None,
            #[cfg(feature = "mcp")]
            tool_calls: None,
            open: false,
        }
    );
}

#[sqlx::test]
async fn a_claim_with_nothing_held_and_no_room_is_removed(pool: PgPool) {
    // Arrange
    let budget = key(Uuid::new_v4());
    let claims = gateway(&pool, Duration::ZERO).await;
    claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");
    sqlx::query("UPDATE spend_counters SET spent_micros = $1")
        .bind(CAP)
        .execute(&pool)
        .await
        .expect("spend");

    // Act
    let renewed = claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("renew");

    // Assert
    assert!(!renewed.open);
    assert_eq!(renewed.micros, Some(0));
    assert_eq!(stored_claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_gateway_whose_own_heartbeat_is_stale_gets_no_room_beyond_its_holds(pool: PgPool) {
    // Arrange: this gateway's heartbeat is past the window (it has fenced
    // itself, or its resync stopped).
    let budget = key(Uuid::new_v4());
    let stale = gateway(&pool, Duration::from_secs(60)).await;

    // Act
    let claim = stale
        .claim(
            budget,
            &dollars(CAP),
            Held {
                micros: 2,
                tokens: 0,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            },
        )
        .await
        .expect("claim");

    // Assert: it may settle its holds, but holds no claim to admit on.
    assert_eq!(claim.micros, Some(2));
    assert!(!claim.open);
    assert_eq!(stored_claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_gateway_with_no_heartbeat_writes_no_claim(pool: PgPool) {
    // Arrange
    let budget = key(Uuid::new_v4());
    let unknown = BudgetClaims::new(&PgStore::from_pool(pool.clone()), Uuid::new_v4());

    // Act
    let claim = unknown
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Assert
    assert!(!claim.open);
    assert_eq!(stored_claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_claim_unbounded_in_a_measure_now_capped_leaves_others_no_room_there(pool: PgPool) {
    // Arrange: A claimed while only dollars were capped; tokens are now
    // capped too.
    let budget = key(Uuid::new_v4());
    let a = gateway(&pool, Duration::ZERO).await;
    a.claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("a");
    let b = gateway(&pool, Duration::ZERO).await;
    let both = Limit {
        tokens: Some(1_000_000),
        ..dollars(CAP)
    };

    // Act
    let claim = b.claim(budget, &both, Held::default()).await.expect("b");

    // Assert: room in dollars, none in tokens, so the far zone stays shut.
    assert!(claim.micros.expect("dollars") > 0);
    assert_eq!(claim.tokens, Some(0));
    assert!(!claim.open);
}

#[sqlx::test]
async fn a_budget_with_no_cap_needs_no_claim(pool: PgPool) {
    // Arrange
    let claims = gateway(&pool, Duration::ZERO).await;
    let uncapped = Limit {
        micros: None,
        ..dollars(CAP)
    };

    // Act
    let claim = claims
        .claim(key(Uuid::new_v4()), &uncapped, Held::default())
        .await
        .expect("claim");

    // Assert
    assert!(claim.open);
    assert_eq!(stored_claims(&pool).await, 0);
}

#[sqlx::test]
async fn released_claims_are_gone(pool: PgPool) {
    // Arrange
    let budget = key(Uuid::new_v4());
    let claims = gateway(&pool, Duration::ZERO).await;
    claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Act
    claims.release(budget).await.expect("release");

    // Assert
    assert_eq!(stored_claims(&pool).await, 0);
}

#[sqlx::test]
async fn concurrent_claims_and_renewals_never_put_spend_and_claims_over_the_cap(pool: PgPool) {
    // The share (headroom / 2N) is cautious enough that this alone would
    // not catch a claim that ignored the others: the two tests above do.
    // This one holds that the locked writes run side by side without a
    // deadlock, a lost row or a total over the cap.
    // Arrange: $30 spent, eight live gateways.
    let budget = key(Uuid::new_v4());
    spend(&pool, budget, 30_000_000).await;
    let mut gateways = Vec::new();
    for _ in 0..8 {
        gateways.push(gateway(&pool, Duration::ZERO).await);
    }

    // Act: each claims, then renews three times, all at once.
    let tasks: Vec<_> = gateways
        .into_iter()
        .map(|claims| {
            tokio::spawn(async move {
                for _ in 0..4 {
                    claims
                        .claim(budget, &dollars(CAP), Held::default())
                        .await
                        .expect("claim");
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("task");
    }

    // Assert
    let total = committed(&pool, budget).await;
    assert!(total <= CAP, "spend plus claims {total} over the cap");
    assert_eq!(stored_claims(&pool).await, 8);
}

#[sqlx::test]
async fn each_heartbeat_is_judged_by_its_own_window(pool: PgPool) {
    // Arrange: A's heartbeat is 10 s old with a 60 s window, so it is live
    // whatever window the claiming gateway itself would use.
    let budget = key(Uuid::new_v4());
    let a = gateway(&pool, Duration::ZERO).await;
    let first = a
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("a");
    sqlx::query(
        "UPDATE gateway_heartbeats
         SET started_at = now() - interval '10 seconds', last_seen = now() - interval '10 seconds',
             live_for_ms = 60000",
    )
    .execute(&pool)
    .await
    .expect("age");
    let b = gateway(&pool, Duration::ZERO).await;

    // Act
    let second = b
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("b");

    // Assert: A's claim still counts.
    let first = first.micros.expect("claimed");
    assert_eq!(second.micros, Some((CAP - first) / 6));
}

#[sqlx::test]
async fn a_heartbeat_with_no_window_takes_no_part_in_claims(pool: PgPool) {
    // Arrange: a gateway from before claims (no window) beside this one.
    let budget = key(Uuid::new_v4());
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .expect("old heartbeat");
    let claims = gateway(&pool, Duration::ZERO).await;

    // Act
    let claim = claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Assert: N counts only this gateway (1 + 1).
    assert_eq!(claim.micros, Some(CAP / 4));
}

#[sqlx::test]
async fn a_lapsed_heartbeat_coming_back_voids_its_gateways_claims(pool: PgPool) {
    // Arrange: a resync writes this gateway's heartbeat; it claims; then
    // its heartbeat lapses past its window (cut off from Postgres).
    let store = PgStore::from_pool(pool.clone());
    let resync = SpendResync::new(&store, fresh_outage(), Duration::from_millis(100));
    resync.once().await.expect("first beat");
    let claims = BudgetClaims::new(&store, resync.gateway_id());
    let budget = key(Uuid::new_v4());
    assert!(
        claims
            .claim(budget, &dollars(CAP), Held::default())
            .await
            .expect("claim")
            .open
    );
    sqlx::query(
        "UPDATE gateway_heartbeats
         SET started_at = now() - interval '1 minute', last_seen = now() - interval '1 minute'",
    )
    .execute(&pool)
    .await
    .expect("lapse");

    // Act: the resync works again.
    resync.once().await.expect("beat again");

    // Assert: live again, but its old claim is gone.
    assert_eq!(stored_claims(&pool).await, 0);
    assert_eq!(
        claims.live_total(budget).await.expect("total").micros,
        Some(0)
    );
}

#[sqlx::test]
async fn a_live_heartbeat_keeps_its_claims_through_a_resync(pool: PgPool) {
    // Arrange
    let store = PgStore::from_pool(pool.clone());
    let resync = SpendResync::new(&store, fresh_outage(), Duration::from_millis(1_000));
    resync.once().await.expect("first beat");
    let claims = BudgetClaims::new(&store, resync.gateway_id());
    let budget = key(Uuid::new_v4());
    claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");

    // Act
    resync.once().await.expect("beat again");

    // Assert
    assert_eq!(stored_claims(&pool).await, 1);
}

#[sqlx::test]
async fn a_claim_waits_for_the_counters_lock(pool: PgPool) {
    // Arrange: another transaction holds the counter's lock, as an
    // admission or a settlement would.
    let budget = key(Uuid::new_v4());
    spend(&pool, budget, 0).await;
    let claims = gateway(&pool, Duration::ZERO).await;
    let mut holder = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_id = $1 FOR NO KEY UPDATE")
        .bind(budget.subject)
        .execute(&mut *holder)
        .await
        .expect("lock");

    // Act
    let result = claims.claim(budget, &dollars(CAP), Held::default()).await;

    // Assert: it gave up at its timeouts (the lock's, 55P03, or the
    // statement's, 57014, whichever Postgres reports first) and wrote
    // nothing.
    let error = result.expect_err("blocked by the lock");
    let code = error
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    assert!(
        matches!(code.as_deref(), Some("55P03" | "57014")),
        "{code:?}"
    );
    holder.rollback().await.expect("rollback");
    assert_eq!(stored_claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_release_gives_up_at_its_timeouts_rather_than_wait_on_a_locked_claim(pool: PgPool) {
    // Arrange: another session holds this gateway's claim row. A release
    // with no bound would wait for it as long as it is held, and the
    // resync loop, which releases idle claims, with it.
    let budget = key(Uuid::new_v4());
    let claims = gateway(&pool, Duration::ZERO).await;
    claims
        .claim(budget, &dollars(CAP), Held::default())
        .await
        .expect("claim");
    let mut holder = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM budget_claims WHERE subject_id = $1 FOR UPDATE")
        .bind(budget.subject)
        .execute(&mut *holder)
        .await
        .expect("lock");

    // Act
    let result = tokio::time::timeout(Duration::from_secs(5), claims.release(budget)).await;

    // Assert: it gave up well inside five seconds (the claim timeout is
    // one), and the claim is still there for the next try.
    let error = result
        .expect("the release gave up by itself")
        .expect_err("blocked by the lock");
    let code = error
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    assert!(
        matches!(code.as_deref(), Some("55P03" | "57014")),
        "{code:?}"
    );
    holder.rollback().await.expect("rollback");
    assert_eq!(stored_claims(&pool).await, 1);
}
