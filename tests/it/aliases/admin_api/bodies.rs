//! The old body names, read until Garmr 1.0: `developer_id`, the scopes
//! `developer` and `team_default_developer`, the policy key
//! `on_unknown_model` and its value `charge_reservation`. Each works as its
//! new name does, logs one notice per old name per call (none for the new
//! names), is refused when the same body also spells the new name, and
//! leaves the schema's words in the database.

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{V1, notices_for, watch_warnings};
use crate::aliases::fixtures::{Reply, TOKEN, admin, call, request, send, tenant};

/// The `deprecated` field of each notice logged for `reply`, sorted.
fn noticed(reply: &Reply) -> Vec<String> {
    let mut names: Vec<String> = notices_for(reply)
        .iter()
        .map(|entry| entry["fields"]["deprecated"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

/// A member of `acme`, made through the API: its id.
async fn member(app: &Router, slug: &str) -> String {
    let reply = call(
        app,
        "POST",
        &format!("{V1}/orgs/acme/members"),
        Some(json!({"slug": slug, "display_name": slug})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
    reply.id()
}

async fn stored(pool: &PgPool, query: &'static str) -> Vec<String> {
    sqlx::query_scalar(query).fetch_all(pool).await.unwrap()
}

#[sqlx::test]
async fn a_membership_is_added_by_member_id_or_by_developer_id(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let bob = member(&app, "bob").await;
    let carol = member(&app, "carol").await;
    let path = format!("{V1}/teams/{}/memberships", tenant.team);

    // Act
    let new = call(&app, "POST", &path, Some(json!({"member_id": bob}))).await;
    let old = call(&app, "POST", &path, Some(json!({"developer_id": carol}))).await;

    // Assert: the same answer, in the new name.
    assert_eq!(new.status, StatusCode::CREATED, "{new:?}");
    assert_eq!(old.status, StatusCode::CREATED, "{old:?}");
    assert_eq!(new.body["member_id"], bob.as_str());
    assert_eq!(old.body["member_id"], carol.as_str());
    assert!(old.body.get("developer_id").is_none(), "{old:?}");
    // One notice for the old name, none for the new, and no value in it.
    assert_eq!(noticed(&new), Vec::<String>::new());
    assert_eq!(noticed(&old), ["developer_id"]);
    let entry = &notices_for(&old)[0];
    assert_eq!(entry["fields"]["replacement"], "member_id");
    assert_eq!(
        entry["fields"]["message"],
        "deprecated admin API name; read until Garmr 1.0"
    );
    let line = entry.to_string();
    for value in [carol.as_str(), tenant.team.as_str(), TOKEN] {
        assert!(!line.contains(value), "{value} in {line}");
    }
}

#[sqlx::test]
async fn a_membership_body_with_both_names_is_refused_naming_both(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let bob = member(&app, "bob").await;
    let path = format!("{V1}/teams/{}/memberships", tenant.team);

    for other in [bob.clone(), Uuid::new_v4().to_string()] {
        // Act: the same member twice, then two different ones.
        let reply = call(
            &app,
            "POST",
            &path,
            Some(json!({"member_id": bob, "developer_id": other})),
        )
        .await;

        // Assert: static text naming both, no value from the body.
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
        assert_eq!(
            reply.message(),
            "member_id and developer_id (deprecated) are both set: keep member_id"
        );
        assert!(!reply.message().contains(&other));
        assert_eq!(noticed(&reply), Vec::<String>::new());
    }
    let memberships = call(&app, "GET", &path, None).await;
    assert_eq!(memberships.body["data"].as_array().unwrap().len(), 1);
}

#[sqlx::test]
async fn a_membership_body_naming_no_member_is_refused(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/teams/{}/memberships", tenant.team);

    for body in [json!({}), json!({"member_id": null})] {
        // Act
        let reply = call(&app, "POST", &path, Some(body.clone())).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}: {reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
        assert_eq!(reply.message(), "member_id is required", "{body}");
    }
}

#[sqlx::test]
async fn a_null_old_membership_name_is_noticed_and_then_refused_as_missing(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/teams/{}/memberships", tenant.team);

    // Act: the old name is present, though it carries no member.
    let reply = call(&app, "POST", &path, Some(json!({"developer_id": null}))).await;

    // Assert: the same 400 as for a missing member, and the old name is
    // noticed, as it is when it carries an id.
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
    assert_eq!(reply.message(), "member_id is required");
    assert_eq!(noticed(&reply), ["developer_id"]);
}

#[sqlx::test]
async fn an_old_membership_name_is_refused_beside_the_new_one_even_when_null(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let bob = member(&app, "bob").await;
    let path = format!("{V1}/teams/{}/memberships", tenant.team);

    for body in [
        json!({"member_id": bob, "developer_id": null}),
        json!({"member_id": null, "developer_id": bob}),
        json!({"member_id": null, "developer_id": null}),
    ] {
        // Act
        let reply = call(&app, "POST", &path, Some(body.clone())).await;

        // Assert: both spellings are written, whatever they carry.
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}: {reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
        assert_eq!(
            reply.message(),
            "member_id and developer_id (deprecated) are both set: keep member_id",
            "{body}"
        );
        assert_eq!(noticed(&reply), Vec::<String>::new(), "{body}");
    }
    // Only the tenant's own membership: none was added.
    let memberships = call(&app, "GET", &path, None).await;
    assert_eq!(memberships.body["data"].as_array().unwrap().len(), 1);
}

#[sqlx::test]
async fn a_membership_body_still_never_echoes_what_it_cannot_read(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let bob = member(&app, "bob").await;
    let path = format!("{V1}/teams/{}/memberships", tenant.team);

    for (body, secret) in [
        (json!({"member_id": bob, "sneaky_field": 1}), "sneaky_field"),
        (
            json!({"member_id": "not-a-uuid-secret"}),
            "not-a-uuid-secret",
        ),
        (
            json!({"developer_id": "not-a-uuid-secret"}),
            "not-a-uuid-secret",
        ),
    ] {
        // Act
        let reply = call(&app, "POST", &path, Some(body)).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
        assert!(!reply.message().contains(secret), "{}", reply.message());
    }
}

/// A $1 budget of `scope` for `period`, aimed by `target`.
fn budget_body(scope: &str, period: &str, target: &Value) -> Value {
    let mut body = json!({"scope": scope, "period": period, "limit_usd": "1"});
    body.as_object_mut()
        .unwrap()
        .extend(target.as_object().unwrap().clone());
    body
}

#[sqlx::test]
async fn budget_scopes_work_by_their_new_and_old_names(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let orgs = format!("{V1}/orgs/{}", tenant.org);
    let member = json!({"membership_id": tenant.membership});
    let team = json!({"team_id": tenant.team});
    // (what the request writes, what the response shows, the notice, aimed at)
    let cases = [
        ("member", "member", None, &member),
        (
            "developer",
            "member",
            Some("scope = \"developer\""),
            &member,
        ),
        ("team_default_member", "team_default_member", None, &team),
        (
            "team_default_developer",
            "team_default_member",
            Some("scope = \"team_default_developer\""),
            &team,
        ),
    ];

    for (written, shown, notice, target) in cases {
        // Act: create a budget, then disable it.
        let created = call(
            &app,
            "POST",
            &format!("{orgs}/budgets"),
            Some(budget_body(written, "daily", target)),
        )
        .await;
        let mut disable = budget_body(written, "daily", target);
        disable.as_object_mut().unwrap().remove("limit_usd");
        let disabled = call(
            &app,
            "POST",
            &format!("{orgs}/budgets/disable"),
            Some(disable),
        )
        .await;

        // Assert: shown in the new name, one notice per call for an old one.
        for reply in [&created, &disabled] {
            assert_eq!(reply.status, StatusCode::CREATED, "{written}: {reply:?}");
            assert_eq!(reply.body["scope"], shown, "{written}");
            assert_eq!(
                noticed(reply),
                notice.map(str::to_owned).into_iter().collect::<Vec<_>>(),
                "{written}"
            );
        }
        if let Some(notice) = notice {
            let entry = &notices_for(&created)[0];
            assert_eq!(entry["fields"]["deprecated"], notice);
            assert_eq!(
                entry["fields"]["replacement"],
                format!("scope = \"{shown}\"")
            );
            let line = entry.to_string();
            for value in [
                tenant.org.as_str(),
                tenant.team.as_str(),
                tenant.membership.as_str(),
            ] {
                assert!(!line.contains(value), "{value} in {line}");
            }
        }
    }
    // The schema keeps its words.
    assert_eq!(
        stored(&pool, "SELECT DISTINCT scope FROM budgets ORDER BY scope").await,
        ["developer", "team_default_developer"]
    );
}

#[sqlx::test]
async fn a_scope_in_either_spelling_is_aimed_by_the_same_rule(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/orgs/{}/budgets", tenant.org);
    let message = "scope org and end_user_plan take no ids; team and team_default_member take team_id; \
                   member takes membership_id; key takes key_id; end_user takes end_user_id";

    for (scope, aimed_at, notice) in [
        ("member", json!({"team_id": tenant.team}), None),
        (
            "developer",
            json!({"team_id": tenant.team}),
            Some("scope = \"developer\""),
        ),
        ("team_default_member", json!({}), None),
        (
            "team_default_developer",
            json!({}),
            Some("scope = \"team_default_developer\""),
        ),
    ] {
        // Act
        let reply = call(
            &app,
            "POST",
            &path,
            Some(budget_body(scope, "daily", &aimed_at)),
        )
        .await;

        // Assert: refused alike, and an old name that was read is noticed.
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{scope}: {reply:?}");
        assert_eq!(reply.message(), message, "{scope}");
        assert_eq!(
            noticed(&reply),
            notice.map(str::to_owned).into_iter().collect::<Vec<_>>(),
            "{scope}"
        );
    }
}

#[sqlx::test]
async fn a_scope_nobody_knows_is_a_400_that_does_not_echo_it(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let orgs = format!("{V1}/orgs/{}", tenant.org);

    for (path, body) in [
        (
            "budgets",
            json!({"scope": "dev-secret", "period": "daily", "limit_usd": "1"}),
        ),
        (
            "budgets/disable",
            json!({"scope": "dev-secret", "period": "daily"}),
        ),
    ] {
        // Act
        let reply = call(&app, "POST", &format!("{orgs}/{path}"), Some(body)).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
        assert!(
            !reply.message().contains("dev-secret"),
            "{}",
            reply.message()
        );
    }
}

#[sqlx::test]
async fn the_unpriced_model_policy_works_by_its_new_and_old_names(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/orgs/{}/policies", tenant.org);
    let key = "on_unknown_model";
    let value = "the value charge_reservation";
    // (the body, what the response shows, the notices)
    let cases = [
        (
            json!({"on_unpriced_model": "hold_estimate"}),
            "hold_estimate",
            vec![],
        ),
        (json!({"on_unpriced_model": "block"}), "block", vec![]),
        (
            json!({"on_unpriced_model": "charge_reservation"}),
            "hold_estimate",
            vec![value],
        ),
        (
            json!({"on_unknown_model": "hold_estimate"}),
            "hold_estimate",
            vec![key],
        ),
        (json!({"on_unknown_model": "block"}), "block", vec![key]),
        (
            json!({"on_unknown_model": "charge_reservation"}),
            "hold_estimate",
            vec![key, value],
        ),
    ];

    for (body, shown, notices) in cases {
        // Act
        let reply = call(&app, "POST", &path, Some(body.clone())).await;

        // Assert: the setting under its new key and value; one notice for
        // each old name used, once, and none for a new name.
        assert_eq!(reply.status, StatusCode::CREATED, "{body}: {reply:?}");
        assert_eq!(reply.body["on_unpriced_model"], shown, "{body}");
        assert!(reply.body.get("on_unknown_model").is_none(), "{reply:?}");
        let mut expected: Vec<String> = notices.into_iter().map(str::to_owned).collect();
        expected.sort();
        assert_eq!(noticed(&reply), expected, "{body}");
        for entry in notices_for(&reply) {
            assert!(!entry.to_string().contains(&tenant.org), "{entry}");
        }
    }
    // The schema keeps its words.
    assert_eq!(
        stored(
            &pool,
            "SELECT DISTINCT on_unknown_model FROM policies ORDER BY on_unknown_model"
        )
        .await,
        ["block", "charge_reservation"]
    );
}

#[sqlx::test]
async fn a_policy_body_with_both_keys_is_refused_naming_both(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/orgs/{}/policies", tenant.org);

    for body in [
        json!({"on_unpriced_model": "block", "on_unknown_model": "block"}),
        json!({"on_unpriced_model": "hold_estimate", "on_unknown_model": "charge_reservation"}),
    ] {
        // Act
        let reply = call(&app, "POST", &path, Some(body.clone())).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}: {reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
        assert_eq!(
            reply.message(),
            "on_unpriced_model and on_unknown_model (deprecated) are both used: keep \
             on_unpriced_model"
        );
        assert_eq!(noticed(&reply), Vec::<String>::new());
    }
    assert_eq!(
        stored(&pool, "SELECT on_unknown_model FROM policies").await,
        Vec::<String>::new(),
        "nothing was written"
    );
}

#[sqlx::test]
async fn an_old_policy_key_is_refused_beside_the_new_one_even_when_null(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/orgs/{}/policies", tenant.org);

    for body in [
        json!({"on_unpriced_model": "block", "on_unknown_model": null}),
        json!({"on_unpriced_model": null, "on_unknown_model": "block"}),
        json!({"on_unpriced_model": null, "on_unknown_model": null}),
    ] {
        // Act
        let reply = call(&app, "POST", &path, Some(body.clone())).await;

        // Assert: both keys are written, whatever they carry.
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}: {reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
        assert_eq!(
            reply.message(),
            "on_unpriced_model and on_unknown_model (deprecated) are both used: keep \
             on_unpriced_model",
            "{body}"
        );
        assert_eq!(noticed(&reply), Vec::<String>::new(), "{body}");
    }
    assert_eq!(
        stored(&pool, "SELECT on_unknown_model FROM policies").await,
        Vec::<String>::new(),
        "nothing was written"
    );
}

#[sqlx::test]
async fn a_null_old_policy_key_inherits_and_is_noticed(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/orgs/{}/policies", tenant.org);

    // Act
    let old = call(
        &app,
        "POST",
        &path,
        Some(json!({"on_unknown_model": null, "enforcement": "loose"})),
    )
    .await;
    let new = call(
        &app,
        "POST",
        &path,
        Some(json!({"on_unpriced_model": null, "enforcement": "loose"})),
    )
    .await;

    // Assert: the setting is left to inherit either way; only the old key
    // is noticed.
    for reply in [&old, &new] {
        assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
        assert!(reply.body["on_unpriced_model"].is_null(), "{reply:?}");
    }
    assert_eq!(noticed(&old), ["on_unknown_model"]);
    assert_eq!(noticed(&new), Vec::<String>::new());
}

#[sqlx::test]
async fn a_policy_value_nobody_knows_is_a_400_that_does_not_echo_it(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("{V1}/orgs/{}/policies", tenant.org);

    for key in ["on_unpriced_model", "on_unknown_model"] {
        // Act
        let reply = call(&app, "POST", &path, Some(json!({key: "charge-secret"}))).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{key}: {reply:?}");
        assert!(
            !reply.message().contains("charge-secret"),
            "{}",
            reply.message()
        );
    }
}

#[sqlx::test]
async fn an_unauthenticated_call_with_old_body_names_logs_no_notice(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let bob = member(&app, "bob").await;

    for (path, body) in [
        (
            format!("{V1}/teams/{}/memberships", tenant.team),
            json!({"developer_id": bob}),
        ),
        (
            format!("{V1}/orgs/{}/policies", tenant.org),
            json!({"on_unknown_model": "charge_reservation"}),
        ),
        (
            format!("{V1}/orgs/{}/budgets", tenant.org),
            budget_body(
                "developer",
                "daily",
                &json!({"membership_id": tenant.membership}),
            ),
        ),
    ] {
        // Act
        let reply = send(&app, request("POST", &path, None, Some(body.to_string()))).await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}: {reply:?}");
        assert_eq!(noticed(&reply), Vec::<String>::new(), "{path}");
    }
}
