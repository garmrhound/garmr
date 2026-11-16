//! A tenant built through the service, and readers for the audit log.

use garmr::admin::{self, ChangeContext, NewDeveloper};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// An org with one team, one developer in it, and their membership.
#[derive(Debug, Clone, Copy)]
pub struct Tenant {
    pub org: Uuid,
    pub team: Uuid,
    pub developer: Uuid,
    pub membership: Uuid,
}

pub fn ctx() -> ChangeContext {
    ChangeContext::new("test-admin", None)
}

pub async fn conn(pool: &PgPool) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    pool.acquire().await.expect("connection")
}

pub async fn tenant(conn: &mut PgConnection, slug: &str) -> Tenant {
    let org = admin::create_org(conn, &ctx(), slug, "Acme")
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
    Tenant {
        org,
        team,
        developer,
        membership,
    }
}

/// One audit row, as written.
#[derive(Debug, sqlx::FromRow)]
pub struct AuditRow {
    pub actor: String,
    pub action: String,
    pub entity_kind: String,
    pub entity_id: Uuid,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// Every audit row, oldest first.
pub async fn audit_rows(conn: &mut PgConnection) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT actor, action, entity_kind, entity_id,
                before::text::json AS before, after::text::json AS after
         FROM admin_audit ORDER BY id",
    )
    .fetch_all(conn)
    .await
    .expect("audit rows")
}

pub async fn audit_count(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_audit")
        .fetch_one(conn)
        .await
        .expect("count")
}

pub async fn count(conn: &mut PgConnection, table: &'static str) -> i64 {
    let sql = match table {
        "orgs" => "SELECT count(*) FROM orgs",
        "teams" => "SELECT count(*) FROM teams",
        "keys" => "SELECT count(*) FROM keys",
        "budgets" => "SELECT count(*) FROM budgets",
        other => panic!("no count query for {other}"),
    };
    sqlx::query_scalar(sql)
        .fetch_one(conn)
        .await
        .expect("count")
}

/// Every object key anywhere in `value`.
pub fn field_names(value: &Value) -> Vec<String> {
    match value {
        Value::Object(map) => map
            .iter()
            .flat_map(|(key, inner)| std::iter::once(key.clone()).chain(field_names(inner)))
            .collect(),
        Value::Array(items) => items.iter().flat_map(field_names).collect(),
        _ => Vec::new(),
    }
}
