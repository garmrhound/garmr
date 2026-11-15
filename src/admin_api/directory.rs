//! Orgs, teams, developers and memberships.

use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use uuid::Uuid;

use super::{
    Actor, AdminState, change,
    error::ApiError,
    extract::{Body, Id, Listed, PageParams, Params, nullable},
    views::MembershipView,
};
use crate::{
    admin::{
        self, Developer, DeveloperUpdate, NameUpdate, NewDeveloper, Org, Team,
        lookup::{self, EntityRef},
        queries,
    },
    request_id::RequestId,
};

type Created<T> = (StatusCode, Json<T>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewNamed {
    slug: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameChange {
    name: Option<String>,
    archived: Option<bool>,
}

impl From<NameChange> for NameUpdate {
    fn from(change: NameChange) -> Self {
        Self {
            name: change.name,
            archived: change.archived,
        }
    }
}

pub async fn create_org(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Body(new): Body<NewNamed>,
) -> Result<Created<Org>, ApiError> {
    let mut conn = state.conn().await?;
    let org = admin::create_org(&mut conn, &change(&actor, &id), &new.slug, &new.name).await?;
    Ok((StatusCode::CREATED, Json(org)))
}

pub async fn list_orgs(
    State(state): State<AdminState>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<Org, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let orgs = queries::list_orgs(&mut conn, page).await?;
    Ok(Json(Listed::new(orgs, page, |org| org.id)))
}

pub async fn update_org(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(update): Body<NameChange>,
) -> Result<Json<Org>, ApiError> {
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let org = admin::update_org(&mut conn, &change(&actor, &id), org_id, update.into()).await?;
    Ok(Json(org))
}

pub async fn create_team(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewNamed>,
) -> Result<Created<Team>, ApiError> {
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let team = admin::create_team(
        &mut conn,
        &change(&actor, &id),
        org_id,
        &new.slug,
        &new.name,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(team)))
}

pub async fn list_teams(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<Team, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let teams = queries::list_teams(&mut conn, org_id, page).await?;
    Ok(Json(Listed::new(teams, page, |team| team.id)))
}

pub async fn update_team(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(team): Id<EntityRef>,
    Body(update): Body<NameChange>,
) -> Result<Json<Team>, ApiError> {
    let mut conn = state.conn().await?;
    let team_id = lookup::team_id(&mut conn, &team).await?;
    let team = admin::update_team(&mut conn, &change(&actor, &id), team_id, update.into()).await?;
    Ok(Json(team))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewDeveloperBody {
    slug: String,
    display_name: String,
    email: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeveloperChange {
    display_name: Option<String>,
    /// Missing leaves the address; `null` clears it.
    #[serde(default, deserialize_with = "nullable")]
    email: Option<Option<String>>,
    archived: Option<bool>,
}

pub async fn create_developer(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewDeveloperBody>,
) -> Result<Created<Developer>, ApiError> {
    let new = NewDeveloper {
        slug: new.slug,
        display_name: new.display_name,
        email: new.email,
    };
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let developer = admin::create_developer(&mut conn, &change(&actor, &id), org_id, new).await?;
    Ok((StatusCode::CREATED, Json(developer)))
}

pub async fn list_developers(
    State(state): State<AdminState>,
    Id(org): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<Developer, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let developers = queries::list_developers(&mut conn, org_id, page).await?;
    Ok(Json(Listed::new(developers, page, |developer| {
        developer.id
    })))
}

pub async fn update_developer(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(developer): Id<EntityRef>,
    Body(update): Body<DeveloperChange>,
) -> Result<Json<Developer>, ApiError> {
    let update = DeveloperUpdate {
        display_name: update.display_name,
        email: update.email,
        archived: update.archived,
    };
    let mut conn = state.conn().await?;
    let developer_id = lookup::developer_id(&mut conn, &developer).await?;
    let developer =
        admin::update_developer(&mut conn, &change(&actor, &id), developer_id, update).await?;
    Ok(Json(developer))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMembership {
    developer_id: Uuid,
}

pub async fn add_membership(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(team): Id<EntityRef>,
    Body(new): Body<NewMembership>,
) -> Result<Created<MembershipView>, ApiError> {
    let mut conn = state.conn().await?;
    let team_id = lookup::team_id(&mut conn, &team).await?;
    let membership =
        admin::add_membership(&mut conn, &change(&actor, &id), team_id, new.developer_id).await?;
    Ok((StatusCode::CREATED, Json(membership.into())))
}

pub async fn list_memberships(
    State(state): State<AdminState>,
    Id(team): Id<EntityRef>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<MembershipView, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let team_id = lookup::team_id(&mut conn, &team).await?;
    let memberships = queries::list_memberships(&mut conn, team_id, page).await?;
    let memberships = memberships.into_iter().map(MembershipView::from).collect();
    Ok(Json(Listed::new(memberships, page, MembershipView::id)))
}

/// Soft: the row stays, marked removed, and its keys are revoked.
pub async fn remove_membership(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(actor): Extension<Actor>,
    Id(membership_id): Id<Uuid>,
) -> Result<Json<MembershipView>, ApiError> {
    let mut conn = state.conn().await?;
    let membership =
        admin::remove_membership(&mut conn, &change(&actor, &id), membership_id).await?;
    Ok(Json(membership.into()))
}
