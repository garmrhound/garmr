//! Reads for the admin API: lists, current spend and the audit log. Nothing
//! here changes anything or writes an audit row.
//!
//! Lists are paged by id: each takes the last id of the previous page
//! (`after`) and a size, and returns rows in id order. A list under a parent
//! that doesn't exist is [`AdminError::NotFound`], not an empty list.

use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, PgConnection};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use super::{
    AdminError, EntityKind,
    model::{
        AdminKey, Budget, Developer, Key, Membership, Org, Policy, PriceOverrideVersion, RateLimit,
        Team, admin_key_columns, budget_columns, developer_columns, key_columns,
        membership_columns, org_columns, policy_columns, price_override_columns,
        rate_limit_columns, team_columns,
    },
};
use crate::{
    money::Micros,
    period::{Period, PeriodStarts},
};

/// Largest page any list returns.
pub const MAX_PAGE: u32 = 500;

/// One page of a list keyed by `K`: rows after `after`, at most `limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page<K> {
    after: Option<K>,
    limit: u32,
}

impl<K> Page<K> {
    /// `None` unless `limit` is from 1 to [`MAX_PAGE`].
    #[must_use]
    pub fn new(after: Option<K>, limit: u32) -> Option<Self> {
        (1..=MAX_PAGE)
            .contains(&limit)
            .then_some(Self { after, limit })
    }

    #[must_use]
    pub fn limit(&self) -> u32 {
        self.limit
    }
}

/// Rows of `sql`, which takes `$1` (the parent id), `$2` (after) and `$3`
/// (limit), or only the last two when there is no parent.
async fn page_of<T>(
    conn: &mut PgConnection,
    sql: &'static str,
    parent: Option<Uuid>,
    page: Page<Uuid>,
) -> Result<Vec<T>, AdminError>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
{
    let query = sqlx::query_as(sql);
    let query = match parent {
        Some(parent) => query.bind(parent),
        None => query,
    };
    Ok(query
        .bind(page.after)
        .bind(i64::from(page.limit))
        .fetch_all(conn)
        .await?)
}

/// Fails with [`AdminError::NotFound`] unless `sql` (taking `$1`) finds a row.
async fn require_exists(
    conn: &mut PgConnection,
    sql: &'static str,
    id: Uuid,
    kind: EntityKind,
) -> Result<(), AdminError> {
    let found: Option<i32> = sqlx::query_scalar(sql)
        .bind(id)
        .fetch_optional(conn)
        .await?;
    found.map(|_| ()).ok_or(AdminError::NotFound(kind))
}

async fn require_org(conn: &mut PgConnection, org_id: Uuid) -> Result<(), AdminError> {
    const ORG: &str = "SELECT 1 FROM orgs WHERE id = $1";
    require_exists(conn, ORG, org_id, EntityKind::Org).await
}

/// # Errors
/// A database failure.
pub async fn list_orgs(conn: &mut PgConnection, page: Page<Uuid>) -> Result<Vec<Org>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        org_columns!(),
        " FROM orgs WHERE id > COALESCE($1::uuid, '00000000-0000-0000-0000-000000000000') ORDER BY id LIMIT $2"
    );
    page_of(conn, SQL, None, page).await
}

/// Every admin key, revoked ones included. Never a hash.
///
/// # Errors
/// [`AdminError::Store`] if the database can't be read.
pub async fn list_admin_keys(
    conn: &mut PgConnection,
    page: Page<Uuid>,
) -> Result<Vec<AdminKey>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        admin_key_columns!(),
        " FROM admin_keys WHERE id > COALESCE($1::uuid, '00000000-0000-0000-0000-000000000000') ORDER BY id LIMIT $2"
    );
    page_of(conn, SQL, None, page).await
}

/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn list_teams(
    conn: &mut PgConnection,
    org_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<Team>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        team_columns!(),
        " FROM teams WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') ORDER BY id LIMIT $3"
    );
    require_org(conn, org_id).await?;
    page_of(conn, SQL, Some(org_id), page).await
}

/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn list_developers(
    conn: &mut PgConnection,
    org_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<Developer>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        developer_columns!(),
        " FROM developers WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') \
          ORDER BY id LIMIT $3"
    );
    require_org(conn, org_id).await?;
    page_of(conn, SQL, Some(org_id), page).await
}

/// A team's memberships, removed ones included.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown team.
pub async fn list_memberships(
    conn: &mut PgConnection,
    team_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<Membership>, AdminError> {
    const TEAM: &str = "SELECT 1 FROM teams WHERE id = $1";
    const SQL: &str = concat!(
        "SELECT ",
        membership_columns!(),
        " FROM memberships WHERE team_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') \
          ORDER BY id LIMIT $3"
    );
    require_exists(conn, TEAM, team_id, EntityKind::Team).await?;
    page_of(conn, SQL, Some(team_id), page).await
}

/// A membership's keys, revoked ones included. Never their hashes.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown membership.
pub async fn list_keys(
    conn: &mut PgConnection,
    membership_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<Key>, AdminError> {
    const MEMBERSHIP: &str = "SELECT 1 FROM memberships WHERE id = $1";
    const SQL: &str = concat!(
        "SELECT ",
        key_columns!(),
        " FROM keys WHERE membership_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') \
          ORDER BY id LIMIT $3"
    );
    require_exists(conn, MEMBERSHIP, membership_id, EntityKind::Membership).await?;
    page_of(conn, SQL, Some(membership_id), page).await
}

/// Every budget version of an org, disabled ones included.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn list_budgets(
    conn: &mut PgConnection,
    org_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<Budget>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        budget_columns!(),
        " FROM budgets WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') ORDER BY id LIMIT $3"
    );
    require_org(conn, org_id).await?;
    page_of(conn, SQL, Some(org_id), page).await
}

/// Every rate-limit version of an org, disabled ones included.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn list_rate_limits(
    conn: &mut PgConnection,
    org_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<RateLimit>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        rate_limit_columns!(),
        " FROM rate_limits WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') ORDER BY id LIMIT $3"
    );
    require_org(conn, org_id).await?;
    page_of(conn, SQL, Some(org_id), page).await
}

/// Every policy version of an org and its teams.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn list_policies(
    conn: &mut PgConnection,
    org_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<Policy>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        policy_columns!(),
        " FROM policies WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') ORDER BY id LIMIT $3"
    );
    require_org(conn, org_id).await?;
    page_of(conn, SQL, Some(org_id), page).await
}

/// Every price override version of an org.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn list_price_overrides(
    conn: &mut PgConnection,
    org_id: Uuid,
    page: Page<Uuid>,
) -> Result<Vec<PriceOverrideVersion>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        price_override_columns!(),
        " FROM price_overrides WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000') \
          ORDER BY id LIMIT $3"
    );
    require_org(conn, org_id).await?;
    page_of(conn, SQL, Some(org_id), page).await
}

/// The org a team belongs to.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown team.
pub async fn team_org(conn: &mut PgConnection, team_id: Uuid) -> Result<Uuid, AdminError> {
    sqlx::query_scalar("SELECT org_id FROM teams WHERE id = $1")
        .bind(team_id)
        .fetch_optional(conn)
        .await?
        .ok_or(AdminError::NotFound(EntityKind::Team))
}

/// Fails with [`AdminError::NotFound`] for an unknown org.
///
/// # Errors
/// As described, or a database failure.
pub async fn org_exists(conn: &mut PgConnection, org_id: Uuid) -> Result<(), AdminError> {
    require_org(conn, org_id).await
}

/// What one subject (the org, a team, a membership or a key) has spent in each
/// current period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubjectSpend {
    /// `org`, `team`, `membership` or `key`, as in `spend_counters`.
    pub subject_kind: String,
    pub subject_id: Uuid,
    /// Daily, weekly and monthly, in that order; zero where nothing is
    /// counted yet.
    pub periods: Vec<PeriodSpend>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeriodSpend {
    pub period: &'static str,
    /// `YYYY-MM-DD`, UTC.
    pub period_start: String,
    pub spent_micros: i64,
    /// `spent_micros` in decimal dollars, exactly.
    pub spent_usd: String,
    pub spent_tokens: i64,
}

/// One page of the org, its teams, its memberships and their keys (by id;
/// ids are unique across the four), each joined to its counter for each of the
/// three current periods (`$4`, `$5`), so every key column of
/// `spend_counters` is bound. The cursor is applied inside each branch so
/// it narrows the index scans.
const SPEND: &str = "
    WITH subjects AS (
        (SELECT 'org' AS kind, id FROM orgs
         WHERE id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000'))
        UNION ALL
        (SELECT 'team', id FROM teams
         WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000')
         ORDER BY id LIMIT $3)
        UNION ALL
        (SELECT 'membership', id FROM memberships
         WHERE org_id = $1 AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000')
         ORDER BY id LIMIT $3)
        UNION ALL
        (SELECT 'key', k.id FROM keys k
         JOIN memberships m ON m.id = k.membership_id
         WHERE m.org_id = $1 AND k.id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000')
         ORDER BY k.id LIMIT $3)
        UNION ALL
        (SELECT 'end_user', eu.id FROM end_users eu
         WHERE eu.org_id = $1 AND eu.id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000')
         ORDER BY eu.id LIMIT $3)
        ORDER BY id LIMIT $3
    )
    SELECT s.kind, s.id, p.period, p.period_start,
           COALESCE(c.spent_micros, 0), COALESCE(c.spent_tokens, 0)
    FROM subjects s
    CROSS JOIN unnest($4::text[], $5::date[]) WITH ORDINALITY AS p(period, period_start, n)
    LEFT JOIN spend_counters c
        ON c.subject_kind = s.kind AND c.subject_id = s.id
       AND c.period = p.period AND c.period_start = p.period_start
    ORDER BY s.id, p.n";

type SpendRow = (String, Uuid, String, Date, i64, i64);

/// Current spend for an org, its teams, its memberships and their keys: one
/// page of subjects in id order, each with its daily, weekly and monthly counters
/// for the periods containing `starts`. Read in one repeatable-read
/// snapshot, so the figures are consistent with each other.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown org.
pub async fn org_spend(
    conn: &mut PgConnection,
    org_id: Uuid,
    starts: PeriodStarts,
    page: Page<Uuid>,
) -> Result<Vec<SubjectSpend>, AdminError> {
    let mut tx = conn.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    require_org(&mut tx, org_id).await?;
    let periods: Vec<&str> = Period::ALL.iter().map(|period| period.as_str()).collect();
    let period_starts: Vec<Date> = Period::ALL
        .iter()
        .map(|period| starts.get(*period))
        .collect();
    let rows: Vec<SpendRow> = sqlx::query_as(SPEND)
        .bind(org_id)
        .bind(page.after)
        .bind(i64::from(page.limit))
        .bind(&periods)
        .bind(&period_starts)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(group_spend(rows))
}

/// Rows come ordered by subject, then period: one entry per subject.
fn group_spend(rows: Vec<SpendRow>) -> Vec<SubjectSpend> {
    let mut subjects: Vec<SubjectSpend> = Vec::new();
    for (kind, id, period, start, spent_micros, spent_tokens) in rows {
        let Some(period) = Period::from_stored(&period) else {
            continue;
        };
        let spend = PeriodSpend {
            period: period.as_str(),
            period_start: start.to_string(),
            spent_micros,
            spent_usd: Micros::new(spent_micros).to_string(),
            spent_tokens,
        };
        match subjects.last_mut() {
            Some(last) if last.subject_id == id => last.periods.push(spend),
            _ => subjects.push(SubjectSpend {
                subject_kind: kind,
                subject_id: id,
                periods: vec![spend],
            }),
        }
    }
    subjects
}

/// One row of the audit log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub caller: String,
    pub action: String,
    pub entity_kind: String,
    pub entity_id: Uuid,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub request_id: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: i64,
    at: OffsetDateTime,
    caller: String,
    action: String,
    entity_kind: String,
    entity_id: Uuid,
    before: Option<String>,
    after: Option<String>,
    request_id: Option<String>,
}

/// The audit log, oldest first, after the entry with id `after`.
///
/// # Errors
/// A database failure, or a stored document that isn't JSON.
pub async fn list_audit(
    conn: &mut PgConnection,
    page: Page<i64>,
) -> Result<Vec<AuditEntry>, AdminError> {
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT id, at, actor AS caller, action, entity_kind, entity_id, before::text AS before,
                after::text AS after, request_id
         FROM admin_audit WHERE id > COALESCE($1::bigint, 0) ORDER BY id LIMIT $2",
    )
    .bind(page.after)
    .bind(i64::from(page.limit))
    .fetch_all(conn)
    .await?;
    let document = |text: Option<String>| {
        text.map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(AdminError::Audit)
    };
    rows.into_iter()
        .map(|row| {
            Ok(AuditEntry {
                id: row.id,
                at: row.at,
                caller: row.caller,
                action: row.action,
                entity_kind: row.entity_kind,
                entity_id: row.entity_id,
                before: document(row.before)?,
                after: document(row.after)?,
                request_id: row.request_id,
            })
        })
        .collect()
}
