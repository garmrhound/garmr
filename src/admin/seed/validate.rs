//! Checks every reference and value in a seed before anything is written.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[cfg(feature = "mcp")]
use super::raw::{McpGrantKind, McpGrantScope, RawMcpGrant};
use super::{
    SeedError,
    raw::{
        RawBudget, RawDeveloper, RawKey, RawMembership, RawOrg, RawPolicy, RawPriceOverride,
        RawRateLimit, RawRateLimitScope, RawRates, RawSeed, RawTeam,
    },
};
#[cfg(feature = "mcp")]
use crate::mcp::{
    grants::{McpTarget, TargetKind},
    uri::ResourceGrant,
};
use crate::{
    admin::{
        BudgetLimit, LimitError, NewDeveloper, RateLimitMeasure, RateLimitMeasureError, Scope,
    },
    alias::{Deprecation, MEMBER_KEY, MEMBERS_TABLE, ON_UNPRICED_MODEL, SCOPE_MEMBER, Spellings},
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::{PriceOverride, Rates},
};

const SHA256_HEX_LEN: usize = 64;
/// What a membership or key says when it names no member.
const NEEDS_A_MEMBER: &str = "needs a member";

/// The entry a refusal about the whole file is reported against.
const WHOLE_SEED: &str = "seed";

#[cfg(not(feature = "mcp"))]
const MCP_GRANTS_DISABLED: &str = "[[mcp_grants]] requires the `mcp` Cargo feature, which is \
     not enabled in this build. Rebuild with `--features mcp` or remove the [[mcp_grants]] \
     entries";

#[cfg(feature = "mcp")]
const MAX_GRANT_NAME_CHARS: usize = 2048;

/// A seed whose references and values have all been checked.
#[derive(Debug)]
pub struct Seed {
    pub(super) orgs: Vec<OrgEntry>,
    pub(super) teams: Vec<TeamEntry>,
    pub(super) developers: Vec<DeveloperEntry>,
    pub(super) memberships: Vec<MembershipEntry>,
    pub(super) keys: Vec<KeyEntry>,
    pub(super) budgets: Vec<BudgetEntry>,
    pub(super) rate_limits: Vec<RateLimitEntry>,
    pub(super) policies: Vec<PolicyEntry>,
    pub(super) price_overrides: Vec<OverrideEntry>,
    #[cfg(feature = "mcp")]
    pub(super) mcp_grants: Vec<McpGrantEntry>,
    deprecations: Vec<Deprecation>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct OrgEntry {
    pub(super) entry: String,
    pub(super) slug: String,
    pub(super) name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TeamEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) slug: String,
    pub(super) name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct DeveloperEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) developer: NewDeveloper,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct MembershipEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) team: String,
    pub(super) developer: String,
}

/// No `Debug` derive: holds a key hash.
#[derive(PartialEq, Eq)]
pub(super) struct KeyEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) team: String,
    pub(super) developer: String,
    pub(super) label: String,
    pub(super) sha256: [u8; 32],
    pub(super) trusted: bool,
}

impl std::fmt::Debug for KeyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyEntry")
            .field("entry", &self.entry)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum TargetRef {
    Org,
    /// The org's template for first-sight end-user budgets (5b slice 3).
    EndUserPlan,
    Team(String),
    TeamDefaultDeveloper(String),
    Developer {
        team: String,
        developer: String,
    },
    Key {
        team: String,
        developer: String,
        label: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct BudgetEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) target: TargetRef,
    pub(super) period: Period,
    pub(super) limit: BudgetLimit,
    pub(super) effective_from: Option<OffsetDateTime>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum RateLimitTargetRef {
    Team(String),
    Developer {
        team: String,
        developer: String,
    },
    Key {
        team: String,
        developer: String,
        label: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RateLimitEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) target: RateLimitTargetRef,
    pub(super) limit: RateLimitMeasure,
    pub(super) effective_from: Option<OffsetDateTime>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PolicyEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) team: Option<String>,
    pub(super) on_store_unavailable: Option<StoreUnavailable>,
    pub(super) on_budget_exhausted: Option<BudgetExhausted>,
    pub(super) on_unknown_model: Option<UnknownModel>,
    pub(super) enforcement: Option<Enforcement>,
    pub(super) effective_from: Option<OffsetDateTime>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct OverrideEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) provider: String,
    pub(super) model: Option<String>,
    pub(super) rates: Option<Rates>,
    pub(super) discount_ppm: i64,
    pub(super) effective_from: Option<OffsetDateTime>,
}

#[cfg(feature = "mcp")]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum GrantPrincipalRef {
    Org,
    Team(String),
    Member(String),
    Key {
        team: String,
        developer: String,
        label: String,
    },
}

#[cfg(feature = "mcp")]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct McpGrantEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) principal: GrantPrincipalRef,
    pub(super) target: McpTarget,
}

pub(super) fn invalid(entry: &str, problem: impl Into<String>) -> SeedError {
    SeedError::Invalid {
        entry: shown(entry),
        problem: shown(&problem.into()),
    }
}

/// Longest message kept from seed text, in bytes after escaping.
const MAX_SHOWN: usize = 300;

/// `text` safe for a log line: control, space-lookalike, invisible, bidi,
/// filler, tag and private-use characters (the schema's
/// `garmr_is_display_text` list) are escaped, and the result is cut to
/// [`MAX_SHOWN`] bytes, ending in `…` if cut. Seed text is quoted in errors
/// before the schema has checked it.
pub(super) fn shown(text: &str) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{a0}' | '\u{ad}' | '\u{34f}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}'..='\u{891}' | '\u{8e2}' | '\u{115f}'..='\u{1160}' | '\u{1680}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180e}' | '\u{2000}'..='\u{200f}' | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{206f}' | '\u{2800}' | '\u{3000}' | '\u{3164}' | '\u{e000}'..='\u{f8ff}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' | '\u{13430}'..='\u{1343f}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}')
    };
    let mut out = String::new();
    for c in text.chars() {
        let piece = if hidden(c) {
            c.escape_unicode().to_string()
        } else {
            c.to_string()
        };
        if out.len() + piece.len() > MAX_SHOWN {
            out.push('…');
            break;
        }
        out.push_str(&piece);
    }
    out
}

/// The slugs defined so far, to check references against.
#[derive(Default)]
pub(super) struct Known {
    pub(super) orgs: HashSet<String>,
    pub(super) teams: HashSet<(String, String)>,
    pub(super) developers: HashSet<(String, String)>,
    pub(super) memberships: HashSet<(String, String, String)>,
    pub(super) keys: HashMap<(String, String, String, String), usize>,
}

impl Known {
    fn org(&self, entry: &str, org: &str) -> Result<(), SeedError> {
        if self.orgs.contains(org) {
            Ok(())
        } else {
            Err(invalid(entry, format!("org \"{org}\" is not in the seed")))
        }
    }

    fn team(&self, entry: &str, org: &str, team: &str) -> Result<(), SeedError> {
        if self.teams.contains(&(org.to_owned(), team.to_owned())) {
            Ok(())
        } else {
            Err(invalid(
                entry,
                format!("team \"{team}\" is not in org \"{org}\""),
            ))
        }
    }

    fn developer(&self, entry: &str, org: &str, developer: &str) -> Result<(), SeedError> {
        if self
            .developers
            .contains(&(org.to_owned(), developer.to_owned()))
        {
            Ok(())
        } else {
            Err(invalid(
                entry,
                format!("member \"{developer}\" is not in org \"{org}\""),
            ))
        }
    }

    fn membership(&self, entry: &str, org: &str, team: &str, dev: &str) -> Result<(), SeedError> {
        let key = (org.to_owned(), team.to_owned(), dev.to_owned());
        if self.memberships.contains(&key) {
            Ok(())
        } else {
            Err(invalid(
                entry,
                format!("member \"{dev}\" has no membership in team \"{team}\""),
            ))
        }
    }

    fn key(
        &self,
        entry: &str,
        org: &str,
        team: &str,
        dev: &str,
        label: &str,
    ) -> Result<(), SeedError> {
        let count = self
            .keys
            .get(&(
                org.to_owned(),
                team.to_owned(),
                dev.to_owned(),
                label.to_owned(),
            ))
            .copied()
            .unwrap_or(0);
        match count {
            0 => Err(invalid(
                entry,
                format!("key \"{label}\" is not in membership \"{team}/{dev}\""),
            )),
            1 => Ok(()),
            _ => Err(invalid(
                entry,
                format!(
                    "key \"{label}\" is ambiguous: more than one key in \"{team}/{dev}\" has that \
                     label"
                ),
            )),
        }
    }
}

impl Seed {
    /// Reads and validates the seed file at `path`.
    ///
    /// # Errors
    /// The file can't be read, or [`Seed::parse`] rejects it.
    pub fn load(path: &Path) -> Result<Self, SeedError> {
        let source = std::fs::read_to_string(path).map_err(|source| SeedError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&source)
    }

    /// Parses seed text and checks every reference and value. A renamed name
    /// written the old way is read (see [`Seed::deprecations`]).
    ///
    /// # Errors
    /// Malformed TOML or an unknown field ([`SeedError::Parse`]), or an entry
    /// that refers to something not in the seed, holds a bad value, or spells
    /// a renamed name both ways ([`SeedError::Invalid`], naming the entry, or
    /// `seed` when the two spellings are in different entries).
    pub fn parse(source: &str) -> Result<Self, SeedError> {
        let raw: RawSeed =
            toml::from_str(source).map_err(|error| SeedError::parse(source, &error))?;
        #[cfg(not(feature = "mcp"))]
        if raw.mcp_grants.is_some() {
            return Err(invalid(WHOLE_SEED, MCP_GRANTS_DISABLED));
        }
        let mut spellings = Spellings::default();
        let mut known = Known::default();
        let orgs = validate_orgs(&mut known, raw.orgs)?;
        let teams = validate_teams(&mut known, raw.teams)?;
        let members = spellings
            .pick(MEMBERS_TABLE, raw.members, raw.developers)
            .map_err(|rename| invalid(WHOLE_SEED, rename.both))?;
        let developers = validate_developers(&mut known, members.unwrap_or_default())?;
        let memberships = validate_memberships(&mut known, &mut spellings, raw.memberships)?;
        let mut hashes = HashSet::new();
        let keys = each(raw.keys, |index, key| {
            validate_key(&known, &mut hashes, &mut spellings, index, key)
        })?;
        for key in &keys {
            *known
                .keys
                .entry((
                    key.org.clone(),
                    key.team.clone(),
                    key.developer.clone(),
                    key.label.clone(),
                ))
                .or_insert(0) += 1;
        }
        let budgets = each(raw.budgets, |index, budget| {
            validate_budget(&known, &mut spellings, index, budget)
        })?;
        refuse_repeated_budgets(&budgets)?;
        let rate_limits = each(raw.rate_limits, |index, rate_limit| {
            validate_rate_limit(&known, &mut spellings, index, rate_limit)
        })?;
        let policies = each(raw.policies, |index, policy| {
            validate_policy(&known, &mut spellings, index, policy)
        })?;
        let price_overrides = each(raw.price_overrides, |index, entry| {
            validate_override(&known, index, entry)
        })?;
        #[cfg(feature = "mcp")]
        let mcp_grants = {
            let mut seen = HashSet::new();
            each(raw.mcp_grants, |index, grant| {
                validate_mcp_grant(&known, &mut seen, index, grant)
            })?
        };
        let deprecations = spellings
            .finish()
            .map_err(|rename| invalid(WHOLE_SEED, rename.both))?;
        Ok(Self {
            orgs,
            teams,
            developers,
            memberships,
            keys,
            budgets,
            rate_limits,
            policies,
            price_overrides,
            #[cfg(feature = "mcp")]
            mcp_grants,
            deprecations,
        })
    }

    /// The old spellings the file used, one notice for each renamed name in
    /// the order it first appeared. Parsing logs nothing: the caller shows
    /// them.
    #[must_use]
    pub fn deprecations(&self) -> &[Deprecation] {
        &self.deprecations
    }

    /// Each `[[mcp_grants]]` entry label and its target MCP server slug, in
    /// file order. Never exposes grant names or resource URIs.
    #[cfg(feature = "mcp")]
    pub fn mcp_grant_servers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.mcp_grants
            .iter()
            .map(|grant| (grant.entry.as_str(), grant.target.server.as_str()))
    }
}

/// `check` applied to every entry, with its index in the file.
fn each<R, T>(
    entries: Vec<R>,
    mut check: impl FnMut(usize, R) -> Result<T, SeedError>,
) -> Result<Vec<T>, SeedError> {
    entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| check(index, entry))
        .collect()
}

/// Fails if `inserted` is false: the entry repeats an earlier one.
fn unique(inserted: bool, entry: &str, what: &str) -> Result<(), SeedError> {
    if inserted {
        Ok(())
    } else {
        Err(invalid(entry, format!("{what} appears twice in the seed")))
    }
}

fn validate_orgs(known: &mut Known, orgs: Vec<RawOrg>) -> Result<Vec<OrgEntry>, SeedError> {
    let mut entries = Vec::new();
    for (index, org) in orgs.into_iter().enumerate() {
        let entry = format!("orgs[{index}] ({})", org.slug);
        unique(known.orgs.insert(org.slug.clone()), &entry, "the org")?;
        entries.push(OrgEntry {
            entry,
            slug: org.slug,
            name: org.name,
        });
    }
    Ok(entries)
}

fn validate_teams(known: &mut Known, teams: Vec<RawTeam>) -> Result<Vec<TeamEntry>, SeedError> {
    let mut entries = Vec::new();
    for (index, team) in teams.into_iter().enumerate() {
        let entry = format!("teams[{index}] ({}/{})", team.org, team.slug);
        known.org(&entry, &team.org)?;
        let fresh = known.teams.insert((team.org.clone(), team.slug.clone()));
        unique(fresh, &entry, "the team")?;
        entries.push(TeamEntry {
            entry,
            org: team.org,
            slug: team.slug,
            name: team.name,
        });
    }
    Ok(entries)
}

fn validate_developers(
    known: &mut Known,
    developers: Vec<RawDeveloper>,
) -> Result<Vec<DeveloperEntry>, SeedError> {
    let mut entries = Vec::new();
    for (index, developer) in developers.into_iter().enumerate() {
        let entry = format!("members[{index}] ({}/{})", developer.org, developer.slug);
        known.org(&entry, &developer.org)?;
        let fresh = known
            .developers
            .insert((developer.org.clone(), developer.slug.clone()));
        unique(fresh, &entry, "the member")?;
        entries.push(DeveloperEntry {
            entry,
            org: developer.org,
            developer: NewDeveloper {
                slug: developer.slug,
                display_name: developer.display_name,
                email: developer.email,
            },
        });
    }
    Ok(entries)
}

/// A member's slot in an entry label: the slug, or `?` when the entry names
/// none (or names it twice).
fn shown_member(member: Option<&str>) -> &str {
    member.unwrap_or("?")
}

fn membership_label(index: usize, org: &str, team: &str, member: Option<&str>) -> String {
    format!(
        "memberships[{index}] ({org}/{team}/{})",
        shown_member(member)
    )
}

fn validate_memberships(
    known: &mut Known,
    spellings: &mut Spellings,
    memberships: Vec<RawMembership>,
) -> Result<Vec<MembershipEntry>, SeedError> {
    let mut entries = Vec::new();
    for (index, membership) in memberships.into_iter().enumerate() {
        let RawMembership {
            org,
            team,
            member,
            developer,
        } = membership;
        let member = spellings
            .pick(MEMBER_KEY, member, developer)
            .map_err(|rename| invalid(&membership_label(index, &org, &team, None), rename.both))?;
        let entry = membership_label(index, &org, &team, member.as_deref());
        let Some(developer) = member else {
            return Err(invalid(&entry, NEEDS_A_MEMBER));
        };
        known.org(&entry, &org)?;
        known.team(&entry, &org, &team)?;
        known.developer(&entry, &org, &developer)?;
        let fresh = known
            .memberships
            .insert((org.clone(), team.clone(), developer.clone()));
        unique(fresh, &entry, "the membership")?;
        entries.push(MembershipEntry {
            entry,
            org,
            team,
            developer,
        });
    }
    Ok(entries)
}

fn key_label(index: usize, org: &str, team: &str, member: Option<&str>, label: &str) -> String {
    format!(
        "keys[{index}] ({org}/{team}/{} {label})",
        shown_member(member)
    )
}

pub(super) fn validate_key(
    known: &Known,
    hashes: &mut HashSet<[u8; 32]>,
    spellings: &mut Spellings,
    index: usize,
    key: RawKey,
) -> Result<KeyEntry, SeedError> {
    let RawKey {
        org,
        team,
        member,
        developer,
        label,
        key_sha256,
        trusted,
    } = key;
    let member = spellings
        .pick(MEMBER_KEY, member, developer)
        .map_err(|rename| invalid(&key_label(index, &org, &team, None, &label), rename.both))?;
    let entry = key_label(index, &org, &team, member.as_deref(), &label);
    let Some(developer) = member else {
        return Err(invalid(&entry, NEEDS_A_MEMBER));
    };
    known.org(&entry, &org)?;
    known.membership(&entry, &org, &team, &developer)?;
    let sha256 = parse_sha256(&key_sha256)
        .ok_or_else(|| invalid(&entry, "key_sha256 must be 64 hex characters"))?;
    if sha256 == [0; 32] {
        return Err(invalid(
            &entry,
            "key_sha256 is the example placeholder; use the hash `garmr keygen` prints",
        ));
    }
    unique(hashes.insert(sha256), &entry, "the key_sha256")?;
    Ok(KeyEntry {
        entry,
        org,
        team,
        developer,
        label,
        sha256,
        trusted,
    })
}

pub(super) fn parse_sha256(hex_text: &str) -> Option<[u8; 32]> {
    if hex_text.len() != SHA256_HEX_LEN {
        return None;
    }
    let bytes = hex::decode(hex_text).ok()?;
    bytes.try_into().ok()
}

fn budget_label(
    index: usize,
    org: &str,
    team: Option<&str>,
    member: Option<&str>,
    scope: Scope,
    period: Period,
) -> String {
    let target = [Some(org), team, member]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("/");
    format!(
        "budgets[{index}] ({target} {} {})",
        scope.label(),
        period.as_str()
    )
}

/// What a budget of `scope` applies to, checked against the seed.
fn budget_target(
    known: &Known,
    entry: &str,
    org: &str,
    scope: Scope,
    team: Option<String>,
    member: Option<String>,
    key: Option<String>,
) -> Result<TargetRef, SeedError> {
    match (scope, team, member, key) {
        (Scope::Org, None, None, None) => Ok(TargetRef::Org),
        (Scope::Org, _, _, _) => Err(invalid(entry, "an org budget takes no team, member or key")),
        (Scope::Team | Scope::TeamDefaultMember, Some(team), None, None) => {
            known.team(entry, org, &team)?;
            Ok(if scope == Scope::Team {
                TargetRef::Team(team)
            } else {
                TargetRef::TeamDefaultDeveloper(team)
            })
        }
        (Scope::Team | Scope::TeamDefaultMember, _, _, _) => Err(invalid(
            entry,
            format!(
                "a {} budget needs a team and no member or key",
                scope.label()
            ),
        )),
        (Scope::Member, Some(team), Some(developer), None) => {
            known.membership(entry, org, &team, &developer)?;
            Ok(TargetRef::Developer { team, developer })
        }
        (Scope::Member, _, _, _) => Err(invalid(
            entry,
            "a member budget needs a team and a member, and no key",
        )),
        (Scope::Key, Some(team), Some(developer), Some(label)) => {
            known.key(entry, org, &team, &developer, &label)?;
            Ok(TargetRef::Key {
                team,
                developer,
                label,
            })
        }
        (Scope::Key, _, _, _) => Err(invalid(
            entry,
            "a key budget needs a team, a member and a key",
        )),
        (Scope::EndUserPlan, None, None, None) => Ok(TargetRef::EndUserPlan),
        (Scope::EndUserPlan, _, _, _) => Err(invalid(
            entry,
            "an end_user_plan budget takes no team, member or key",
        )),
        (Scope::EndUser, _, _, _) => Err(invalid(
            entry,
            "an end_user budget is made from the org's end_user_plan on first sight, never seeded",
        )),
    }
}

pub(super) fn validate_budget(
    known: &Known,
    spellings: &mut Spellings,
    index: usize,
    budget: RawBudget,
) -> Result<BudgetEntry, SeedError> {
    let RawBudget {
        org,
        scope,
        team,
        member,
        developer,
        key,
        period,
        limit_usd,
        limit_tokens,
        effective_from,
    } = budget;
    let scope = scope.resolve_noting(spellings);
    let member = spellings
        .pick(MEMBER_KEY, member, developer)
        .map_err(|rename| {
            let entry = budget_label(index, &org, team.as_deref(), Some("?"), scope, period);
            invalid(&entry, rename.both)
        })?;
    let entry = budget_label(
        index,
        &org,
        team.as_deref(),
        member.as_deref(),
        scope,
        period,
    );
    known.org(&entry, &org)?;
    let target = budget_target(known, &entry, &org, scope, team, member, key)?;
    let micros = limit_usd
        .as_deref()
        .map(Micros::parse_usd)
        .transpose()
        .map_err(|error| invalid(&entry, format!("limit_usd: {error}")))?;
    let limit = BudgetLimit::new(micros, limit_tokens).map_err(|error| match error {
        LimitError::NoMeasure => invalid(&entry, "a budget needs limit_usd or limit_tokens"),
        other => invalid(&entry, other.to_string()),
    })?;
    Ok(BudgetEntry {
        effective_from: effective_from
            .map(|at| parse_datetime(&entry, &at))
            .transpose()?,
        entry,
        org,
        target,
        period,
        limit,
    })
}

/// Refuses a second budget for one org, target, period and start. Budget
/// versions replace each other whole, so the later of two such entries
/// would silently drop every limit the earlier one set (a dollar cap
/// beside a token cap, say), whatever the operator meant.
fn refuse_repeated_budgets(budgets: &[BudgetEntry]) -> Result<(), SeedError> {
    let mut seen = HashMap::new();
    for budget in budgets {
        let key = (
            budget.org.as_str(),
            &budget.target,
            budget.period,
            budget.effective_from,
        );
        if let Some(first) = seen.insert(key, budget.entry.as_str()) {
            return Err(invalid(
                &budget.entry,
                format!(
                    "has the same org, target, period and effective_from as {first}; \
                     a later budget replaces every limit of the earlier one, so put \
                     both limits in one entry"
                ),
            ));
        }
    }
    Ok(())
}

/// The unpriced-model policy a seed names, noting which spellings of the
/// key and the value were used.
fn unpriced_policy(
    spellings: &mut Spellings,
    entry: &str,
    policy: &RawPolicy,
) -> Result<Option<UnknownModel>, SeedError> {
    let input = spellings
        .pick(
            ON_UNPRICED_MODEL,
            policy.on_unpriced_model,
            policy.on_unknown_model,
        )
        .map_err(|rename| invalid(entry, rename.both))?;
    Ok(input.map(|input| input.resolve_noting(spellings)))
}

fn validate_rate_limit(
    known: &Known,
    spellings: &mut Spellings,
    index: usize,
    raw: RawRateLimit,
) -> Result<RateLimitEntry, SeedError> {
    let entry = format!("rate_limits[{index}]");
    known.org(&entry, &raw.org)?;
    known.team(&entry, &raw.org, &raw.team)?;
    let member = spellings
        .pick(MEMBER_KEY, raw.member, raw.developer)
        .map_err(|rename| invalid(&entry, rename.both))?;
    let target = match (raw.scope, member, raw.key) {
        (RawRateLimitScope::Team, None, None) => RateLimitTargetRef::Team(raw.team),
        (RawRateLimitScope::Member, Some(dev), None) => {
            known.membership(&entry, &raw.org, &raw.team, &dev)?;
            RateLimitTargetRef::Developer {
                team: raw.team,
                developer: dev,
            }
        }
        (RawRateLimitScope::Developer, Some(dev), None) => {
            spellings.saw(SCOPE_MEMBER, true);
            known.membership(&entry, &raw.org, &raw.team, &dev)?;
            RateLimitTargetRef::Developer {
                team: raw.team,
                developer: dev,
            }
        }
        (RawRateLimitScope::Key, Some(dev), Some(label)) => {
            known.key(&entry, &raw.org, &raw.team, &dev, &label)?;
            RateLimitTargetRef::Key {
                team: raw.team,
                developer: dev,
                label,
            }
        }
        _ => {
            return Err(invalid(
                &entry,
                "scope team takes team only; member takes team and member; key takes team, \
                 member and key",
            ));
        }
    };
    let limit =
        RateLimitMeasure::new(raw.requests_per_minute, raw.tokens_per_minute).map_err(|error| {
            match error {
                RateLimitMeasureError::NoMeasure => invalid(
                    &entry,
                    "needs requests_per_minute, tokens_per_minute, or both",
                ),
                RateLimitMeasureError::Requests => invalid(&entry, error.to_string()),
                RateLimitMeasureError::Tokens => invalid(&entry, error.to_string()),
            }
        })?;
    let effective_from = raw
        .effective_from
        .as_ref()
        .map(|dt| parse_datetime(&entry, dt))
        .transpose()?;
    Ok(RateLimitEntry {
        entry,
        org: raw.org,
        target,
        limit,
        effective_from,
    })
}

pub(super) fn validate_policy(
    known: &Known,
    spellings: &mut Spellings,
    index: usize,
    policy: RawPolicy,
) -> Result<PolicyEntry, SeedError> {
    let entry = match &policy.team {
        Some(team) => format!("policies[{index}] ({}/{team})", policy.org),
        None => format!("policies[{index}] ({})", policy.org),
    };
    known.org(&entry, &policy.org)?;
    if let Some(team) = &policy.team {
        known.team(&entry, &policy.org, team)?;
    }
    let on_unknown_model = unpriced_policy(spellings, &entry, &policy)?;
    Ok(PolicyEntry {
        effective_from: policy
            .effective_from
            .map(|at| parse_datetime(&entry, &at))
            .transpose()?,
        entry,
        org: policy.org,
        team: policy.team,
        on_store_unavailable: policy.on_store_unavailable,
        on_budget_exhausted: policy.on_budget_exhausted,
        on_unknown_model,
        enforcement: policy.enforcement,
    })
}

pub(super) fn validate_override(
    known: &Known,
    index: usize,
    raw: RawPriceOverride,
) -> Result<OverrideEntry, SeedError> {
    let entry = format!(
        "price_overrides[{index}] ({} {})",
        raw.org,
        raw.model.as_deref().unwrap_or("every model")
    );
    known.org(&entry, &raw.org)?;
    let provider = raw
        .provider
        .unwrap_or_else(|| crate::provider::ANTHROPIC.to_owned());
    if !crate::provider::is_valid(&provider) {
        return Err(invalid(
            &entry,
            format!("provider \"{provider}\" is not a valid provider name"),
        ));
    }
    let rates = raw
        .rates_usd_per_mtok
        .map(|rates| parse_rates(&entry, &rates))
        .transpose()?;
    PriceOverride::check_terms(rates.as_ref(), raw.discount_ppm)
        .map_err(|error| invalid(&entry, error.to_string()))?;
    Ok(OverrideEntry {
        effective_from: raw
            .effective_from
            .map(|at| parse_datetime(&entry, &at))
            .transpose()?,
        entry,
        org: raw.org,
        provider,
        model: raw.model,
        rates,
        discount_ppm: raw.discount_ppm,
    })
}

/// Seed rates are dollars per million tokens, such as `"4.00"`; stored as
/// micro-dollars per million tokens.
pub(super) fn parse_rates(entry: &str, rates: &RawRates) -> Result<Rates, SeedError> {
    let parse = |name: &str, text: &str| {
        Micros::parse_usd(text)
            .map_err(|error| invalid(entry, format!("rates_usd_per_mtok.{name}: {error}")))
    };
    Ok(Rates {
        input: parse("input", &rates.input)?,
        output: parse("output", &rates.output)?,
        cache_write_5m: parse("cache_write_5m", &rates.cache_write_5m)?,
        cache_write_1h: parse("cache_write_1h", &rates.cache_write_1h)?,
        cache_read: parse("cache_read", &rates.cache_read)?,
    })
}

/// A TOML date-time with an offset, such as `2026-11-01T00:00:00Z`.
pub(super) fn parse_datetime(
    entry: &str,
    at: &toml::value::Datetime,
) -> Result<OffsetDateTime, SeedError> {
    OffsetDateTime::parse(&at.to_string(), &Rfc3339).map_err(|_| {
        invalid(
            entry,
            "effective_from needs a date, time and UTC offset, such as 2026-11-01T00:00:00Z",
        )
    })
}

#[cfg(feature = "mcp")]
fn mcp_grant_label(
    index: usize,
    org: &str,
    team: Option<&str>,
    member: Option<&str>,
    key: Option<&str>,
    scope: McpGrantScope,
) -> String {
    let target = [Some(org), team, member, key]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("/");
    format!("mcp_grants[{index}] ({target} {})", scope.as_str())
}

#[cfg(feature = "mcp")]
fn mcp_grant_principal(
    known: &Known,
    entry: &str,
    org: &str,
    scope: McpGrantScope,
    team: Option<String>,
    member: Option<String>,
    key: Option<String>,
) -> Result<GrantPrincipalRef, SeedError> {
    match (scope, team, member, key) {
        (McpGrantScope::Org, None, None, None) => Ok(GrantPrincipalRef::Org),
        (McpGrantScope::Org, _, _, _) => {
            Err(invalid(entry, "an org grant takes no team, member or key"))
        }
        (McpGrantScope::Team, Some(team), None, None) => {
            known.team(entry, org, &team)?;
            Ok(GrantPrincipalRef::Team(team))
        }
        (McpGrantScope::Team, _, _, _) => Err(invalid(
            entry,
            "a team grant needs a team and no member or key",
        )),
        (McpGrantScope::Member, None, Some(developer), None) => {
            known.developer(entry, org, &developer)?;
            Ok(GrantPrincipalRef::Member(developer))
        }
        (McpGrantScope::Member, _, _, _) => Err(invalid(
            entry,
            "a member grant needs a member and no team or key",
        )),
        (McpGrantScope::Key, Some(team), Some(developer), Some(label)) => {
            known.membership(entry, org, &team, &developer)?;
            known.key(entry, org, &team, &developer, &label)?;
            Ok(GrantPrincipalRef::Key {
                team,
                developer,
                label,
            })
        }
        (McpGrantScope::Key, _, _, _) => {
            Err(invalid(entry, "a key grant needs a team, member and key"))
        }
    }
}

#[cfg(feature = "mcp")]
type SeenMcpGrant = (String, GrantPrincipalRef, McpTarget);

#[cfg(feature = "mcp")]
fn validate_mcp_grant(
    known: &Known,
    seen: &mut HashSet<SeenMcpGrant>,
    index: usize,
    raw: RawMcpGrant,
) -> Result<McpGrantEntry, SeedError> {
    let entry = mcp_grant_label(
        index,
        &raw.org,
        raw.team.as_deref(),
        raw.member.as_deref(),
        raw.key.as_deref(),
        raw.scope,
    );
    known.org(&entry, &raw.org)?;
    let principal = mcp_grant_principal(
        known, &entry, &raw.org, raw.scope, raw.team, raw.member, raw.key,
    )?;

    if !crate::provider::is_valid(&raw.server) {
        return Err(invalid(
            &entry,
            "server must be 1–63 lowercase letters, digits and inner hyphens",
        ));
    }
    if matches!(raw.server.as_str(), "other" | "none") {
        return Err(invalid(&entry, "server slug is reserved"));
    }

    let name_len = raw.name.chars().count();
    if name_len == 0 || name_len > MAX_GRANT_NAME_CHARS || raw.name.trim() != raw.name {
        return Err(invalid(
            &entry,
            "name must be 1–2048 characters with no leading or trailing whitespace",
        ));
    }

    let kind = match raw.kind {
        McpGrantKind::All => TargetKind::All,
        McpGrantKind::Tool => TargetKind::Tool,
        McpGrantKind::Resource => TargetKind::Resource,
        McpGrantKind::Prompt => TargetKind::Prompt,
    };
    if kind == TargetKind::All && raw.name != "*" {
        return Err(invalid(&entry, "kind \"all\" requires name = \"*\""));
    }
    if matches!(kind, TargetKind::Tool | TargetKind::Prompt)
        && raw.name.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(invalid(&entry, "name must not contain control characters"));
    }
    let name = if kind == TargetKind::Resource && raw.name != "*" {
        let normalised = ResourceGrant::parse(&raw.name)
            .map_err(|error| invalid(&entry, format!("name: {error}")))?
            .normalised()
            .to_owned();
        if normalised.chars().count() > MAX_GRANT_NAME_CHARS {
            return Err(invalid(
                &entry,
                "name must be 1–2048 characters with no leading or trailing whitespace",
            ));
        }
        normalised
    } else {
        raw.name
    };
    let target = McpTarget::new(raw.server, kind, name);
    if !target.is_valid() {
        return Err(invalid(&entry, "malformed MCP allowlist target"));
    }
    let dedup = (raw.org.clone(), principal.clone(), target.clone());
    unique(seen.insert(dedup), &entry, "the grant")?;
    Ok(McpGrantEntry {
        entry,
        org: raw.org,
        principal,
        target,
    })
}

#[cfg(test)]
#[path = "validate_tests.rs"]
mod tests;
