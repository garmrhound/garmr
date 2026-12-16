//! Budgets, policies and price overrides. Each change adds a version; a
//! version without `effective_from` starts when it is written.

use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminCaller, AdminState, change, deprecated,
    error::ApiError,
    extract::{Body, Id, Listed, PageParams, Params, nullable},
    money::PriceOverrideView,
    views::{BudgetView, PolicyView, RateLimitView},
};
use crate::{
    admin::{
        self, BudgetLimit, BudgetTarget, LimitError, NewBudget, NewPolicy, NewPriceOverride,
        NewRateLimit, RateLimitMeasure, RateLimitMeasureError, RateLimitTarget, Scope, ScopeInput,
        lookup::{self, EntityRef},
        queries,
    },
    alias::{ON_UNPRICED_MODEL, SCOPE_MEMBER, Spellings},
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel, UnpricedModelInput},
    pricing::Rates,
    provider::{self, WireFormat},
    request_id::RequestId,
};

type Created<T> = (StatusCode, Json<T>);

/// Whom a budget applies to: `org` takes no id, `team` and
/// `team_default_member` a `team_id`, `member` a `membership_id`, `key` a
/// `key_id`.
/// (Written out in each body: serde can't deny unknown fields through
/// `flatten`.)
fn target(
    scope: Scope,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    end_user_id: Option<Uuid>,
) -> Result<BudgetTarget, ApiError> {
    match (scope, team_id, membership_id, key_id, end_user_id) {
        (Scope::Org, None, None, None, None) => Ok(BudgetTarget::Org),
        (Scope::Team, Some(team), None, None, None) => Ok(BudgetTarget::Team(team)),
        (Scope::TeamDefaultMember, Some(team), None, None, None) => {
            Ok(BudgetTarget::TeamDefaultDeveloper(team))
        }
        (Scope::Member, None, Some(membership), None, None) => {
            Ok(BudgetTarget::Developer(membership))
        }
        (Scope::Key, None, None, Some(key), None) => Ok(BudgetTarget::Key(key)),
        (Scope::EndUserPlan, None, None, None, None) => Ok(BudgetTarget::EndUserPlan),
        (Scope::EndUser, None, None, None, Some(eu)) => Ok(BudgetTarget::EndUser(eu)),
        _ => Err(ApiError::bad_request(
            "scope org and end_user_plan take no ids; team and team_default_member take team_id; \
             member takes membership_id; key takes key_id; end_user takes end_user_id",
        )),
    }
}

/// The scope a budget body names, its deprecated spellings (`developer`,
/// `team_default_developer`) read as the new ones and logged.
fn scope_of(input: ScopeInput, id: &RequestId) -> Result<Scope, ApiError> {
    let mut spellings = Spellings::default();
    let scope = input.resolve_noting(&mut spellings);
    deprecated::finish(id, spellings)?;
    Ok(scope)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewBudgetBody {
    scope: ScopeInput,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    end_user_id: Option<Uuid>,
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
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewBudgetBody>,
) -> Result<Created<BudgetView>, ApiError> {
    let scope = scope_of(new.scope, &id)?;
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
    let target = target(
        scope,
        new.team_id,
        new.membership_id,
        new.key_id,
        new.end_user_id,
    )?;
    let mut conn = state.conn().await?;
    let new = NewBudget {
        org_id: lookup::org_id(&mut conn, &org).await?,
        target,
        period: new.period,
        limit,
        effective_from: new.effective_from,
    };
    let budget = admin::create_budget(&mut conn, &change(&caller, &id), new).await?;
    Ok((StatusCode::CREATED, Json(budget.into())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisableBudgetBody {
    scope: ScopeInput,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    end_user_id: Option<Uuid>,
    period: Period,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

/// Adds a disabled version: no limit for that target and period from then.
pub async fn disable_budget(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(body): Body<DisableBudgetBody>,
) -> Result<Created<BudgetView>, ApiError> {
    let scope = scope_of(body.scope, &id)?;
    let target = target(
        scope,
        body.team_id,
        body.membership_id,
        body.key_id,
        body.end_user_id,
    )?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let budget = admin::disable_budget(
        &mut conn,
        &change(&caller, &id),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RateLimitScopeInput {
    Team,
    Member,
    /// Deprecated spelling of `member`.
    Developer,
    Key,
}

fn rate_limit_target(
    scope: RateLimitScopeInput,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    id: &RequestId,
) -> Result<RateLimitTarget, ApiError> {
    let mut spellings = Spellings::default();
    if scope == RateLimitScopeInput::Developer {
        spellings.saw(SCOPE_MEMBER, true);
    }
    deprecated::finish(id, spellings)?;
    match (scope, team_id, membership_id, key_id) {
        (RateLimitScopeInput::Team, Some(team), None, None) => Ok(RateLimitTarget::Team(team)),
        (RateLimitScopeInput::Member | RateLimitScopeInput::Developer, None, Some(mem), None) => {
            Ok(RateLimitTarget::Developer(mem))
        }
        (RateLimitScopeInput::Key, None, None, Some(key)) => Ok(RateLimitTarget::Key(key)),
        _ => Err(ApiError::bad_request(
            "scope team takes team_id; member takes membership_id; key takes key_id",
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRateLimitBody {
    scope: RateLimitScopeInput,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    requests_per_minute: Option<u64>,
    tokens_per_minute: Option<u64>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

pub async fn create_rate_limit(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewRateLimitBody>,
) -> Result<Created<RateLimitView>, ApiError> {
    let target = rate_limit_target(new.scope, new.team_id, new.membership_id, new.key_id, &id)?;
    let limit =
        RateLimitMeasure::new(new.requests_per_minute, new.tokens_per_minute).map_err(|error| {
            match error {
                RateLimitMeasureError::NoMeasure => ApiError::bad_request(
                    "a rate limit needs requests_per_minute or tokens_per_minute",
                ),
                RateLimitMeasureError::Requests => {
                    ApiError::bad_field("requests_per_minute", &error)
                }
                RateLimitMeasureError::Tokens => ApiError::bad_field("tokens_per_minute", &error),
            }
        })?;
    let mut conn = state.conn().await?;
    let new = NewRateLimit {
        org_id: lookup::org_id(&mut conn, &org).await?,
        target,
        limit,
        effective_from: new.effective_from,
    };
    let rl = admin::create_rate_limit(&mut conn, &change(&caller, &id), new).await?;
    Ok((StatusCode::CREATED, Json(rl.into())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisableRateLimitBody {
    scope: RateLimitScopeInput,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

pub async fn disable_rate_limit(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(body): Body<DisableRateLimitBody>,
) -> Result<Created<RateLimitView>, ApiError> {
    let target = rate_limit_target(
        body.scope,
        body.team_id,
        body.membership_id,
        body.key_id,
        &id,
    )?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let rl = admin::disable_rate_limit(
        &mut conn,
        &change(&caller, &id),
        org_id,
        target,
        body.effective_from,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(rl.into())))
}

pub async fn list_rate_limits(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<RateLimitView, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let rate_limits = queries::list_rate_limits(&mut conn, org_id, page).await?;
    let rate_limits = rate_limits.into_iter().map(RateLimitView::from).collect();
    Ok(Json(Listed::new(rate_limits, page, RateLimitView::id)))
}

/// A policy version for the org, or for one team (`team_id`). A setting
/// left out inherits: from the org for a team, else the default.
///
/// The unpriced-model setting is `on_unpriced_model`; `on_unknown_model` is
/// its deprecated spelling, and `charge_reservation` the deprecated value of
/// `hold_estimate`, both read until Garmr 1.0.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPolicyBody {
    team_id: Option<Uuid>,
    on_store_unavailable: Option<StoreUnavailable>,
    on_budget_exhausted: Option<BudgetExhausted>,
    // `null` leaves the setting to inherit, but the key is still written: a
    // present key counts as its spelling, so `Some(None)` and not `None`.
    #[serde(default, deserialize_with = "nullable")]
    on_unpriced_model: Option<Option<UnpricedModelInput>>,
    #[serde(default, deserialize_with = "nullable")]
    on_unknown_model: Option<Option<UnpricedModelInput>>,
    enforcement: Option<Enforcement>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    effective_from: Option<OffsetDateTime>,
}

impl NewPolicyBody {
    /// The unpriced-model setting, from whichever key and value spellings
    /// the body used (noted in `spellings`).
    fn unpriced_model(&self, spellings: &mut Spellings) -> Result<Option<UnknownModel>, ApiError> {
        let input = spellings
            .pick(
                ON_UNPRICED_MODEL,
                self.on_unpriced_model,
                self.on_unknown_model,
            )
            .map_err(deprecated::both_spellings)?;
        Ok(input.flatten().map(|input| input.resolve_noting(spellings)))
    }
}

pub async fn set_policy(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewPolicyBody>,
) -> Result<Created<PolicyView>, ApiError> {
    let mut spellings = Spellings::default();
    let on_unknown_model = new.unpriced_model(&mut spellings)?;
    deprecated::finish(&id, spellings)?;
    let mut conn = state.conn().await?;
    let new = NewPolicy {
        org_id: lookup::org_id(&mut conn, &org).await?,
        team_id: new.team_id,
        on_store_unavailable: new.on_store_unavailable,
        on_budget_exhausted: new.on_budget_exhausted,
        on_unknown_model,
        enforcement: new.enforcement,
        effective_from: new.effective_from,
    };
    let policy = admin::set_policy(&mut conn, &change(&caller, &id), new).await?;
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
    Extension(caller): Extension<AdminCaller>,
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
    let version = admin::create_price_override(&mut conn, &change(&caller, &id), new).await?;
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

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;
    use crate::alias::HOLD_ESTIMATE;

    fn ids() -> (Uuid, Uuid) {
        (Uuid::new_v4(), Uuid::new_v4())
    }

    #[test]
    fn each_scope_takes_the_ids_it_names() {
        // Arrange
        let (team, membership) = ids();

        // Act + Assert
        assert!(matches!(
            target(Scope::Org, None, None, None, None),
            Ok(BudgetTarget::Org)
        ));
        assert!(matches!(
            target(Scope::Team, Some(team), None, None, None),
            Ok(BudgetTarget::Team(id)) if id == team
        ));
        assert!(matches!(
            target(Scope::TeamDefaultMember, Some(team), None, None, None),
            Ok(BudgetTarget::TeamDefaultDeveloper(id)) if id == team
        ));
        assert!(matches!(
            target(Scope::Member, None, Some(membership), None, None),
            Ok(BudgetTarget::Developer(id)) if id == membership
        ));
        let key = Uuid::new_v4();
        assert!(matches!(
            target(Scope::Key, None, None, Some(key), None),
            Ok(BudgetTarget::Key(id)) if id == key
        ));
    }

    #[test]
    fn a_scope_aimed_at_the_wrong_ids_is_a_400() {
        // Arrange
        let (team, membership) = ids();
        let key = Uuid::new_v4();

        for (scope, team_id, membership_id, key_id) in [
            (Scope::Org, Some(team), None, None),
            (Scope::Org, None, Some(membership), None),
            (Scope::Team, None, None, None),
            (Scope::Team, None, Some(membership), None),
            (Scope::TeamDefaultMember, None, None, None),
            (Scope::TeamDefaultMember, Some(team), Some(membership), None),
            (Scope::Member, None, None, None),
            (Scope::Member, Some(team), None, None),
            (Scope::Key, None, None, None),
            (Scope::Key, Some(team), None, Some(key)),
        ] {
            // Act
            let error = target(scope, team_id, membership_id, key_id, None).unwrap_err();

            // Assert
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{scope:?}");
        }
    }

    #[test]
    fn a_budget_body_reads_every_scope_spelling() {
        for (written, scope) in [
            ("org", Scope::Org),
            ("team", Scope::Team),
            ("team_default_member", Scope::TeamDefaultMember),
            ("member", Scope::Member),
            ("team_default_developer", Scope::TeamDefaultMember),
            ("developer", Scope::Member),
        ] {
            // Arrange
            let body: DisableBudgetBody =
                serde_json::from_str(&format!(r#"{{"scope": "{written}", "period": "daily"}}"#))
                    .expect("a budget body");

            // Act
            let read = scope_of(body.scope, &RequestId::generate());

            // Assert
            assert_eq!(read.ok(), Some(scope), "{written}");
        }
    }

    #[test]
    fn a_budget_body_refuses_a_scope_it_does_not_know() {
        // Act
        let parsed = serde_json::from_str::<NewBudgetBody>(
            r#"{"scope": "everyone", "period": "daily", "limit_tokens": 1}"#,
        );

        // Assert
        assert!(parsed.is_err());
    }

    fn policy(json: &str) -> NewPolicyBody {
        serde_json::from_str(json).expect("a policy body")
    }

    fn unpriced(json: &str) -> (Result<Option<UnknownModel>, ApiError>, Spellings) {
        let mut spellings = Spellings::default();
        let setting = policy(json).unpriced_model(&mut spellings);
        (setting, spellings)
    }

    #[test]
    fn the_new_key_and_value_set_the_policy_without_a_notice() {
        for (json, setting) in [
            (
                r#"{"on_unpriced_model": "hold_estimate"}"#,
                UnknownModel::ChargeReservation,
            ),
            (r#"{"on_unpriced_model": "block"}"#, UnknownModel::Block),
        ] {
            // Act
            let (read, spellings) = unpriced(json);

            // Assert
            assert_eq!(read.ok(), Some(Some(setting)), "{json}");
            assert!(spellings.finish().unwrap().is_empty(), "{json}");
        }
    }

    #[test]
    fn a_policy_body_without_the_setting_leaves_it_to_inherit() {
        // Act
        let (read, spellings) = unpriced(r#"{"enforcement": "loose"}"#);

        // Assert
        assert_eq!(read.ok(), Some(None));
        assert!(spellings.finish().unwrap().is_empty());
    }

    #[test]
    fn the_old_key_and_the_old_value_each_give_their_own_notice() {
        for (json, renames) in [
            (r#"{"on_unknown_model": "block"}"#, vec![ON_UNPRICED_MODEL]),
            (
                r#"{"on_unpriced_model": "charge_reservation"}"#,
                vec![HOLD_ESTIMATE],
            ),
            (
                r#"{"on_unknown_model": "charge_reservation"}"#,
                vec![ON_UNPRICED_MODEL, HOLD_ESTIMATE],
            ),
        ] {
            // Act
            let (read, spellings) = unpriced(json);

            // Assert
            assert!(matches!(read, Ok(Some(_))), "{json}");
            let notices: Vec<_> = spellings
                .finish()
                .unwrap()
                .iter()
                .map(|notice| notice.rename())
                .collect();
            assert_eq!(notices, renames, "{json}");
        }
    }

    #[test]
    fn both_keys_are_refused_even_with_the_same_value() {
        for json in [
            r#"{"on_unpriced_model": "block", "on_unknown_model": "block"}"#,
            r#"{"on_unpriced_model": "hold_estimate", "on_unknown_model": "charge_reservation"}"#,
        ] {
            // Act
            let (read, _) = unpriced(json);

            // Assert
            let error = read.unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{json}");
            assert!(
                format!("{error:?}").contains(ON_UNPRICED_MODEL.both),
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_null_setting_inherits_but_its_key_still_counts_as_written() {
        for (json, renames) in [
            (r#"{"on_unpriced_model": null}"#, vec![]),
            (r#"{"on_unknown_model": null}"#, vec![ON_UNPRICED_MODEL]),
        ] {
            // Act
            let (read, spellings) = unpriced(json);

            // Assert
            assert_eq!(read.ok(), Some(None), "{json}");
            let notices: Vec<_> = spellings
                .finish()
                .unwrap()
                .iter()
                .map(|notice| notice.rename())
                .collect();
            assert_eq!(notices, renames, "{json}");
        }
    }

    #[test]
    fn a_null_key_beside_the_other_spelling_is_still_both_spellings() {
        for json in [
            r#"{"on_unpriced_model": "block", "on_unknown_model": null}"#,
            r#"{"on_unpriced_model": null, "on_unknown_model": "block"}"#,
            r#"{"on_unpriced_model": null, "on_unknown_model": null}"#,
        ] {
            // Act
            let (read, spellings) = unpriced(json);

            // Assert
            let error = read.unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{json}");
            assert!(
                format!("{error:?}").contains(ON_UNPRICED_MODEL.both),
                "{json}"
            );
            assert!(spellings.finish().unwrap().is_empty(), "{json}");
        }
    }

    #[test]
    fn a_policy_body_refuses_a_value_it_does_not_know() {
        for key in ["on_unpriced_model", "on_unknown_model"] {
            // Act
            let parsed =
                serde_json::from_str::<NewPolicyBody>(&format!(r#"{{"{key}": "charge"}}"#));

            // Assert
            assert!(parsed.is_err(), "{key}");
        }
    }
}
