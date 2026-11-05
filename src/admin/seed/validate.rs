//! Checks every reference and value in a seed before anything is written.

use std::{collections::HashSet, path::Path};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{
    SeedError,
    raw::{
        RawBudget, RawDeveloper, RawKey, RawMembership, RawOrg, RawPolicy, RawPriceOverride,
        RawRates, RawSeed, RawTeam, Scope,
    },
};
use crate::{
    admin::{BudgetLimit, LimitError, NewDeveloper},
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::{PriceOverride, Rates},
};

const SHA256_HEX_LEN: usize = 64;

/// A seed whose references and values have all been checked.
#[derive(Debug)]
pub struct Seed {
    pub(super) orgs: Vec<OrgEntry>,
    pub(super) teams: Vec<TeamEntry>,
    pub(super) developers: Vec<DeveloperEntry>,
    pub(super) memberships: Vec<MembershipEntry>,
    pub(super) keys: Vec<KeyEntry>,
    pub(super) budgets: Vec<BudgetEntry>,
    pub(super) policies: Vec<PolicyEntry>,
    pub(super) price_overrides: Vec<OverrideEntry>,
}

#[derive(Debug)]
pub(super) struct OrgEntry {
    pub(super) entry: String,
    pub(super) slug: String,
    pub(super) name: String,
}

#[derive(Debug)]
pub(super) struct TeamEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) slug: String,
    pub(super) name: String,
}

#[derive(Debug)]
pub(super) struct DeveloperEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) developer: NewDeveloper,
}

#[derive(Debug)]
pub(super) struct MembershipEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) team: String,
    pub(super) developer: String,
}

/// No `Debug` derive: holds a key hash.
pub(super) struct KeyEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) team: String,
    pub(super) developer: String,
    pub(super) label: String,
    pub(super) sha256: [u8; 32],
}

impl std::fmt::Debug for KeyEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyEntry")
            .field("entry", &self.entry)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(super) enum TargetRef {
    Org,
    Team(String),
    TeamDefaultDeveloper(String),
    Developer { team: String, developer: String },
}

#[derive(Debug)]
pub(super) struct BudgetEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) target: TargetRef,
    pub(super) period: Period,
    pub(super) limit: BudgetLimit,
    pub(super) effective_from: Option<OffsetDateTime>,
}

#[derive(Debug)]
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

#[derive(Debug)]
pub(super) struct OverrideEntry {
    pub(super) entry: String,
    pub(super) org: String,
    pub(super) provider: String,
    pub(super) model: Option<String>,
    pub(super) rates: Option<Rates>,
    pub(super) discount_ppm: i64,
    pub(super) effective_from: Option<OffsetDateTime>,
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
                format!("developer \"{developer}\" is not in org \"{org}\""),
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
                format!("developer \"{dev}\" has no membership in team \"{team}\""),
            ))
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

    /// Parses seed text and checks every reference and value.
    ///
    /// # Errors
    /// Malformed TOML or an unknown field ([`SeedError::Parse`]), or an entry
    /// that refers to something not in the seed or holds a bad value
    /// ([`SeedError::Invalid`], naming the entry).
    pub fn parse(source: &str) -> Result<Self, SeedError> {
        let raw: RawSeed =
            toml::from_str(source).map_err(|error| SeedError::parse(source, &error))?;
        let mut known = Known::default();
        let orgs = validate_orgs(&mut known, raw.orgs)?;
        let teams = validate_teams(&mut known, raw.teams)?;
        let developers = validate_developers(&mut known, raw.developers)?;
        let memberships = validate_memberships(&mut known, raw.memberships)?;
        let mut hashes = HashSet::new();
        let keys = raw
            .keys
            .into_iter()
            .enumerate()
            .map(|(index, key)| validate_key(&known, &mut hashes, index, key))
            .collect::<Result<_, _>>()?;
        let budgets = raw
            .budgets
            .into_iter()
            .enumerate()
            .map(|(index, budget)| validate_budget(&known, index, budget))
            .collect::<Result<_, _>>()?;
        let policies = raw
            .policies
            .into_iter()
            .enumerate()
            .map(|(index, policy)| validate_policy(&known, index, policy))
            .collect::<Result<_, _>>()?;
        let price_overrides = raw
            .price_overrides
            .into_iter()
            .enumerate()
            .map(|(index, entry)| validate_override(&known, index, entry))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            orgs,
            teams,
            developers,
            memberships,
            keys,
            budgets,
            policies,
            price_overrides,
        })
    }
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
        let entry = format!("developers[{index}] ({}/{})", developer.org, developer.slug);
        known.org(&entry, &developer.org)?;
        let fresh = known
            .developers
            .insert((developer.org.clone(), developer.slug.clone()));
        unique(fresh, &entry, "the developer")?;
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

fn validate_memberships(
    known: &mut Known,
    memberships: Vec<RawMembership>,
) -> Result<Vec<MembershipEntry>, SeedError> {
    let mut entries = Vec::new();
    for (index, membership) in memberships.into_iter().enumerate() {
        let RawMembership {
            org,
            team,
            developer,
        } = membership;
        let entry = format!("memberships[{index}] ({org}/{team}/{developer})");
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

pub(super) fn validate_key(
    known: &Known,
    hashes: &mut HashSet<[u8; 32]>,
    index: usize,
    key: RawKey,
) -> Result<KeyEntry, SeedError> {
    let entry = format!(
        "keys[{index}] ({}/{}/{} {})",
        key.org, key.team, key.developer, key.label
    );
    known.org(&entry, &key.org)?;
    known.membership(&entry, &key.org, &key.team, &key.developer)?;
    let sha256 = parse_sha256(&key.key_sha256)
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
        org: key.org,
        team: key.team,
        developer: key.developer,
        label: key.label,
        sha256,
    })
}

pub(super) fn parse_sha256(hex_text: &str) -> Option<[u8; 32]> {
    if hex_text.len() != SHA256_HEX_LEN {
        return None;
    }
    let bytes = hex::decode(hex_text).ok()?;
    bytes.try_into().ok()
}

pub(super) fn validate_budget(
    known: &Known,
    index: usize,
    budget: RawBudget,
) -> Result<BudgetEntry, SeedError> {
    let RawBudget {
        org,
        scope,
        team,
        developer,
        period,
        limit_usd,
        limit_tokens,
        effective_from,
    } = budget;
    let target_label = [Some(org.as_str()), team.as_deref(), developer.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("/");
    let entry = format!(
        "budgets[{index}] ({target_label} {} {})",
        scope.as_str(),
        period.as_str()
    );
    known.org(&entry, &org)?;
    let target = match (scope, team, developer) {
        (Scope::Org, None, None) => TargetRef::Org,
        (Scope::Org, _, _) => {
            return Err(invalid(&entry, "an org budget takes no team or developer"));
        }
        (Scope::Team | Scope::TeamDefaultDeveloper, Some(team), None) => {
            known.team(&entry, &org, &team)?;
            if scope == Scope::Team {
                TargetRef::Team(team)
            } else {
                TargetRef::TeamDefaultDeveloper(team)
            }
        }
        (Scope::Team | Scope::TeamDefaultDeveloper, _, _) => {
            return Err(invalid(
                &entry,
                format!("a {} budget needs a team and no developer", scope.as_str()),
            ));
        }
        (Scope::Developer, Some(team), Some(developer)) => {
            known.membership(&entry, &org, &team, &developer)?;
            TargetRef::Developer { team, developer }
        }
        (Scope::Developer, _, _) => {
            return Err(invalid(
                &entry,
                "a developer budget needs a team and a developer",
            ));
        }
    };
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

pub(super) fn validate_policy(
    known: &Known,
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
        on_unknown_model: policy.on_unknown_model,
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

#[cfg(test)]
#[path = "validate_tests.rs"]
mod tests;
