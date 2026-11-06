//! Tenants, budgets and policies, written through the admin service.

use garmr::{
    admin::{self, BudgetLimit, BudgetTarget, ChangeContext, NewBudget, NewDeveloper, NewPolicy},
    identity::hash_key,
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement},
};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// A dollar in micro-USD.
pub const DOLLAR: i64 = 1_000_000;

fn ctx() -> ChangeContext {
    ChangeContext::new("test-admin", None)
}

async fn developer_key(
    conn: &mut PgConnection,
    org: Uuid,
    team: Uuid,
    slug: &str,
) -> (Uuid, String) {
    let developer = admin::create_developer(
        conn,
        &ctx(),
        org,
        NewDeveloper {
            slug: slug.into(),
            display_name: slug.into(),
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
    let key = format!("sk-garmr-test-overshoot-{slug}");
    admin::import_key(conn, &ctx(), membership, "agent", hash_key(&key))
        .await
        .expect("key");
    (membership, key)
}

async fn daily_budget(conn: &mut PgConnection, org: Uuid, target: BudgetTarget, micros: i64) {
    let limit = BudgetLimit::new(Some(Micros::new(micros)), None).expect("limit");
    let new = NewBudget {
        org_id: org,
        target,
        period: Period::Daily,
        limit,
        effective_from: None,
    };
    admin::create_budget(conn, &ctx(), new)
        .await
        .expect("budget");
}

/// One developer whose daily cap is `developer_cap`, in a team whose daily
/// cap is `team_cap`.
pub struct Capped {
    pub org: Uuid,
    pub membership: Uuid,
    pub key: String,
}

pub async fn capped(pool: &PgPool, developer_cap: i64, team_cap: i64) -> Capped {
    let mut conn = pool.acquire().await.expect("connection");
    let org = admin::create_org(&mut conn, &ctx(), "acme", "Acme")
        .await
        .expect("org")
        .id;
    let team = admin::create_team(&mut conn, &ctx(), org, "payments", "Payments")
        .await
        .expect("team")
        .id;
    let (membership, key) = developer_key(&mut conn, org, team, "alice").await;
    daily_budget(
        &mut conn,
        org,
        BudgetTarget::Developer(membership),
        developer_cap,
    )
    .await;
    daily_budget(&mut conn, org, BudgetTarget::Team(team), team_cap).await;
    Capped {
        org,
        membership,
        key,
    }
}

/// One org of `teams` teams with `per_team` agents each, every agent with its
/// own key. The org's daily budget is `org_cap`, far above what the run
/// spends. Returns the keys.
pub async fn fleet(
    pool: &PgPool,
    slug: &str,
    teams: usize,
    per_team: usize,
    org_cap: i64,
) -> (Uuid, Vec<String>) {
    let mut conn = pool.acquire().await.expect("connection");
    let org = admin::create_org(&mut conn, &ctx(), slug, slug)
        .await
        .expect("org")
        .id;
    daily_budget(&mut conn, org, BudgetTarget::Org, org_cap).await;
    let mut keys = Vec::with_capacity(teams * per_team);
    for t in 0..teams {
        let team_slug = format!("team-{t}");
        let team = admin::create_team(&mut conn, &ctx(), org, &team_slug, &team_slug)
            .await
            .expect("team")
            .id;
        for a in 0..per_team {
            let (_, key) =
                developer_key(&mut conn, org, team, &format!("{slug}-agent-{t}-{a}")).await;
            keys.push(key);
        }
    }
    (org, keys)
}

/// Sets the org-wide strategy and exhaustion policy.
pub async fn policy(
    pool: &PgPool,
    org: Uuid,
    enforcement: Enforcement,
    exhausted: BudgetExhausted,
) {
    let mut conn = pool.acquire().await.expect("connection");
    let new = NewPolicy {
        org_id: org,
        team_id: None,
        on_store_unavailable: None,
        on_budget_exhausted: Some(exhausted),
        on_unknown_model: None,
        enforcement: Some(enforcement),
        effective_from: None,
    };
    admin::set_policy(&mut conn, &ctx(), new)
        .await
        .expect("policy");
}
