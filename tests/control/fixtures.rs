//! A tenant with one key, built through the admin service.

use std::{
    future::Future,
    time::{Duration, Instant},
};

use garmr::{
    admin::{self, ChangeContext, NewDeveloper},
    control::ControlCache,
    identity::{KeyStore, hash_key},
};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub const ALICE_KEY: &str = "sk-garmr-test-control-alice";

/// An org with one team, one developer in it, their membership, and a key.
#[derive(Debug, Clone, Copy)]
pub struct Tenant {
    pub org: Uuid,
    pub team: Uuid,
    pub developer: Uuid,
    pub membership: Uuid,
    pub key: Uuid,
}

/// The built-in price catalog, as the gateway loads it.
pub fn catalog() -> std::sync::Arc<garmr::pricing::Catalog> {
    std::sync::Arc::new(garmr::pricing::Catalog::built_in().expect("catalog"))
}

pub fn ctx() -> ChangeContext {
    ChangeContext::new("test-admin", None)
}

pub async fn conn(pool: &PgPool) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    pool.acquire().await.expect("connection")
}

/// Org `org_slug` (team `payments`, developer `alice`) holding `key`,
/// labelled `laptop`.
pub async fn tenant(conn: &mut PgConnection, org_slug: &str, key: &str) -> Tenant {
    let org = admin::create_org(conn, &ctx(), org_slug, "Acme")
        .await
        .expect("org")
        .id;
    let team = admin::create_team(conn, &ctx(), org, "payments", "Payments")
        .await
        .expect("team")
        .id;
    let developer = admin::create_developer(
        conn,
        &ctx(),
        org,
        NewDeveloper {
            slug: "alice".into(),
            display_name: "Alice".into(),
            email: None,
        },
    )
    .await
    .expect("developer")
    .id;
    let membership = admin::add_membership(conn, &ctx(), team, developer)
        .await
        .expect("membership")
        .id;
    let key = admin::import_key(conn, &ctx(), membership, "laptop", hash_key(key))
        .await
        .expect("key")
        .id;
    Tenant {
        org,
        team,
        developer,
        membership,
        key,
    }
}

/// Whether the cache accepts `key` now.
pub async fn accepts(cache: &ControlCache, key: &str) -> bool {
    cache
        .resolve(key)
        .await
        .expect("the cache never fails")
        .is_some()
}

/// Polls `condition` every 10 ms until it holds, returning how long that
/// took, or `None` after `limit`.
pub async fn within<F, Fut>(limit: Duration, condition: F) -> Option<Duration>
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    while start.elapsed() < limit {
        if condition().await {
            return Some(start.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// The backend pid of the refresher's listening connection, once it has
/// subscribed.
pub async fn listener_pid(pool: &PgPool) -> i32 {
    let find = || async {
        sqlx::query_scalar::<_, i32>(
            "SELECT pid FROM pg_stat_activity
             WHERE datname = current_database() AND state = 'idle'
               AND query LIKE 'LISTEN %'
             ORDER BY backend_start DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await
        .expect("pg_stat_activity")
    };
    within(Duration::from_secs(5), || async { find().await.is_some() })
        .await
        .expect("the refresher subscribes within 5 s");
    find().await.expect("listener pid")
}
