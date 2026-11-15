//! Budgets, policies and price overrides. Each change adds a version; a
//! version without `effective_from` starts when it is written.

use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    Actor, AdminState, change,
    error::ApiError,
    extract::{Body, Id, Listed, PageParams, Params},
    money::PriceOverrideView,
    views::{BudgetView, PolicyView},
};
use crate::{
    admin::{
        self, BudgetLimit, BudgetTarget, LimitError, NewBudget, NewPolicy, NewPriceOverride,
        lookup::{self, EntityRef},
        queries,
    },
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::Rates,
    provider::{self, WireFormat},
    request_id::RequestId,
};

type Created<T> = (StatusCode, Json<T>);

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Org,
    Team,
    TeamDefaultDeveloper,
    Developer,
}

/// Whom a budget applies to: `org` takes no id, `team` and
/// `team_default_developer` a `team_id`, `developer` a `membership_id`
/// (named `team_default_member` and `member` in output and in messages).
/// (Written out in each body: serde can't deny unknown fields through
/// `flatten`.)
fn target(
    scope: Scope,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
) -> Result<BudgetTarget, ApiError> {
    match (scope, team_id, membership_id) {
        (Scope::Org, None, None) => Ok(BudgetTarget::Org),
        (Scope::Team, Some(team), None) => Ok(BudgetTarget::Team(team)),
        (Scope::TeamDefaultDeveloper, Some(team), None) => {
            Ok(BudgetTarget::TeamDefaultDeveloper(team))
        }
        (Scope::Developer, None, Some(membership)) => Ok(BudgetTarget::Developer(membership)),
        _ => Err(ApiError::bad_request(
            "scope org takes no ids; team and team_default_member take team_id; \
                 member takes membership_id",
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewBudgetBody {
    scope: Scope,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    period: Period,
    /// Dollars as a decimal string, such as `"12.50"`.
    limit_usd: Option<String>,
    limit_tokens: Option<u64>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

pub async fn create_budget(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewBudgetBody>,
) -> Result<Created<BudgetView>, ApiError> {
    let micros = new
        .limit_usd
        .as_deref()
        .map(Micros::parse_usd)
        .transpose()
        .map_err(|error| ApiError::bad_field("limit_usd", &error))?;
    let limit = BudgetLimit::new(micros, new.limit_tokens).map_err(|error| match error {
        LimitError::NoMeasure => ApiError::bad_request("a budget needs limit_usd or limit_tokens"),
        LimitError::Dollars => ApiError::bad_field("limit_usd", &error),
        LimitError::Tokens => ApiError::bad_field("limit_tokens", &error),
    })?;
    let target = target(new.scope, new.team_id, new.membership_id)?;
    let mut conn = state.conn().await?;
    let new = NewBudget {
        org_id: lookup::org_id(&mut conn, &org).await?,
        target,
        period: new.period,
        limit,
        effective_from: new.effective_from,
    };
    let budget = admin::create_budget(&mut conn, &change(&actor, &id), new).await?;
    Ok((StatusCode::CREATED, Json(budget.into())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisableBudgetBody {
    scope: Scope,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    period: Period,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

/// Adds a disabled version: no limit for that target and period from then.
pub async fn disable_budget(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(body): Body<DisableBudgetBody>,
) -> Result<Created<BudgetView>, ApiError> {
    let target = target(body.scope, body.team_id, body.membership_id)?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let budget = admin::disable_budget(
        &mut conn,
        &change(&actor, &id),
        org_id,
        target,
        body.period,
        body.effective_from,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(budget.into())))
}

pub async fn list_budgets(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<BudgetView, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let budgets = queries::list_budgets(&mut conn, org_id, page).await?;
    let budgets = budgets.into_iter().map(BudgetView::from).collect();
    Ok(Json(Listed::new(budgets, page, BudgetView::id)))
}

/// A policy version for the org, or for one team (`team_id`). A setting
/// left out inherits: from the org for a team, else the default.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPolicyBody {
    team_id: Option<Uuid>,
    on_store_unavailable: Option<StoreUnavailable>,
    on_budget_exhausted: Option<BudgetExhausted>,
    on_unknown_model: Option<UnknownModel>,
    enforcement: Option<Enforcement>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

pub async fn set_policy(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewPolicyBody>,
) -> Result<Created<PolicyView>, ApiError> {
    let mut conn = state.conn().await?;
    let new = NewPolicy {
        org_id: lookup::org_id(&mut conn, &org).await?,
        team_id: new.team_id,
        on_store_unavailable: new.on_store_unavailable,
        on_budget_exhausted: new.on_budget_exhausted,
        on_unknown_model: new.on_unknown_model,
        enforcement: new.enforcement,
        effective_from: new.effective_from,
    };
    let policy = admin::set_policy(&mut conn, &change(&actor, &id), new).await?;
    Ok((StatusCode::CREATED, Json(policy.into())))
}

pub async fn list_policies(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<PolicyView, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let policies = queries::list_policies(&mut conn, org_id, page).await?;
    let policies = policies.into_iter().map(PolicyView::from).collect();
    Ok(Json(Listed::new(policies, page, PolicyView::id)))
}

/// Dollars per million tokens, as decimal strings such as `"4.00"`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatesBody {
    input: String,
    output: String,
    cache_write_5m: String,
    cache_write_1h: String,
    cache_read: String,
}

impl RatesBody {
    fn parse(&self) -> Result<Rates, ApiError> {
        let parse = |field: &'static str, text: &str| {
            Micros::parse_usd(text).map_err(|error| ApiError::bad_field(field, &error))
        };
        Ok(Rates {
            input: parse("rates_usd_per_mtok.input", &self.input)?,
            output: parse("rates_usd_per_mtok.output", &self.output)?,
            cache_write_5m: parse("rates_usd_per_mtok.cache_write_5m", &self.cache_write_5m)?,
            cache_write_1h: parse("rates_usd_per_mtok.cache_write_1h", &self.cache_write_1h)?,
            cache_read: parse("rates_usd_per_mtok.cache_read", &self.cache_read)?,
        })
    }
}

/// Org-specific prices for one model (`model`) or every model of a
/// provider: replacement rates, a discount in parts per million, or both.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewOverrideBody {
    /// A provider this gateway is configured with prices for; defaults to
    /// `anthropic`.
    provider: Option<String>,
    model: Option<String>,
    #[serde(default)]
    discount_ppm: i64,
    rates_usd_per_mtok: Option<RatesBody>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

pub async fn create_price_override(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewOverrideBody>,
) -> Result<Created<PriceOverrideView>, ApiError> {
    let provider = new
        .provider
        .unwrap_or_else(|| provider::ANTHROPIC.to_owned());
    if !provider::is_valid(&provider) {
        return Err(ApiError::bad_request(
            "provider is not a valid provider name",
        ));
    }
    check_override_provider(&state, &provider, new.rates_usd_per_mtok.is_some())?;
    let rates = new
        .rates_usd_per_mtok
        .as_ref()
        .map(RatesBody::parse)
        .transpose()?;
    let mut conn = state.conn().await?;
    let new = NewPriceOverride {
        org_id: lookup::org_id(&mut conn, &org).await?,
        provider,
        model: new.model,
        effective_from: new.effective_from,
        rates,
        discount_ppm: new.discount_ppm,
    };
    let version = admin::create_price_override(&mut conn, &change(&actor, &id), new).await?;
    Ok((StatusCode::CREATED, Json(version.into())))
}

/// An override must name a provider this gateway prices, and may carry
/// rates only for one in the Anthropic format. OpenAI Chat prices have
/// tiers, cached input and long context, which the five rate columns can't
/// express; the snapshot also ignores (and warns about) any such row
/// written before this check.
fn check_override_provider(
    state: &AdminState,
    provider: &str,
    has_rates: bool,
) -> Result<(), ApiError> {
    let catalog = state
        .catalogs
        .get(provider)
        .ok_or_else(ApiError::unknown_provider)?;
    match catalog.format() {
        WireFormat::OpenAiChat if has_rates => Err(ApiError::rates_not_supported()),
        WireFormat::OpenAiChat | WireFormat::AnthropicMessages => Ok(()),
    }
}

pub async fn list_price_overrides(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<PriceOverrideView, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let versions = queries::list_price_overrides(&mut conn, org_id, page).await?;
    let versions = versions.into_iter().map(PriceOverrideView::from).collect();
    Ok(Json(Listed::new(versions, page, PriceOverrideView::id)))
}
