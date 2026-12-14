//! Ephemeral mode's control plane: one dev identity with a daily cap, or a
//! seed file loaded into memory (`admin::seed`).
//!
//! **The dev key.** [`DEV_KEY_ENV`] (or its `_FILE`) pins it across
//! restarts, and must look like a key `garmr keygen` prints. Otherwise one
//! is generated at startup and shown once, on stderr, outside the JSON log
//! on stdout ([`DevKey::notice`]): log shippers that read stdout never
//! carry it, and no tracing event ever holds it.
//!
//! **The cap.** The dev member gets a daily budget of [`DEFAULT_DEV_DAILY`]
//! ($5), or [`DEV_DAILY_USD_ENV`], enforced strictly.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use time::UtcDateTime;
use uuid::Uuid;

use super::{ControlSnapshot, KeyRecord};
use crate::{
    admin::BudgetLimit,
    budget::rules::{BudgetVersion, OrgRules, PolicyVersion, Target},
    config::{ALLOW_EPHEMERAL_ENV, ConfigError, Secret, read_optional_secret},
    identity::{Identity, KEY_PREFIX, hash_key},
    keygen::GeneratedKey,
    money::Micros,
    period::Period,
    policy::Enforcement,
    pricing::{Catalogs, PriceBooks},
};

/// Pins the dev key: a gateway key from `garmr keygen`.
pub const DEV_KEY_ENV: &str = "GARMR_DEV_KEY";
/// The dev member's daily cap in dollars, such as `5` or `12.50`.
pub const DEV_DAILY_USD_ENV: &str = "GARMR_DEV_DAILY_USD";
/// A seed file to load into memory instead of the dev identity. Needs
/// [`ALLOW_EPHEMERAL_ENV`]`=1`. (Durable mode reads `[database] seed_file`.)
pub const SEED_FILE_ENV: &str = "GARMR_SEED_FILE";
/// The dev member's daily cap without [`DEV_DAILY_USD_ENV`]: $5.
pub const DEFAULT_DEV_DAILY: Micros = Micros::new(5_000_000);
/// The random part of a generated key: 32 bytes as hex.
const KEY_HEX_LEN: usize = 64;

/// The dev identity's names. Fixed: spend is per process anyway.
pub const DEV_SLUG: &str = "dev";
const DEV_ORG_ID: Uuid = Uuid::from_u128(0x6761_726d_7200_0000_0000_0000_0000_0001);
const DEV_TEAM_ID: Uuid = Uuid::from_u128(0x6761_726d_7200_0000_0000_0000_0000_0002);
const DEV_DEVELOPER_ID: Uuid = Uuid::from_u128(0x6761_726d_7200_0000_0000_0000_0000_0003);
const DEV_MEMBERSHIP_ID: Uuid = Uuid::from_u128(0x6761_726d_7200_0000_0000_0000_0000_0004);
const DEV_KEY_ID: Uuid = Uuid::from_u128(0x6761_726d_7200_0000_0000_0000_0000_0005);

/// Why the ephemeral settings were refused. Never holds a value read from
/// the environment.
#[derive(Debug, thiserror::Error)]
pub enum DevError {
    #[error(
        "{DEV_KEY_ENV} must be a gateway key as `garmr keygen` prints it: sk-garmr- and 64 hex \
         digits"
    )]
    BadKey,
    #[error(
        "{DEV_DAILY_USD_ENV} must be a dollar amount such as 5 or 12.50: at most six decimal \
         places, and at most $1,000,000,000"
    )]
    BadDailyLimit,
    #[error(
        "{SEED_FILE_ENV} loads a seed into memory, where spend is lost on restart: set \
         {ALLOW_EPHEMERAL_ENV}=1 to allow it, or set DATABASE_URL and use [database] seed_file"
    )]
    SeedNeedsOptIn,
    #[error("{SEED_FILE_ENV} is set but empty")]
    EmptySeedPath,
    #[error(
        "{SEED_FILE_ENV} replaces the dev identity: unset {DEV_KEY_ENV} and {DEV_DAILY_USD_ENV}, \
         and put keys and budgets in the seed"
    )]
    SeedWithDevSettings,
    #[error(
        "{0} applies only in ephemeral mode (no DATABASE_URL); with a database, use [database] \
         seed_file and the admin API"
    )]
    DurableMode(&'static str),
    #[error("cannot read {DEV_KEY_ENV}")]
    Secret(#[source] ConfigError),
}

/// What ephemeral mode's control plane is built from.
#[derive(Debug)]
pub enum EphemeralSource {
    /// The dev identity.
    Dev(DevSettings),
    /// A seed file, loaded into memory.
    Seed(PathBuf),
}

/// The dev identity's settings.
#[derive(Debug)]
pub struct DevSettings {
    /// The pinned key; `None`: generate one.
    pub key: Option<Secret>,
    pub daily_limit: Micros,
}

impl EphemeralSource {
    /// Reads [`SEED_FILE_ENV`], [`DEV_KEY_ENV`] and [`DEV_DAILY_USD_ENV`].
    ///
    /// # Errors
    /// A malformed key or cap, a seed without [`ALLOW_EPHEMERAL_ENV`]`=1`,
    /// or a seed alongside the dev settings.
    pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Self, DevError> {
        let key = read_optional_secret(&env, DEV_KEY_ENV).map_err(DevError::Secret)?;
        let daily = env(DEV_DAILY_USD_ENV);
        let Some(seed) = env(SEED_FILE_ENV) else {
            let key = key.map(checked_key).transpose()?;
            let daily_limit = daily
                .as_deref()
                .map_or(Ok(DEFAULT_DEV_DAILY), daily_limit)?;
            return Ok(Self::Dev(DevSettings { key, daily_limit }));
        };
        // Config load already refuses any value but `1`.
        if env(ALLOW_EPHEMERAL_ENV).as_deref() != Some("1") {
            return Err(DevError::SeedNeedsOptIn);
        }
        if seed.trim().is_empty() {
            return Err(DevError::EmptySeedPath);
        }
        if key.is_some() || daily.is_some() {
            return Err(DevError::SeedWithDevSettings);
        }
        Ok(Self::Seed(PathBuf::from(seed)))
    }
}

/// `key` if it has `garmr keygen`'s shape: the prefix and 256 random bits
/// as hex. Hand-made keys could be guessable, and only a plain SHA-256 of
/// the key is kept.
fn checked_key(key: Secret) -> Result<Secret, DevError> {
    let random = key
        .expose()
        .strip_prefix(KEY_PREFIX)
        .ok_or(DevError::BadKey)?;
    if random.len() == KEY_HEX_LEN && random.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(key)
    } else {
        Err(DevError::BadKey)
    }
}

/// The cap in dollars, exact, within what a budget may be.
fn daily_limit(text: &str) -> Result<Micros, DevError> {
    let micros = Micros::parse_usd(text).map_err(|_| DevError::BadDailyLimit)?;
    BudgetLimit::new(Some(micros), None).map_err(|_| DevError::BadDailyLimit)?;
    Ok(micros)
}

/// Refuses the ephemeral-only variables in durable mode, where they would
/// be silently ignored: the dev key, its cap, the seed path and the
/// ephemeral opt-in.
///
/// # Errors
/// [`DevError::DurableMode`] naming the first one set.
pub fn refuse_in_durable_mode(env: impl Fn(&str) -> Option<String>) -> Result<(), DevError> {
    let dev_key_file = format!("{DEV_KEY_ENV}_FILE");
    let set = [
        SEED_FILE_ENV,
        DEV_KEY_ENV,
        DEV_DAILY_USD_ENV,
        ALLOW_EPHEMERAL_ENV,
    ]
    .into_iter()
    .find(|name| env(name).is_some())
    .or_else(|| env(&dev_key_file).is_some().then_some(DEV_KEY_ENV));
    match set {
        Some(name) => Err(DevError::DurableMode(name)),
        None => Ok(()),
    }
}

/// The dev key: pinned by the operator, or generated now.
pub enum DevKey {
    Pinned(Secret),
    Generated(GeneratedKey),
}

impl DevKey {
    /// The pinned key if there is one, else a new one.
    ///
    /// # Errors
    /// The system random source failed.
    pub fn resolve(pinned: Option<Secret>) -> Result<Self, getrandom::Error> {
        match pinned {
            Some(key) => Ok(Self::Pinned(key)),
            None => GeneratedKey::generate().map(Self::Generated),
        }
    }

    /// The key's SHA-256, as the snapshot indexes it.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        match self {
            Self::Pinned(key) => hash_key(key.expose()),
            Self::Generated(key) => key.sha256(),
        }
    }

    /// Whether the key was generated (and must be shown once).
    #[must_use]
    pub fn is_generated(&self) -> bool {
        matches!(self, Self::Generated(_))
    }

    /// The text that shows a generated key once, for stderr only; `None`
    /// for a pinned key, which the operator already has.
    #[must_use]
    pub fn notice(&self, daily_limit: Micros) -> Option<String> {
        let Self::Generated(key) = self else {
            return None;
        };
        Some(format!(
            "garmr: ephemeral mode: keys, budgets and spend are in memory and lost on restart.\n\
             garmr: the dev key, shown only here and only once (set {DEV_KEY_ENV} to pin one), \
             with a ${daily_limit} daily cap:\n\n    {key}\n\n",
            key = key.key(),
        ))
    }
}

/// Redacted, so the key never lands in a log by accident.
impl std::fmt::Debug for DevKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pinned(_) => f.write_str("DevKey::Pinned(***)"),
            Self::Generated(_) => f.write_str("DevKey::Generated(***)"),
        }
    }
}

/// The dev identity: org, team and member `dev`, key label `dev`.
#[must_use]
pub fn dev_identity() -> Identity {
    Identity {
        key_id: DEV_KEY_ID,
        key_label: DEV_SLUG.to_owned(),
        membership_id: DEV_MEMBERSHIP_ID,
        org_id: DEV_ORG_ID,
        org: DEV_SLUG.to_owned(),
        team_id: DEV_TEAM_ID,
        team: DEV_SLUG.to_owned(),
        developer_id: DEV_DEVELOPER_ID,
        developer: DEV_SLUG.to_owned(),
    }
}

/// A snapshot with the dev key alone: its org prices every provider in
/// `catalogs` at catalog prices, and its member has a strict daily cap of
/// `daily_limit`.
#[must_use]
pub fn dev_snapshot(
    key_sha256: [u8; 32],
    daily_limit: Micros,
    catalogs: &Catalogs,
) -> ControlSnapshot {
    let identity = dev_identity();
    let rules = OrgRules {
        budgets: vec![BudgetVersion {
            target: Target::Developer(identity.membership_id),
            period: Period::Daily,
            limit_micros: Some(daily_limit),
            limit_tokens: None,
            #[cfg(feature = "mcp")]
            limit_tool_calls: None,
            enabled: true,
            effective_from: UtcDateTime::MIN,
        }],
        policies: vec![PolicyVersion {
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(Enforcement::Strict),
            effective_from: UtcDateTime::MIN,
        }],
        prices: PriceBooks::build(catalogs, HashMap::new()),
    };
    let org_id = identity.org_id;
    ControlSnapshot::new([KeyRecord {
        key_sha256,
        identity: Arc::new(identity),
        expires_at: None,
    }])
    .with_rules(HashMap::from([(org_id, Arc::new(rules))]))
}

#[cfg(test)]
#[path = "dev_tests.rs"]
mod tests;
