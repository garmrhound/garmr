//! Every change to a control table sends `NOTIFY garmr_control`, so the
//! gateway's key cache hears about edits from any writer.
//!
//! Each test ends with a "marker" change to a different table: the marker's
//! notice must be the next one, so a missing, extra or leaked notice fails
//! the test without waiting for silence.

use std::time::Duration;

use sqlx::{PgPool, postgres::PgListener};

use crate::schema::fixtures::*;

const CHANNEL: &str = "garmr_control";
const WAIT: Duration = Duration::from_secs(5);

async fn listen(pool: &PgPool) -> PgListener {
    let mut listener = PgListener::connect_with(pool).await.expect("listener");
    listener.listen(CHANNEL).await.expect("listen");
    listener
}

async fn next_payload(listener: &mut PgListener) -> String {
    let notification = tokio::time::timeout(WAIT, listener.recv())
        .await
        .expect("a notification within 5 s")
        .expect("listener");
    notification.payload().to_owned()
}

#[sqlx::test]
async fn inserting_into_each_control_table_notifies_with_its_name(pool: PgPool) {
    // Arrange
    let mut listener = listen(&pool).await;

    // Act: the tenant fixture inserts an org, team, developer, membership and key.
    let t = tenant(&pool, "acme").await;
    budget(&pool, t.org, "org", None, None)
        .await
        .expect("budget");
    for sql in [
        "INSERT INTO policies (org_id, on_budget_exhausted, effective_from, created_by)
         VALUES ($1, 'block', now(), 'test')",
        "INSERT INTO price_overrides (org_id, version, effective_from, discount_ppm, created_by)
         VALUES ($1, 1, now(), 100000, 'test')",
        // Marker.
        "UPDATE orgs SET name = 'Acme Corp' WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(t.org)
            .execute(&pool)
            .await
            .expect(sql);
    }

    // Assert: one notice per statement, in order, ending with the marker.
    let expected = [
        "orgs",
        "teams",
        "developers",
        "memberships",
        "keys",
        "budgets",
        "policies",
        "price_overrides",
        "orgs",
    ];
    for table in expected {
        assert_eq!(next_payload(&mut listener).await, table);
    }
}

#[sqlx::test]
async fn updating_a_control_table_notifies(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let mut listener = listen(&pool).await;
    let updates = [
        (
            "keys",
            "UPDATE keys SET status = 'revoked', revoked_at = now() WHERE id = $1",
        ),
        (
            "memberships",
            "UPDATE memberships SET removed_at = now() WHERE id = $1",
        ),
        (
            "developers",
            "UPDATE developers SET archived_at = now() WHERE id = $1",
        ),
        (
            "teams",
            "UPDATE teams SET archived_at = now() WHERE id = $1",
        ),
    ];
    let ids = [t.key, t.membership, t.developer, t.team];

    for ((table, sql), id) in updates.into_iter().zip(ids) {
        // Act
        sqlx::query(sql).bind(id).execute(&pool).await.expect(sql);

        // Assert
        assert_eq!(next_payload(&mut listener).await, table, "{sql}");
    }
}

#[sqlx::test]
async fn a_rolled_back_change_does_not_notify(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let mut listener = listen(&pool).await;
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("INSERT INTO teams (org_id, slug, name) VALUES ($1, 'ghost', 'Ghost')")
        .bind(org)
        .execute(&mut *tx)
        .await
        .expect("insert");

    // Act
    tx.rollback().await.expect("rollback");
    developer(&pool, org, "marker").await;

    // Assert: a leaked "teams" notice would arrive before the marker.
    assert_eq!(next_payload(&mut listener).await, "developers");
}

#[sqlx::test]
async fn ledger_spend_and_audit_writes_do_not_notify(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let mut listener = listen(&pool).await;

    // Act: the hot path writes, then a control change marks the end.
    ledger_entry(&pool, t, &request_id(), "reserve")
        .await
        .expect("ledger");
    exec(
        &pool,
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ('org', gen_random_uuid(), 'daily', '2026-11-05')",
    )
    .await
    .expect("counter");
    exec(
        &pool,
        "INSERT INTO admin_audit (actor, action, entity_kind, entity_id)
         VALUES ('test', 'org.create', 'org', gen_random_uuid())",
    )
    .await
    .expect("audit");
    team(&pool, t.org, "search").await;

    // Assert: the marker is the first notice.
    assert_eq!(next_payload(&mut listener).await, "teams");
}
