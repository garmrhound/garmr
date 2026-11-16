//! Rows to build tests on, and the SQLSTATE codes the schema raises.

use sqlx::{AssertSqlSafe, PgPool, postgres::PgQueryResult};
use uuid::Uuid;

pub use garmr::store::FORBIDDEN_CHANGE_SQLSTATE as FORBIDDEN;
pub const FOREIGN_KEY: &str = "23503";
pub const UNIQUE: &str = "23505";
pub const CHECK: &str = "23514";

/// One org with a team, a developer in it, and a key for that membership.
#[derive(Debug, Clone, Copy)]
pub struct Tenant {
    pub org: Uuid,
    pub team: Uuid,
    pub developer: Uuid,
    pub membership: Uuid,
    pub key: Uuid,
}

pub async fn tenant(pool: &PgPool, slug: &str) -> Tenant {
    let org = org(pool, slug).await;
    let team = team(pool, org, "payments").await;
    let developer = developer(pool, org, "alice").await;
    let membership = membership(pool, org, team, developer)
        .await
        .expect("membership");
    let key = key(pool, membership, "laptop", &random_hash())
        .await
        .expect("key");
    Tenant {
        org,
        team,
        developer,
        membership,
        key,
    }
}

pub async fn org(pool: &PgPool, slug: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO orgs (slug, name) VALUES ($1, $1) RETURNING id")
        .bind(slug)
        .fetch_one(pool)
        .await
        .expect("insert org")
}

pub async fn team(pool: &PgPool, org: Uuid, slug: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO teams (org_id, slug, name) VALUES ($1, $2, $2) RETURNING id")
        .bind(org)
        .bind(slug)
        .fetch_one(pool)
        .await
        .expect("insert team")
}

pub async fn developer(pool: &PgPool, org: Uuid, slug: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO developers (org_id, slug, display_name) VALUES ($1, $2, $2) RETURNING id",
    )
    .bind(org)
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("insert developer")
}

pub async fn membership(
    pool: &PgPool,
    org: Uuid,
    team: Uuid,
    developer: Uuid,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO memberships (org_id, team_id, developer_id) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(org)
    .bind(team)
    .bind(developer)
    .fetch_one(pool)
    .await
}

pub async fn key(
    pool: &PgPool,
    membership: Uuid,
    label: &str,
    hash: &[u8],
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO keys (membership_id, label, key_sha256) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(membership)
    .bind(label)
    .bind(hash)
    .fetch_one(pool)
    .await
}

/// 32 random bytes, standing in for a key's SHA-256 hash.
pub fn random_hash() -> Vec<u8> {
    [Uuid::new_v4(), Uuid::new_v4()]
        .iter()
        .flat_map(|id| id.into_bytes())
        .collect()
}

/// A monthly budget from 1 November 2026.
pub async fn budget(
    pool: &PgPool,
    org: Uuid,
    scope: &str,
    team: Option<Uuid>,
    membership: Option<Uuid>,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO budgets (org_id, scope, team_id, membership_id, period, limit_micros,
                              effective_from, created_by)
         VALUES ($1, $2, $3, $4, 'monthly', 100000000, '2026-11-01T00:00:00Z', 'test')",
    )
    .bind(org)
    .bind(scope)
    .bind(team)
    .bind(membership)
    .execute(pool)
    .await
}

/// When every fixture request started.
pub const STARTED_AT: &str = "2026-11-05T10:00:00Z";

/// A `reserve` or `settle` entry for `tenant`'s key, started at
/// [`STARTED_AT`]. A settle records the outcome `completed`.
pub async fn ledger_entry(
    pool: &PgPool,
    tenant: Tenant,
    request_id: &str,
    kind: &str,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                     membership_id, key_id, amount_micros, tokens, outcome)
         VALUES ($1, $2, '2026-11-05T10:00:00Z', $3, $4, $5, $6, 15000, 1200,
                 CASE WHEN $2 = 'settle' THEN 'completed' END)",
    )
    .bind(request_id)
    .bind(kind)
    .bind(tenant.org)
    .bind(tenant.team)
    .bind(tenant.membership)
    .bind(tenant.key)
    .execute(pool)
    .await
}

/// A request ID in the gateway's format, unique per call.
pub fn request_id() -> String {
    format!("req_garmr_{}", Uuid::new_v4().simple())
}

/// Marks a test statement as safe to run. Callers build it only from
/// literals, table names and UUIDs written in the tests, never outside input.
pub fn audited(sql: &str) -> AssertSqlSafe<String> {
    AssertSqlSafe(sql.to_owned())
}

/// Runs one statement with no parameters.
pub async fn exec(pool: &PgPool, sql: &str) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(audited(sql)).execute(pool).await
}

/// The SQLSTATE of a database error. Panics on success or a non-database error.
pub fn sqlstate<T: std::fmt::Debug>(result: Result<T, sqlx::Error>) -> String {
    match result {
        Err(sqlx::Error::Database(error)) => error.code().unwrap_or_default().into_owned(),
        other => panic!("expected a database error, got {other:?}"),
    }
}

/// The SQLSTATE and constraint name of a database error, so a test can tell
/// which rule refused. Panics on success or a non-database error.
pub fn violation<T: std::fmt::Debug>(result: Result<T, sqlx::Error>) -> (String, String) {
    match result {
        Err(sqlx::Error::Database(error)) => (
            error.code().unwrap_or_default().into_owned(),
            error.constraint().unwrap_or_default().to_owned(),
        ),
        other => panic!("expected a database error, got {other:?}"),
    }
}

/// Asserts that `result` failed on `constraint` with `code`.
#[track_caller]
pub fn assert_violates<T: std::fmt::Debug>(
    result: Result<T, sqlx::Error>,
    code: &str,
    constraint: &str,
    case: &str,
) {
    assert_eq!(
        violation(result),
        (code.to_owned(), constraint.to_owned()),
        "{case}"
    );
}
