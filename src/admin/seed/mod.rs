//! The seed file: the control plane a fresh install starts with, such as
//! `config/seed.example.toml`.
//!
//! - **Validated before anything is written.** Every reference (a team's
//!   org, a key's membership) must be in the seed, and every value must
//!   parse; an error names the entry, such as `teams[1] (acme/payments)`.
//! - **Applied once.** Only when the database has no orgs yet, under an
//!   advisory lock so gateways starting together seed once. Run it before
//!   serving traffic: it is one long transaction with a savepoint per change.
//! - **All or nothing.** One transaction, through the audited admin service
//!   as caller `seed`.
//! - **Keys by hash only.** A seed never holds a key; error messages never
//!   repeat a hash or any other value from the file.

mod memory;
mod raw;
mod validate;

use std::{collections::HashMap, path::PathBuf};

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::toml_error::RedactedParseError;

use super::{AdminError, BudgetTarget, ChangeContext, NewBudget, NewPolicy, NewPriceOverride};

/// Advisory lock taken while seeding ("garmrsed").
const SEED_LOCK: i64 = 0x6761_726d_7273_6564;
/// How long a gateway waits for another one that is seeding.
const SEED_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '60s'";

impl SeedError {
    fn parse(source: &str, error: &toml::de::Error) -> Self {
        let RedactedParseError { line, message } = RedactedParseError::new(source, error);
        Self::Parse { line, message }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error("cannot read seed file {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Malformed TOML or an unknown field. Only the line and a message with
    /// quoted values removed are kept: the parser's own error quotes the
    /// source line, which could hold a pasted key.
    #[error("invalid seed file at line {line}: {message}")]
    Parse { line: usize, message: String },
    #[error("invalid seed file: {entry}: {problem}")]
    Invalid { entry: String, problem: String },
    #[error("cannot apply seed entry {entry}")]
    Apply {
        entry: String,
        #[source]
        source: AdminError,
    },
    #[error("cannot apply the seed")]
    Store(#[source] sqlx::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedOutcome {
    /// The database was empty; the seed is now in it.
    Applied(SeedSummary),
    /// The database already had orgs; nothing was written.
    Skipped,
}

/// How many of each thing the seed created.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeedSummary {
    pub orgs: usize,
    pub teams: usize,
    pub developers: usize,
    pub memberships: usize,
    pub keys: usize,
    pub budgets: usize,
    pub policies: usize,
    pub price_overrides: usize,
    #[cfg(feature = "mcp")]
    pub mcp_grants: usize,
}

pub use validate::Seed;

#[cfg(feature = "mcp")]
use validate::GrantPrincipalRef;
use validate::{TargetRef, invalid, shown};

// ---- Applying ----

/// The ids created so far, by slug.
#[derive(Default)]
struct Created {
    orgs: HashMap<String, Uuid>,
    teams: HashMap<(String, String), Uuid>,
    developers: HashMap<(String, String), Uuid>,
    memberships: HashMap<(String, String, String), Uuid>,
    #[cfg(feature = "mcp")]
    keys: HashMap<(String, String, String, String), Uuid>,
}

impl Created {
    fn org(&self, entry: &str, org: &str) -> Result<Uuid, SeedError> {
        self.orgs
            .get(org)
            .copied()
            .ok_or_else(|| invalid(entry, format!("org \"{org}\" was not created")))
    }

    fn team(&self, entry: &str, org: &str, team: &str) -> Result<Uuid, SeedError> {
        self.teams
            .get(&(org.to_owned(), team.to_owned()))
            .copied()
            .ok_or_else(|| invalid(entry, format!("team \"{team}\" was not created")))
    }

    fn membership(&self, entry: &str, org: &str, team: &str, dev: &str) -> Result<Uuid, SeedError> {
        self.memberships
            .get(&(org.to_owned(), team.to_owned(), dev.to_owned()))
            .copied()
            .ok_or_else(|| invalid(entry, format!("membership of \"{dev}\" was not created")))
    }

    #[cfg(feature = "mcp")]
    fn developer(&self, entry: &str, org: &str, dev: &str) -> Result<Uuid, SeedError> {
        self.developers
            .get(&(org.to_owned(), dev.to_owned()))
            .copied()
            .ok_or_else(|| invalid(entry, format!("member \"{dev}\" was not created")))
    }

    #[cfg(feature = "mcp")]
    fn key(
        &self,
        entry: &str,
        org: &str,
        team: &str,
        dev: &str,
        label: &str,
    ) -> Result<Uuid, SeedError> {
        self.keys
            .get(&(
                org.to_owned(),
                team.to_owned(),
                dev.to_owned(),
                label.to_owned(),
            ))
            .copied()
            .ok_or_else(|| invalid(entry, format!("key \"{label}\" was not created")))
    }
}

/// Wraps a service error with the seed entry it came from.
fn at(entry: &str) -> impl FnOnce(AdminError) -> SeedError + '_ {
    move |source| SeedError::Apply {
        entry: shown(entry),
        source,
    }
}

impl Seed {
    /// Applies the seed if the database has no orgs yet.
    ///
    /// # Errors
    /// [`SeedError::Apply`] naming the entry the service refused (nothing is
    /// written), or [`SeedError::Store`] if the database is unreachable.
    pub async fn apply(&self, pool: &PgPool) -> Result<SeedOutcome, SeedError> {
        let mut tx = pool.begin().await.map_err(SeedError::Store)?;
        // Read committed, whatever the server default: the orgs check below
        // must see a seed another gateway committed while we waited.
        for statement in [
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            SEED_LOCK_TIMEOUT,
        ] {
            sqlx::query(statement)
                .execute(&mut *tx)
                .await
                .map_err(SeedError::Store)?;
        }
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SEED_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(SeedError::Store)?;
        let seeded: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM orgs)")
            .fetch_one(&mut *tx)
            .await
            .map_err(SeedError::Store)?;
        if seeded {
            return Ok(SeedOutcome::Skipped);
        }
        let mut created = Created::default();
        let ctx = ChangeContext::new(ChangeContext::SEED_CALLER, None);
        self.write_directory(&mut tx, &ctx, &mut created).await?;
        #[cfg(feature = "mcp")]
        {
            created.keys = self.write_keys(&mut tx, &ctx, &created).await?;
        }
        #[cfg(not(feature = "mcp"))]
        self.write_keys(&mut tx, &ctx, &created).await?;
        self.write_budgets(&mut tx, &ctx, &created).await?;
        self.write_policies(&mut tx, &ctx, &created).await?;
        self.write_price_overrides(&mut tx, &ctx, &created).await?;
        #[cfg(feature = "mcp")]
        self.write_mcp_grants(&mut tx, &ctx, &created).await?;
        tx.commit().await.map_err(SeedError::Store)?;
        Ok(SeedOutcome::Applied(self.summary()))
    }

    fn summary(&self) -> SeedSummary {
        SeedSummary {
            orgs: self.orgs.len(),
            teams: self.teams.len(),
            developers: self.developers.len(),
            memberships: self.memberships.len(),
            keys: self.keys.len(),
            budgets: self.budgets.len(),
            policies: self.policies.len(),
            price_overrides: self.price_overrides.len(),
            #[cfg(feature = "mcp")]
            mcp_grants: self.mcp_grants.len(),
        }
    }

    /// Orgs, teams, members and memberships, recording their ids.
    async fn write_directory(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &mut Created,
    ) -> Result<(), SeedError> {
        for org in &self.orgs {
            let id = super::create_org(conn, ctx, &org.slug, &org.name)
                .await
                .map_err(at(&org.entry))?
                .id;
            created.orgs.insert(org.slug.clone(), id);
        }
        for team in &self.teams {
            let org_id = created.org(&team.entry, &team.org)?;
            let id = super::create_team(conn, ctx, org_id, &team.slug, &team.name)
                .await
                .map_err(at(&team.entry))?
                .id;
            created
                .teams
                .insert((team.org.clone(), team.slug.clone()), id);
        }
        for developer in &self.developers {
            let org_id = created.org(&developer.entry, &developer.org)?;
            let id = super::create_developer(conn, ctx, org_id, developer.developer.clone())
                .await
                .map_err(at(&developer.entry))?
                .id;
            let slug = developer.developer.slug.clone();
            created.developers.insert((developer.org.clone(), slug), id);
        }
        for membership in &self.memberships {
            let entry = &membership.entry;
            let team_id = created.team(entry, &membership.org, &membership.team)?;
            let developer_id = created
                .developers
                .get(&(membership.org.clone(), membership.developer.clone()))
                .copied()
                .ok_or_else(|| invalid(entry, "member was not created"))?;
            let id = super::add_membership(conn, ctx, team_id, developer_id)
                .await
                .map_err(at(entry))?
                .id;
            let key = (
                membership.org.clone(),
                membership.team.clone(),
                membership.developer.clone(),
            );
            created.memberships.insert(key, id);
        }
        Ok(())
    }

    #[cfg(feature = "mcp")]
    async fn write_keys(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &Created,
    ) -> Result<HashMap<(String, String, String, String), Uuid>, SeedError> {
        let mut key_ids = HashMap::new();
        for key in &self.keys {
            let membership_id =
                created.membership(&key.entry, &key.org, &key.team, &key.developer)?;
            let imported = super::import_key(conn, ctx, membership_id, &key.label, key.sha256)
                .await
                .map_err(at(&key.entry))?;
            key_ids.insert(
                (
                    key.org.clone(),
                    key.team.clone(),
                    key.developer.clone(),
                    key.label.clone(),
                ),
                imported.id,
            );
        }
        Ok(key_ids)
    }

    #[cfg(not(feature = "mcp"))]
    async fn write_keys(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &Created,
    ) -> Result<(), SeedError> {
        for key in &self.keys {
            let membership_id =
                created.membership(&key.entry, &key.org, &key.team, &key.developer)?;
            super::import_key(conn, ctx, membership_id, &key.label, key.sha256)
                .await
                .map_err(at(&key.entry))?;
        }
        Ok(())
    }

    async fn write_budgets(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &Created,
    ) -> Result<(), SeedError> {
        for budget in &self.budgets {
            let entry = &budget.entry;
            let org = &budget.org;
            let target = match &budget.target {
                TargetRef::Org => BudgetTarget::Org,
                TargetRef::Team(team) => BudgetTarget::Team(created.team(entry, org, team)?),
                TargetRef::TeamDefaultDeveloper(team) => {
                    BudgetTarget::TeamDefaultDeveloper(created.team(entry, org, team)?)
                }
                TargetRef::Developer { team, developer } => {
                    BudgetTarget::Developer(created.membership(entry, org, team, developer)?)
                }
            };
            let new = NewBudget {
                org_id: created.org(entry, org)?,
                target,
                period: budget.period,
                limit: budget.limit,
                effective_from: budget.effective_from,
            };
            super::create_budget(conn, ctx, new)
                .await
                .map_err(at(entry))?;
        }
        Ok(())
    }

    async fn write_policies(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &Created,
    ) -> Result<(), SeedError> {
        for policy in &self.policies {
            let entry = &policy.entry;
            let team_id = policy
                .team
                .as_deref()
                .map(|team| created.team(entry, &policy.org, team))
                .transpose()?;
            let new = NewPolicy {
                org_id: created.org(entry, &policy.org)?,
                team_id,
                on_store_unavailable: policy.on_store_unavailable,
                on_budget_exhausted: policy.on_budget_exhausted,
                on_unknown_model: policy.on_unknown_model,
                enforcement: policy.enforcement,
                effective_from: policy.effective_from,
            };
            super::set_policy(conn, ctx, new).await.map_err(at(entry))?;
        }
        Ok(())
    }

    async fn write_price_overrides(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &Created,
    ) -> Result<(), SeedError> {
        for price in &self.price_overrides {
            let new = NewPriceOverride {
                org_id: created.org(&price.entry, &price.org)?,
                provider: price.provider.clone(),
                model: price.model.clone(),
                effective_from: price.effective_from,
                rates: price.rates,
                discount_ppm: price.discount_ppm,
            };
            super::create_price_override(conn, ctx, new)
                .await
                .map_err(at(&price.entry))?;
        }
        Ok(())
    }

    #[cfg(feature = "mcp")]
    async fn write_mcp_grants(
        &self,
        conn: &mut PgConnection,
        ctx: &ChangeContext,
        created: &Created,
    ) -> Result<(), SeedError> {
        for grant in &self.mcp_grants {
            let entry = &grant.entry;
            let org_id = created.org(entry, &grant.org)?;
            let (level, team_id, developer_id, membership_id, key_id) = match &grant.principal {
                GrantPrincipalRef::Org => ("org", None, None, None, None),
                GrantPrincipalRef::Team(team) => (
                    "team",
                    Some(created.team(entry, &grant.org, team)?),
                    None,
                    None,
                    None,
                ),
                GrantPrincipalRef::Member(dev) => (
                    "member",
                    None,
                    Some(created.developer(entry, &grant.org, dev)?),
                    None,
                    None,
                ),
                GrantPrincipalRef::Key {
                    team,
                    developer,
                    label,
                } => (
                    "key",
                    Some(created.team(entry, &grant.org, team)?),
                    None,
                    Some(created.membership(entry, &grant.org, team, developer)?),
                    Some(created.key(entry, &grant.org, team, developer, label)?),
                ),
            };
            let kind = grant.target.kind.as_str();
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO allowlist_grants (
                     org_id, principal_level, team_id, developer_id, membership_id, key_id,
                     target_domain, server_slug, target_kind, target_name, created_by
                 )
                 VALUES ($1, $2, $3, $4, $5, $6, 'mcp', $7, $8, $9, $10)
                 RETURNING id",
            )
            .bind(org_id)
            .bind(level)
            .bind(team_id)
            .bind(developer_id)
            .bind(membership_id)
            .bind(key_id)
            .bind(&grant.target.server)
            .bind(kind)
            .bind(&grant.target.name)
            .bind(&ctx.caller)
            .fetch_one(&mut *conn)
            .await
            .map_err(SeedError::Store)?;
            let after = serde_json::json!({
                "id": id,
                "org_id": org_id,
                "principal_level": level,
                "team_id": team_id,
                "developer_id": developer_id,
                "membership_id": membership_id,
                "key_id": key_id,
                "target_domain": "mcp",
                "server_slug": grant.target.server,
                "target_kind": kind,
                "target_name": grant.target.name,
            });
            sqlx::query(
                "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, before, after, request_id)
                 VALUES ($1, 'allowlist_grant.create', 'allowlist_grant', $2, NULL, $3::jsonb, $4)",
            )
            .bind(&ctx.caller)
            .bind(id)
            .bind(after.to_string())
            .bind(&ctx.request_id)
            .execute(&mut *conn)
            .await
            .map_err(SeedError::Store)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parse_error_names_the_line_but_not_the_text() {
        // Arrange: a key pasted where a hash belongs, as a bare value.
        let source = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\nkey = \"sk-garmr-secret\"\n";

        // Act
        let error = Seed::parse(source).expect_err("must fail");

        // Assert
        let shown = format!("{error} {error:?}");
        assert!(matches!(error, SeedError::Parse { line: 4, .. }), "{shown}");
        assert!(!shown.contains("sk-garmr-secret"), "{shown}");
        assert!(shown.contains("expected `slug` or `name`"), "{shown}");
    }
}
