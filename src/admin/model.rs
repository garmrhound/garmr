//! Rows the admin service returns and writes to the audit log. Each struct
//! names its columns, both in the struct and in the matching `*_columns!`
//! list, so a new column reaches neither callers nor the audit log until it
//! is added here on purpose.

use serde::Serialize;
use time::OffsetDateTime;
use uuid::Uuid;

macro_rules! org_columns {
    () => {
        "id, slug, name, created_at, archived_at"
    };
}
macro_rules! team_columns {
    () => {
        "id, org_id, slug, name, created_at, archived_at"
    };
}
macro_rules! developer_columns {
    () => {
        "id, org_id, slug, display_name, email, created_at, archived_at"
    };
}
macro_rules! membership_columns {
    () => {
        "id, org_id, team_id, developer_id, created_at, removed_at"
    };
}
/// Never `key_sha256`.
macro_rules! key_columns {
    () => {
        "id, membership_id, label, status, trusted, expires_at, created_at, revoked_at"
    };
}
macro_rules! budget_columns {
    () => {
        "id, org_id, scope, team_id, membership_id, key_id, end_user_id, period, limit_micros, limit_tokens, \
         enabled, effective_from, created_at, created_by"
    };
}
macro_rules! policy_columns {
    () => {
        "id, org_id, team_id, on_store_unavailable, on_budget_exhausted, on_unknown_model, \
         enforcement, effective_from, created_at, created_by"
    };
}
macro_rules! rate_limit_columns {
    () => {
        "id, org_id, scope, team_id, membership_id, key_id, requests_per_minute, \
         tokens_per_minute, enabled, effective_from, created_at, created_by"
    };
}
macro_rules! price_override_columns {
    () => {
        "id, org_id, provider, model, version, effective_from, input_micros, output_micros, \
         cache_write_5m_micros, cache_write_1h_micros, cache_read_micros, discount_ppm, \
         created_at, created_by"
    };
}

/// Never `key_sha256`.
macro_rules! admin_key_columns {
    () => {
        "id, name, status, created_by, created_at, expires_at, revoked_at"
    };
}

pub(super) use {
    admin_key_columns, budget_columns, developer_columns, key_columns, membership_columns,
    org_columns, policy_columns, price_override_columns, rate_limit_columns, team_columns,
};

/// An admin key's metadata. Deliberately has no hash field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct AdminKey {
    pub id: Uuid,
    pub name: String,
    /// `active` or `revoked`.
    pub status: String,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Org {
    pub id: Uuid,
    pub slug: String,
    pub name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub archived_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Team {
    pub id: Uuid,
    pub org_id: Uuid,
    pub slug: String,
    pub name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub archived_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Developer {
    pub id: Uuid,
    pub org_id: Uuid,
    pub slug: String,
    pub display_name: String,
    pub email: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub archived_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Membership {
    pub id: Uuid,
    pub org_id: Uuid,
    pub team_id: Uuid,
    pub developer_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub removed_at: Option<OffsetDateTime>,
}

/// A gateway key's metadata. Deliberately has no hash field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Key {
    pub id: Uuid,
    pub membership_id: Uuid,
    pub label: String,
    /// `active` or `revoked`.
    pub status: String,
    /// Whether this key may assert an end user via `x-garmr-end-user`.
    pub trusted: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
}

/// One budget version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Budget {
    pub id: Uuid,
    pub org_id: Uuid,
    /// `org`, `team`, `team_default_developer`, `developer` or `key`.
    pub scope: String,
    pub team_id: Option<Uuid>,
    pub membership_id: Option<Uuid>,
    pub key_id: Option<Uuid>,
    pub end_user_id: Option<Uuid>,
    /// `daily`, `weekly` or `monthly`.
    pub period: String,
    pub limit_micros: Option<i64>,
    pub limit_tokens: Option<i64>,
    pub enabled: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub effective_from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub created_by: String,
}

/// One rate-limit version (milestone 5b slice 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct RateLimit {
    pub id: Uuid,
    pub org_id: Uuid,
    pub scope: String,
    pub team_id: Uuid,
    pub membership_id: Option<Uuid>,
    pub key_id: Option<Uuid>,
    pub requests_per_minute: Option<i64>,
    pub tokens_per_minute: Option<i64>,
    pub enabled: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub effective_from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub created_by: String,
}

/// One policy version. `None` inherits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Policy {
    pub id: Uuid,
    pub org_id: Uuid,
    pub team_id: Option<Uuid>,
    pub on_store_unavailable: Option<String>,
    pub on_budget_exhausted: Option<String>,
    pub on_unknown_model: Option<String>,
    pub enforcement: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub effective_from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub created_by: String,
}

/// One version of an org's negotiated prices, in micro-USD per million
/// tokens. The rates are all set or all `None` (catalog rates).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct PriceOverrideVersion {
    pub id: Uuid,
    pub org_id: Uuid,
    pub provider: String,
    pub model: Option<String>,
    pub version: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub effective_from: OffsetDateTime,
    pub input_micros: Option<i64>,
    pub output_micros: Option<i64>,
    pub cache_write_5m_micros: Option<i64>,
    pub cache_write_1h_micros: Option<i64>,
    pub cache_read_micros: Option<i64>,
    pub discount_ppm: i32,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub created_by: String,
}
