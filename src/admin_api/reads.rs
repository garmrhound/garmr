//! Read-only views: current spend, the audit log, the price catalog and
//! the policies in effect.

use axum::{Json, extract::State};
use serde::Serialize;
use time::{OffsetDateTime, UtcDateTime};
use uuid::Uuid;

use super::{
    AdminState,
    error::ApiError,
    extract::{Id, Listed, PageParams, Params},
};
use crate::{
    admin::{
        AdminError, EntityKind,
        queries::{self, AuditEntry, SubjectSpend},
    },
    budget::rules::Policies,
    period::PeriodStarts,
    pricing::{ModelPrice, Rates},
};

/// Spend for the org, its teams and its memberships in the current daily,
/// weekly and monthly periods (UTC).
pub async fn org_spend(
    State(state): State<AdminState>,
    Id(org_id): Id<Uuid>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<SubjectSpend, Uuid>>, ApiError> {
    let page = params.page()?;
    let starts = PeriodStarts::at(UtcDateTime::now());
    let mut conn = state.conn().await?;
    let spend = queries::org_spend(&mut conn, org_id, starts, page).await?;
    Ok(Json(Listed::new(spend, page, |subject| subject.subject_id)))
}

/// The audit log, oldest first; page with `after=<last id>`.
pub async fn audit(
    State(state): State<AdminState>,
    Params(params): Params<PageParams<i64>>,
) -> Result<Json<Listed<AuditEntry, i64>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let entries = queries::list_audit(&mut conn, page).await?;
    Ok(Json(Listed::new(entries, page, |entry| entry.id)))
}

#[derive(Serialize)]
pub struct CatalogView {
    provider: String,
    version: String,
    /// The models priced today, with their current rates.
    models: Vec<ModelView>,
}

#[derive(Serialize)]
struct ModelView {
    name: String,
    ids: Vec<String>,
    /// `YYYY-MM-DD`.
    effective_from: String,
    context_window: u64,
    max_output: u64,
    rates_micros_per_mtok: RatesView,
    long_prompt: Option<LongPromptView>,
    us_multiplier_ppm: Option<i64>,
    fast_multiplier_ppm: Option<i64>,
}

#[derive(Serialize)]
struct LongPromptView {
    above_tokens: u64,
    rates_micros_per_mtok: RatesView,
}

#[derive(Serialize)]
struct RatesView {
    input: i64,
    output: i64,
    cache_write_5m: i64,
    cache_write_1h: i64,
    cache_read: i64,
}

impl From<Rates> for RatesView {
    fn from(rates: Rates) -> Self {
        Self {
            input: rates.input.get(),
            output: rates.output.get(),
            cache_write_5m: rates.cache_write_5m.get(),
            cache_write_1h: rates.cache_write_1h.get(),
            cache_read: rates.cache_read.get(),
        }
    }
}

impl From<&ModelPrice> for ModelView {
    fn from(model: &ModelPrice) -> Self {
        Self {
            name: model.name().to_owned(),
            ids: model.ids().to_vec(),
            effective_from: model.effective_from().to_string(),
            context_window: model.context_window(),
            max_output: model.max_output(),
            rates_micros_per_mtok: model.rates().into(),
            long_prompt: model.long_prompt.map(|long| LongPromptView {
                above_tokens: long.above_tokens,
                rates_micros_per_mtok: long.rates.into(),
            }),
            us_multiplier_ppm: model.us_multiplier_ppm(),
            fast_multiplier_ppm: model.fast_multiplier_ppm(),
        }
    }
}

/// The built-in catalog's prices in force today, before any org's
/// overrides.
pub async fn catalog(State(state): State<AdminState>) -> Json<CatalogView> {
    let today = OffsetDateTime::now_utc().date();
    let catalog = &state.catalog;
    Json(CatalogView {
        provider: catalog.provider().to_owned(),
        version: catalog.version().to_owned(),
        models: catalog.models_on(today).map(ModelView::from).collect(),
    })
}

/// The policies in effect, as the gateway enforces them now.
#[derive(Serialize)]
pub struct PoliciesView {
    on_store_unavailable: &'static str,
    on_budget_exhausted: &'static str,
    on_unknown_model: &'static str,
    enforcement: &'static str,
}

impl From<Policies> for PoliciesView {
    fn from(policies: Policies) -> Self {
        Self {
            on_store_unavailable: policies.on_store_unavailable.as_str(),
            on_budget_exhausted: policies.on_budget_exhausted.as_str(),
            on_unknown_model: policies.on_unknown_model.as_str(),
            enforcement: policies.enforcement.as_str(),
        }
    }
}

/// The org's own policies in effect, from the gateway's current snapshot
/// (a change shows here once the gateway has reloaded, within a second).
/// An archived org, or one created a moment ago, is a 404.
pub async fn org_policy(
    State(state): State<AdminState>,
    Id(org_id): Id<Uuid>,
) -> Result<Json<PoliciesView>, ApiError> {
    let snapshot = state.cache.snapshot();
    let rules = snapshot
        .rules(org_id)
        .ok_or(AdminError::NotFound(EntityKind::Org))?;
    Ok(Json(rules.org_policies(UtcDateTime::now()).into()))
}

/// A team's policies in effect: for each setting, the stricter of its
/// org's and its own.
pub async fn team_policy(
    State(state): State<AdminState>,
    Id(team_id): Id<Uuid>,
) -> Result<Json<PoliciesView>, ApiError> {
    let org_id = {
        let mut conn = state.conn().await?;
        queries::team_org(&mut conn, team_id).await?
    };
    let snapshot = state.cache.snapshot();
    let rules = snapshot
        .rules(org_id)
        .ok_or(AdminError::NotFound(EntityKind::Org))?;
    Ok(Json(rules.policies(team_id, UtcDateTime::now()).into()))
}
