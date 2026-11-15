//! Read-only views: current spend, the audit log and the policies in
//! effect. The price catalog's view is in `catalog`.

use axum::{Json, extract::State};
use serde::Serialize;
use time::UtcDateTime;
use uuid::Uuid;

use super::{
    AdminState,
    error::ApiError,
    extract::{Id, Listed, PageParams, Params},
    views::{AuditEntryView, public_audit_entry},
};
use crate::{
    admin::{
        AdminError, EntityKind,
        lookup::{self, EntityRef},
        queries::{self, SubjectSpend},
    },
    budget::rules::Policies,
    period::PeriodStarts,
};

/// Spend for the org, its teams and its memberships in the current daily,
/// weekly and monthly periods (UTC).
pub async fn org_spend(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<SubjectSpend, Uuid>>, ApiError> {
    let page = params.page()?;
    let starts = PeriodStarts::at(UtcDateTime::now());
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let spend = queries::org_spend(&mut conn, org_id, starts, page).await?;
    Ok(Json(Listed::new(spend, page, |subject| subject.subject_id)))
}

/// The audit log, oldest first; page with `after=<last id>`. Rows are
/// stored in the schema's words and shown in the public ones.
pub async fn audit(
    State(state): State<AdminState>,
    Params(params): Params<PageParams<i64>>,
) -> Result<Json<Listed<AuditEntryView, i64>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let entries = queries::list_audit(&mut conn, page).await?;
    let entries = entries.into_iter().map(public_audit_entry).collect();
    Ok(Json(Listed::new(entries, page, AuditEntryView::id)))
}

/// The policies in effect, as the gateway enforces them now.
#[derive(Serialize)]
pub struct PoliciesView {
    on_store_unavailable: &'static str,
    on_budget_exhausted: &'static str,
    on_unpriced_model: &'static str,
    enforcement: &'static str,
}

impl From<Policies> for PoliciesView {
    fn from(policies: Policies) -> Self {
        Self {
            on_store_unavailable: policies.on_store_unavailable.as_str(),
            on_budget_exhausted: policies.on_budget_exhausted.as_str(),
            on_unpriced_model: policies.on_unknown_model.label(),
            enforcement: policies.enforcement.as_str(),
        }
    }
}

/// The org's own policies in effect, from the gateway's current snapshot
/// (a change shows here once the gateway has reloaded, within a second).
/// An archived org, or one created a moment ago, is a 404.
pub async fn org_policy(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
) -> Result<Json<PoliciesView>, ApiError> {
    let org_id = match org {
        // An id needs no database: the policies come from the snapshot.
        EntityRef::Id(org_id) => org_id,
        EntityRef::Name(_) => lookup::org_id(&mut *state.conn().await?, &org).await?,
    };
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
    Id(team): Id<EntityRef>,
) -> Result<Json<PoliciesView>, ApiError> {
    let (team_id, org_id) = {
        let mut conn = state.conn().await?;
        let team_id = lookup::team_id(&mut conn, &team).await?;
        (team_id, queries::team_org(&mut conn, team_id).await?)
    };
    let snapshot = state.cache.snapshot();
    let rules = snapshot
        .rules(org_id)
        .ok_or(AdminError::NotFound(EntityKind::Org))?;
    Ok(Json(rules.policies(team_id, UtcDateTime::now()).into()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel};

    #[test]
    fn the_policies_in_effect_name_the_unpriced_model_setting_publicly() {
        // Arrange
        let policies = Policies {
            on_store_unavailable: StoreUnavailable::Block,
            on_budget_exhausted: BudgetExhausted::Alert,
            on_unknown_model: UnknownModel::ChargeReservation,
            enforcement: Enforcement::Loose,
        };

        // Act
        let view = serde_json::to_value(PoliciesView::from(policies)).unwrap();

        // Assert
        assert_eq!(
            view,
            json!({
                "on_store_unavailable": "block",
                "on_budget_exhausted": "alert",
                "on_unpriced_model": "hold_estimate",
                "enforcement": "loose",
            })
        );
    }

    #[test]
    fn a_blocking_policy_shows_block() {
        // Arrange
        let policies = Policies {
            on_unknown_model: UnknownModel::Block,
            ..Policies::default()
        };

        // Act
        let view = serde_json::to_value(PoliciesView::from(policies)).unwrap();

        // Assert
        assert_eq!(view["on_unpriced_model"], "block");
        assert!(view.get("on_unknown_model").is_none());
    }
}
