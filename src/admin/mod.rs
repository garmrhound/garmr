//! The admin service: every change to the control plane (ADR 0003). The
//! admin API and the seed change things only through these functions.
//!
//! - **One audit row per change, in the same transaction.** Each function
//!   opens its own transaction, or a savepoint when the caller already holds
//!   one (the seed applies everything in one transaction), so a change and
//!   its audit row commit or roll back together.
//! - **Audit documents list their fields.** They are serialised from the
//!   structs in `model`, whose columns are named explicitly. [`Key`] has no
//!   hash field, so a key's hash can't reach the audit log.
//! - **Nothing new under an inactive parent.** No team or developer joins an
//!   archived org, no membership an archived team or developer, no key or
//!   budget a removed membership, and nothing is restored under an archived
//!   org. Removing a membership revokes its keys; re-adding the developer
//!   restores the same membership (so its spend carries on), not its keys.
//!   Restoring an archived team or developer makes its unrevoked keys work
//!   again.
//! - **No empty changes.** An update that names nothing is refused; one that
//!   changes nothing writes no audit row.
//! - **Versions are serialised per org.** Budget, policy and price-override
//!   writes lock their org row, so each audit `before` (the latest-starting
//!   existing version for the same target) is exact. A version without an
//!   explicit start begins at the moment it is written.
//! - **Locks never stall the request path.** Rows the gateway references
//!   (keys, memberships) are locked `FOR NO KEY UPDATE`, which doesn't
//!   conflict with the ledger's foreign-key checks.
//! - **Database errors name the rule, never echo the database.** See
//!   [`AdminError`].
//!
//! Functions take `&mut PgConnection`: a pooled connection or an open
//! transaction.

mod admin_keys;
mod audit;
mod directory;
mod keys;
mod limits;
pub mod lookup;
#[cfg(feature = "mcp")]
pub mod mcp_grants;
mod model;
pub mod queries;
mod rate_limits;
mod scope;
pub mod seed;

use std::fmt;

use crate::{pricing::OverrideError, request_id::RequestId, store::FORBIDDEN_CHANGE_SQLSTATE};

pub use admin_keys::{
    ADMIN_KEY_PREFIX, create_admin_key, find_active_admin_key, is_admin_key_shaped,
    revoke_admin_key,
};
pub use directory::{
    DeveloperUpdate, NameUpdate, NewDeveloper, add_membership, create_developer, create_org,
    create_team, remove_membership, update_developer, update_org, update_team,
};
pub use keys::{
    MAX_ACTIVE_KEYS_PER_MEMBERSHIP, create_key, create_key_with_trust, import_key,
    import_key_with_trust, revoke_key, set_key_expiry,
};
pub use limits::{
    BudgetLimit, BudgetTarget, LimitError, MAX_LIMIT_MICROS, MAX_LIMIT_TOKENS, NewBudget,
    NewPolicy, NewPriceOverride, create_budget, create_price_override, disable_budget, set_policy,
};
pub use model::{
    AdminKey, Budget, Developer, Key, Membership, Org, Policy, PriceOverrideVersion, RateLimit,
    Team,
};
pub use rate_limits::{
    NewRateLimit, RateLimitMeasure, RateLimitMeasureError, RateLimitTarget, create_rate_limit,
    disable_rate_limit,
};
pub use scope::{Scope, ScopeInput};

/// Who is making a change, for the audit log.
#[derive(Debug, Clone)]
pub struct ChangeContext {
    caller: String,
    request_id: Option<String>,
}

impl ChangeContext {
    /// The caller the seed file applies as.
    pub const SEED_CALLER: &'static str = "seed";

    /// `caller` is who asked (`bootstrap-admin`, `seed`, later an SSO subject);
    /// `request_id` ties the change to an admin API request.
    #[must_use]
    pub fn new(caller: impl Into<String>, request_id: Option<&RequestId>) -> Self {
        Self {
            caller: caller.into(),
            request_id: request_id.map(|id| id.as_str().to_owned()),
        }
    }
}

/// The kinds of thing the admin service changes, as named in the audit log
/// (`as_str`) and shown to users (`label`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    Org,
    Team,
    Developer,
    Membership,
    Key,
    Budget,
    Policy,
    RateLimit,
    PriceOverride,
    AdminKey,
    #[cfg(feature = "mcp")]
    AllowlistGrant,
}

impl EntityKind {
    /// The value stored in `admin_audit.entity_kind`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team => "team",
            Self::Developer => "developer",
            Self::Membership => "membership",
            Self::Key => "key",
            Self::Budget => "budget",
            Self::Policy => "policy",
            Self::RateLimit => "rate_limit",
            Self::PriceOverride => "price_override",
            Self::AdminKey => "admin_key",
            #[cfg(feature = "mcp")]
            Self::AllowlistGrant => "allowlist_grant",
        }
    }

    /// The kind stored as `value` in `admin_audit.entity_kind`, the inverse
    /// of [`Self::as_str`].
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        let all: &[Self] = &[
            Self::Org,
            Self::Team,
            Self::Developer,
            Self::Membership,
            Self::Key,
            Self::Budget,
            Self::Policy,
            Self::RateLimit,
            Self::PriceOverride,
            Self::AdminKey,
            #[cfg(feature = "mcp")]
            Self::AllowlistGrant,
        ];
        all.iter().copied().find(|kind| kind.as_str() == value)
    }

    /// The name users see, in error text and the audit log's output: the
    /// stored one, except that a developer is a member.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Developer => "member",
            Self::Org
            | Self::Team
            | Self::Membership
            | Self::Key
            | Self::Budget
            | Self::Policy
            | Self::RateLimit
            | Self::PriceOverride
            | Self::AdminKey => self.as_str(),
            #[cfg(feature = "mcp")]
            Self::AllowlistGrant => self.as_str(),
        }
    }
}

impl fmt::Display for EntityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Why a change was refused. Messages never include the database's own
/// text; `constraint` is a name from the schema (see `docs/data-model.md`).
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("{0} not found")]
    NotFound(EntityKind),
    /// A name (a team or developer slug, a key label) more than one row
    /// shares. The admin API answers 409.
    #[error("more than one {0} has this name; use its id")]
    Ambiguous(EntityKind),
    /// The entity, or a parent it needs, is archived, removed or revoked.
    #[error("{0} is archived, removed or revoked")]
    Inactive(EntityKind),
    /// SQLSTATE 23505. The admin API answers 409.
    #[error("already exists ({constraint})")]
    Conflict { constraint: String },
    /// SQLSTATE 23503. The admin API answers 422.
    #[error("refers to something missing or in another org ({constraint})")]
    BadReference { constraint: String },
    /// SQLSTATE 23514 (the constraint's name), 23502 (`not_null`) or class
    /// 22 (`malformed_value`, such as a NUL character): bad input.
    #[error("breaks a rule ({constraint})")]
    Invalid { constraint: String },
    /// An update that names nothing to change.
    #[error("nothing to change")]
    NoChange,
    #[error("a membership may have at most {MAX_ACTIVE_KEYS_PER_MEMBERSHIP} active keys")]
    TooManyKeys,
    #[error(transparent)]
    Price(#[from] OverrideError),
    /// SQLSTATE `GR001`: the schema forbids this kind of change.
    #[error("this change is not allowed")]
    Forbidden,
    #[error("cannot generate a key")]
    Random(#[source] getrandom::Error),
    #[error("cannot write the audit record")]
    Audit(#[source] serde_json::Error),
    /// SQLSTATE 40001 or 40P01: the change lost a race and can be retried.
    #[error("the database is busy; try again")]
    Busy,
    /// Anything else, such as a lost connection. The caller logs the source
    /// with `Display` only: its `Debug` can include row values.
    #[error("database error")]
    Store(#[source] sqlx::Error),
}

impl From<sqlx::Error> for AdminError {
    fn from(error: sqlx::Error) -> Self {
        let Some(database) = error.as_database_error() else {
            return Self::Store(error);
        };
        let code = database.code().unwrap_or_default().into_owned();
        let constraint = database.constraint().unwrap_or("unnamed").to_owned();
        match code.as_str() {
            "23505" => Self::Conflict { constraint },
            "23503" => Self::BadReference { constraint },
            "23514" => Self::Invalid { constraint },
            "23502" => Self::Invalid {
                constraint: "not_null".into(),
            },
            code if code.starts_with("22") => Self::Invalid {
                constraint: "malformed_value".into(),
            },
            "40001" | "40P01" => Self::Busy,
            FORBIDDEN_CHANGE_SQLSTATE => Self::Forbidden,
            _ => Self::Store(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_KINDS: &[EntityKind] = &[
        EntityKind::Org,
        EntityKind::Team,
        EntityKind::Developer,
        EntityKind::Membership,
        EntityKind::Key,
        EntityKind::Budget,
        EntityKind::Policy,
        EntityKind::PriceOverride,
        EntityKind::AdminKey,
        #[cfg(feature = "mcp")]
        EntityKind::AllowlistGrant,
    ];

    #[test]
    fn entity_kinds_use_the_audit_spelling() {
        let actual: Vec<&str> = ALL_KINDS.iter().map(|kind| kind.as_str()).collect();
        let expected: &[&str] = &[
            "org",
            "team",
            "developer",
            "membership",
            "key",
            "budget",
            "policy",
            "price_override",
            "admin_key",
            #[cfg(feature = "mcp")]
            "allowlist_grant",
        ];
        assert_eq!(actual, expected);
        assert_eq!(EntityKind::Key.to_string(), "key");
    }

    #[test]
    fn a_developer_is_shown_as_a_member() {
        // Act
        let labels = [EntityKind::Developer, EntityKind::Membership].map(EntityKind::label);

        // Assert: only the developer is renamed; the stored name stays.
        assert_eq!(labels, ["member", "membership"]);
        assert_eq!(EntityKind::Developer.as_str(), "developer");
    }

    #[test]
    fn every_kind_is_shown_as_it_is_stored_except_the_developer() {
        for &kind in ALL_KINDS {
            // Assert
            if kind != EntityKind::Developer {
                assert_eq!(kind.label(), kind.as_str());
            }
            assert_eq!(kind.to_string(), kind.label());
        }
    }

    #[test]
    fn a_stored_kind_reads_back_and_a_label_does_not() {
        for &kind in ALL_KINDS {
            // Assert
            assert_eq!(EntityKind::from_stored(kind.as_str()), Some(kind));
        }
        assert_eq!(EntityKind::from_stored("member"), None);
        assert_eq!(EntityKind::from_stored(""), None);
    }

    #[test]
    fn errors_name_a_developer_as_a_member() {
        // Act
        let kind = EntityKind::Developer;

        // Assert
        assert_eq!(AdminError::NotFound(kind).to_string(), "member not found");
        assert_eq!(
            AdminError::Ambiguous(kind).to_string(),
            "more than one member has this name; use its id"
        );
        assert_eq!(
            AdminError::Inactive(kind).to_string(),
            "member is archived, removed or revoked"
        );
    }

    #[test]
    fn errors_other_than_the_database_s_are_store_errors() {
        let error = AdminError::from(sqlx::Error::PoolTimedOut);
        assert!(matches!(error, AdminError::Store(_)));
        assert_eq!(error.to_string(), "database error");
    }
}
