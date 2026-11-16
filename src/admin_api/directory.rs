//! Orgs, teams, developers and memberships.

use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use uuid::Uuid;

use super::{
    AdminCaller, AdminState, change, deprecated,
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
    alias::{MEMBER_ID, Spellings},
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
    Extension(caller): Extension<AdminCaller>,
    Body(new): Body<NewNamed>,
) -> Result<Created<Org>, ApiError> {
    let mut conn = state.conn().await?;
    let org = admin::create_org(&mut conn, &change(&caller, &id), &new.slug, &new.name).await?;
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
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(update): Body<NameChange>,
) -> Result<Json<Org>, ApiError> {
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let org = admin::update_org(&mut conn, &change(&caller, &id), org_id, update.into()).await?;
    Ok(Json(org))
}

pub async fn create_team(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(org): Id<EntityRef>,
    Body(new): Body<NewNamed>,
) -> Result<Created<Team>, ApiError> {
    let mut conn = state.conn().await?;
    let org_id = lookup::org_id(&mut conn, &org).await?;
    let team = admin::create_team(
        &mut conn,
        &change(&caller, &id),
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
    Extension(caller): Extension<AdminCaller>,
    Id(team): Id<EntityRef>,
    Body(update): Body<NameChange>,
) -> Result<Json<Team>, ApiError> {
    let mut conn = state.conn().await?;
    let team_id = lookup::team_id(&mut conn, &team).await?;
    let team = admin::update_team(&mut conn, &change(&caller, &id), team_id, update.into()).await?;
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
    Extension(caller): Extension<AdminCaller>,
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
    let developer = admin::create_developer(&mut conn, &change(&caller, &id), org_id, new).await?;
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
    Extension(caller): Extension<AdminCaller>,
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
        admin::update_developer(&mut conn, &change(&caller, &id), developer_id, update).await?;
    Ok(Json(developer))
}

/// The member to add: `member_id`, or its deprecated spelling
/// `developer_id`, read until Garmr 1.0. (Written out as two fields: serde
/// can't say which of two aliases was read, nor refuse both.)
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMembership {
    // `null` is written, as the old name's would be with an id: a present
    // name counts as its spelling, so `Some(None)` and not `None`.
    #[serde(default, deserialize_with = "nullable")]
    member_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "nullable")]
    developer_id: Option<Option<Uuid>>,
}

impl NewMembership {
    /// The member's id, noting in `spellings` which name carried it. A name
    /// written as `null` is noted all the same, and names no member.
    fn member(self, spellings: &mut Spellings) -> Result<Uuid, ApiError> {
        spellings
            .pick(MEMBER_ID, self.member_id, self.developer_id)
            .map_err(deprecated::both_spellings)?
            .flatten()
            .ok_or_else(|| ApiError::bad_request("member_id is required"))
    }
}

pub async fn add_membership(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(team): Id<EntityRef>,
    Body(new): Body<NewMembership>,
) -> Result<Created<MembershipView>, ApiError> {
    let mut spellings = Spellings::default();
    let member_id = new.member(&mut spellings);
    // Noticed whether or not it named a member.
    deprecated::finish(&id, spellings)?;
    let member_id = member_id?;
    let mut conn = state.conn().await?;
    let team_id = lookup::team_id(&mut conn, &team).await?;
    let membership =
        admin::add_membership(&mut conn, &change(&caller, &id), team_id, member_id).await?;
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
    Extension(caller): Extension<AdminCaller>,
    Id(membership_id): Id<Uuid>,
) -> Result<Json<MembershipView>, ApiError> {
    let mut conn = state.conn().await?;
    let membership =
        admin::remove_membership(&mut conn, &change(&caller, &id), membership_id).await?;
    Ok(Json(membership.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "6f1c2b0e-0000-4000-8000-000000000001";

    fn body(json: &str) -> NewMembership {
        serde_json::from_str(json).expect("a membership body")
    }

    fn member_of(json: &str) -> (Result<Uuid, ApiError>, Spellings) {
        let mut spellings = Spellings::default();
        let member = body(json).member(&mut spellings);
        (member, spellings)
    }

    #[test]
    fn member_id_names_the_member_without_a_notice() {
        // Act
        let (member, spellings) = member_of(&format!(r#"{{"member_id": "{ID}"}}"#));

        // Assert
        assert_eq!(member.unwrap(), Uuid::parse_str(ID).unwrap());
        assert!(spellings.finish().unwrap().is_empty());
    }

    #[test]
    fn developer_id_names_the_member_with_one_notice() {
        // Act
        let (member, spellings) = member_of(&format!(r#"{{"developer_id": "{ID}"}}"#));

        // Assert
        assert_eq!(member.unwrap(), Uuid::parse_str(ID).unwrap());
        let notices = spellings.finish().unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].rename(), MEMBER_ID);
    }

    #[test]
    fn both_names_are_refused_with_the_renames_text() {
        // Act
        let (member, _) = member_of(&format!(
            r#"{{"member_id": "{ID}", "developer_id": "{ID}"}}"#
        ));

        // Assert
        let error = member.unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(format!("{error:?}").contains(MEMBER_ID.both), "{error:?}");
    }

    #[test]
    fn neither_name_is_refused_as_a_missing_member() {
        for (json, notices) in [
            ("{}", 0),
            (r#"{"member_id": null}"#, 0),
            // The old name is written, though it names no one: noticed.
            (r#"{"developer_id": null}"#, 1),
        ] {
            // Act
            let (member, spellings) = member_of(json);

            // Assert
            let error = member.unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{json}");
            assert!(
                format!("{error:?}").contains("member_id is required"),
                "{json}"
            );
            assert_eq!(spellings.finish().unwrap().len(), notices, "{json}");
        }
    }

    #[test]
    fn a_null_name_beside_the_other_spelling_is_still_both_spellings() {
        for json in [
            format!(r#"{{"member_id": "{ID}", "developer_id": null}}"#),
            format!(r#"{{"member_id": null, "developer_id": "{ID}"}}"#),
            r#"{"member_id": null, "developer_id": null}"#.to_owned(),
        ] {
            // Act
            let (member, spellings) = member_of(&json);

            // Assert
            let error = member.unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{json}");
            assert!(format!("{error:?}").contains(MEMBER_ID.both), "{json}");
            assert!(spellings.finish().unwrap().is_empty(), "{json}");
        }
    }

    #[test]
    fn an_unknown_field_is_refused() {
        // Act
        let parsed = serde_json::from_str::<NewMembership>(&format!(
            r#"{{"member_id": "{ID}", "sneaky": 1}}"#
        ));

        // Assert
        assert!(parsed.is_err());
    }
}
