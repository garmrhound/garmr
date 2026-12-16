//! A seed loaded into memory (ephemeral mode): the same validated [`Seed`],
//! turned straight into a control snapshot instead of written to Postgres.
//! Nothing is audited and nothing outlives the process.

use std::{collections::HashMap, sync::Arc};

use time::{OffsetDateTime, UtcDateTime};
use uuid::Uuid;

#[cfg(feature = "mcp")]
use super::validate::GrantPrincipalRef;
use super::{
    Seed, SeedError, invalid,
    validate::{RateLimitTargetRef, TargetRef},
};
use crate::{
    budget::rules::{
        BudgetVersion, OrgRules, PolicyVersion, RateLimitTarget, RateLimitVersion, Target,
    },
    control::{ControlSnapshot, KeyRecord},
    identity::Identity,
    pricing::{Catalogs, PriceBooks, PriceOverride},
};
#[cfg(feature = "mcp")]
use crate::{
    control::{GrantPrincipal, McpGrants},
    mcp::grants::Target as GrantTarget,
};

/// The ids given to the seed's entries, by slug.
#[derive(Default)]
struct Ids {
    orgs: HashMap<String, Uuid>,
    teams: HashMap<(String, String), Uuid>,
    developers: HashMap<(String, String), Uuid>,
    /// (org, team, developer) → (membership, developer).
    memberships: HashMap<(String, String, String), (Uuid, Uuid)>,
    keys: HashMap<(String, String, String, String), Uuid>,
}

impl Ids {
    fn org(&self, entry: &str, org: &str) -> Result<Uuid, SeedError> {
        self.orgs
            .get(org)
            .copied()
            .ok_or_else(|| invalid(entry, format!("org \"{org}\" is not in the seed")))
    }

    fn team(&self, entry: &str, org: &str, team: &str) -> Result<Uuid, SeedError> {
        self.teams
            .get(&(org.to_owned(), team.to_owned()))
            .copied()
            .ok_or_else(|| invalid(entry, format!("team \"{team}\" is not in the seed")))
    }

    fn membership(
        &self,
        entry: &str,
        org: &str,
        team: &str,
        developer: &str,
    ) -> Result<(Uuid, Uuid), SeedError> {
        self.memberships
            .get(&(org.to_owned(), team.to_owned(), developer.to_owned()))
            .copied()
            .ok_or_else(|| {
                invalid(
                    entry,
                    format!("membership of \"{developer}\" is not in the seed"),
                )
            })
    }

    #[cfg(feature = "mcp")]
    fn developer(&self, entry: &str, org: &str, developer: &str) -> Result<Uuid, SeedError> {
        self.developers
            .get(&(org.to_owned(), developer.to_owned()))
            .copied()
            .ok_or_else(|| invalid(entry, format!("member \"{developer}\" is not in the seed")))
    }

    fn key(
        &self,
        entry: &str,
        org: &str,
        team: &str,
        developer: &str,
        label: &str,
    ) -> Result<Uuid, SeedError> {
        self.keys
            .get(&(
                org.to_owned(),
                team.to_owned(),
                developer.to_owned(),
                label.to_owned(),
            ))
            .copied()
            .ok_or_else(|| invalid(entry, format!("key \"{label}\" is not in the seed")))
    }
}

/// One org's versions, gathered before its [`OrgRules`] is built.
#[derive(Default)]
struct Parts {
    budgets: Vec<BudgetVersion>,
    policies: Vec<PolicyVersion>,
    rate_limits: Vec<RateLimitVersion>,
    overrides: HashMap<String, Vec<PriceOverride>>,
}

impl Seed {
    /// The seed as a control snapshot, as Postgres would load it right after
    /// applying it at `now`: every org, its keys, budgets, policies and
    /// price overrides (each provider in `catalogs` gets a book). A version
    /// without `effective_from` starts at `now`.
    ///
    /// # Errors
    /// [`SeedError::Invalid`] if an entry refers to something the seed
    /// doesn't define (validation already refuses that), or holds an
    /// override the pricing rules refuse.
    pub fn snapshot(
        &self,
        catalogs: &Catalogs,
        now: UtcDateTime,
    ) -> Result<ControlSnapshot, SeedError> {
        self.refuse_end_users()?;
        let mut ids = self.ids()?;
        let keys = self.key_records(&ids)?;
        for key in &keys {
            ids.keys.insert(
                (
                    key.identity.org.clone(),
                    key.identity.team.clone(),
                    key.identity.developer.clone(),
                    key.identity.key_label.clone(),
                ),
                key.identity.key_id,
            );
        }
        let mut parts: HashMap<Uuid, Parts> = ids
            .orgs
            .values()
            .map(|&org| (org, Parts::default()))
            .collect();
        let starts = |from: Option<OffsetDateTime>| from.map_or(now, OffsetDateTime::to_utc);
        for budget in &self.budgets {
            let (entry, org) = (&budget.entry, &budget.org);
            let target = match &budget.target {
                TargetRef::Org => Target::Org,
                TargetRef::EndUserPlan => Target::EndUserPlan,
                TargetRef::Team(team) => Target::Team(ids.team(entry, org, team)?),
                TargetRef::TeamDefaultDeveloper(team) => {
                    Target::TeamDefaultDeveloper(ids.team(entry, org, team)?)
                }
                TargetRef::Developer { team, developer } => {
                    Target::Developer(ids.membership(entry, org, team, developer)?.0)
                }
                TargetRef::Key {
                    team,
                    developer,
                    label,
                } => Target::Key(ids.key(entry, org, team, developer, label)?),
            };
            let version = BudgetVersion {
                target,
                period: budget.period,
                limit_micros: budget.limit.limit_micros(),
                limit_tokens: budget.limit.limit_tokens(),
                enabled: true,
                effective_from: starts(budget.effective_from),
            };
            org_parts(&mut parts, ids.org(entry, org)?)
                .budgets
                .push(version);
        }
        for rl in &self.rate_limits {
            let (entry, org) = (&rl.entry, &rl.org);
            let target = match &rl.target {
                RateLimitTargetRef::Team(team) => {
                    RateLimitTarget::Team(ids.team(entry, org, team)?)
                }
                RateLimitTargetRef::Developer { team, developer } => {
                    RateLimitTarget::Developer(ids.membership(entry, org, team, developer)?.0)
                }
                RateLimitTargetRef::Key {
                    team,
                    developer,
                    label,
                } => RateLimitTarget::Key(ids.key(entry, org, team, developer, label)?),
            };
            let version = RateLimitVersion {
                target,
                requests_per_minute: rl.limit.requests_per_minute(),
                tokens_per_minute: rl.limit.tokens_per_minute(),
                enabled: true,
                effective_from: starts(rl.effective_from),
            };
            org_parts(&mut parts, ids.org(entry, org)?)
                .rate_limits
                .push(version);
        }
        for policy in &self.policies {
            let entry = &policy.entry;
            let team_id = policy
                .team
                .as_deref()
                .map(|team| ids.team(entry, &policy.org, team))
                .transpose()?;
            let version = PolicyVersion {
                team_id,
                on_store_unavailable: policy.on_store_unavailable,
                on_budget_exhausted: policy.on_budget_exhausted,
                on_unknown_model: policy.on_unknown_model,
                enforcement: policy.enforcement,
                effective_from: starts(policy.effective_from),
            };
            org_parts(&mut parts, ids.org(entry, &policy.org)?)
                .policies
                .push(version);
        }
        for (index, price) in self.price_overrides.iter().enumerate() {
            let version = i64::try_from(index + 1).unwrap_or(i64::MAX);
            let new = PriceOverride::new(
                version,
                price.model.clone(),
                starts(price.effective_from),
                price.rates,
                price.discount_ppm,
            )
            .map_err(|error| invalid(&price.entry, error.to_string()))?;
            org_parts(&mut parts, ids.org(&price.entry, &price.org)?)
                .overrides
                .entry(price.provider.clone())
                .or_default()
                .push(new);
        }
        let rules = parts
            .into_iter()
            .map(|(org, parts)| (org, Arc::new(org_rules(catalogs, org, parts))))
            .collect();
        let snapshot = ControlSnapshot::new(keys).with_rules(rules);
        #[cfg(feature = "mcp")]
        let snapshot = snapshot.with_mcp_grants(self.mcp_grants(&ids)?);
        Ok(snapshot)
    }

    #[cfg(feature = "mcp")]
    fn mcp_grants(&self, ids: &Ids) -> Result<McpGrants, SeedError> {
        let mut grants = McpGrants::new();
        for (index, entry) in self.mcp_grants.iter().enumerate() {
            let org_id = ids.org(&entry.entry, &entry.org)?;
            let principal = match &entry.principal {
                GrantPrincipalRef::Org => GrantPrincipal::Org { org_id },
                GrantPrincipalRef::Team(team) => GrantPrincipal::Team {
                    org_id,
                    team_id: ids.team(&entry.entry, &entry.org, team)?,
                },
                GrantPrincipalRef::Member(developer) => GrantPrincipal::Member {
                    org_id,
                    developer_id: ids.developer(&entry.entry, &entry.org, developer)?,
                },
                GrantPrincipalRef::Key {
                    team,
                    developer,
                    label,
                } => GrantPrincipal::Key {
                    org_id,
                    key_id: ids.key(&entry.entry, &entry.org, team, developer, label)?,
                },
            };
            grants.push(
                principal,
                Some(format!("seed:mcp_grants[{index}]")),
                GrantTarget::Mcp(entry.target.clone()),
            );
        }
        Ok(grants)
    }

    /// A fresh id for every org, team, member and membership.
    fn ids(&self) -> Result<Ids, SeedError> {
        let mut ids = Ids::default();
        for org in &self.orgs {
            ids.orgs.insert(org.slug.clone(), Uuid::new_v4());
        }
        for team in &self.teams {
            ids.org(&team.entry, &team.org)?;
            ids.teams
                .insert((team.org.clone(), team.slug.clone()), Uuid::new_v4());
        }
        for developer in &self.developers {
            ids.org(&developer.entry, &developer.org)?;
            let slug = developer.developer.slug.clone();
            ids.developers
                .insert((developer.org.clone(), slug), Uuid::new_v4());
        }
        for membership in &self.memberships {
            let entry = &membership.entry;
            ids.team(entry, &membership.org, &membership.team)?;
            let developer = ids
                .developers
                .get(&(membership.org.clone(), membership.developer.clone()))
                .copied()
                .ok_or_else(|| invalid(entry, "the member is not in the seed"))?;
            let key = (
                membership.org.clone(),
                membership.team.clone(),
                membership.developer.clone(),
            );
            ids.memberships.insert(key, (Uuid::new_v4(), developer));
        }
        Ok(ids)
    }

    /// End users are stored in Postgres (5b slice 3), so a seed that marks
    /// a key trusted or sets an end-user plan is refused in ephemeral mode
    /// rather than run without the budgets it asks for.
    fn refuse_end_users(&self) -> Result<(), SeedError> {
        if let Some(key) = self.keys.iter().find(|key| key.trusted) {
            return Err(invalid(
                &key.entry,
                "a trusted key needs a database: end users are stored in Postgres",
            ));
        }
        if let Some(budget) = self
            .budgets
            .iter()
            .find(|budget| budget.target == TargetRef::EndUserPlan)
        {
            return Err(invalid(
                &budget.entry,
                "an end_user_plan budget needs a database: end users are stored in Postgres",
            ));
        }
        Ok(())
    }

    /// Every key, with the identity it resolves to. Seed keys never expire.
    fn key_records(&self, ids: &Ids) -> Result<Vec<KeyRecord>, SeedError> {
        self.keys
            .iter()
            .map(|key| {
                let entry = &key.entry;
                let (membership_id, developer_id) =
                    ids.membership(entry, &key.org, &key.team, &key.developer)?;
                let identity = Identity {
                    key_id: Uuid::new_v4(),
                    key_label: key.label.clone(),
                    membership_id,
                    org_id: ids.org(entry, &key.org)?,
                    org: key.org.clone(),
                    team_id: ids.team(entry, &key.org, &key.team)?,
                    team: key.team.clone(),
                    developer_id,
                    developer: key.developer.clone(),
                };
                Ok(KeyRecord {
                    key_sha256: key.sha256,
                    identity: Arc::new(identity),
                    expires_at: None,
                })
            })
            .collect()
    }
}

fn org_parts(parts: &mut HashMap<Uuid, Parts>, org: Uuid) -> &mut Parts {
    parts.entry(org).or_default()
}

/// One org's rules, warning (as a Postgres reload does) about rate
/// overrides an OpenAI Chat book leaves out.
fn org_rules(catalogs: &Catalogs, org: Uuid, parts: Parts) -> OrgRules {
    for (provider, version) in PriceBooks::ignored_rate_overrides(catalogs, &parts.overrides) {
        tracing::warn!(
            org = %org,
            provider,
            override_version = version,
            "seed price override ignored, its discount included: overrides on an OpenAI Chat \
             provider support discount_ppm only"
        );
    }
    OrgRules {
        budgets: parts.budgets,
        policies: parts.policies,
        rate_limits: parts.rate_limits,
        prices: PriceBooks::build(catalogs, parts.overrides),
    }
}

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;
