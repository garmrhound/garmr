//! Path parameters take a UUID or a name (an org, team or member slug, a
//! key label, an admin key name), and money in responses comes as decimal
//! `*_usd` strings next to the micros.

use axum::{Router, http::StatusCode};
use garmr::money::Micros;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::admin_api::fixtures::{Reply, admin, call, tenant};

const V1: &str = "/admin/v1";

fn ok(reply: &Reply) {
    assert!(reply.status.is_success(), "{reply:?}");
}

/// A key labelled `laptop` for the tenant's membership; returns its id.
async fn laptop_key(app: &Router, membership: &str) -> String {
    let reply = call(
        app,
        "POST",
        &format!("{V1}/memberships/{membership}/keys"),
        Some(json!({"label": "laptop"})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
    reply.body["key"]["id"].as_str().expect("key id").to_owned()
}

#[sqlx::test]
async fn every_org_route_takes_the_slug_or_the_id(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;

    for org in ["acme", tenant.org.as_str()] {
        // Act + Assert: reads and writes under the org, by either name.
        for path in [
            "teams",
            "members",
            // The old path, an alias of `members` until Garmr 1.0.
            "developers",
            "budgets",
            "policies",
            "price-overrides",
            "spend",
        ] {
            let reply = call(&app, "GET", &format!("{V1}/orgs/{org}/{path}"), None).await;
            ok(&reply);
            assert!(!reply.body["data"].is_null(), "{path}: {reply:?}");
        }
        let renamed = call(
            &app,
            "PATCH",
            &format!("{V1}/orgs/{org}"),
            Some(json!({"name": format!("Acme via {org}")})),
        )
        .await;
        ok(&renamed);
        assert_eq!(renamed.body["id"], tenant.org.as_str());
    }
    let budget = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/budgets"),
        Some(json!({"scope": "org", "period": "monthly", "limit_usd": "5"})),
    )
    .await;
    assert_eq!(budget.status, StatusCode::CREATED, "{budget:?}");
    assert_eq!(budget.body["org_id"], tenant.org.as_str());
    let team = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/teams"),
        Some(json!({"slug": "search", "name": "Search"})),
    )
    .await;
    assert_eq!(team.status, StatusCode::CREATED, "{team:?}");
    assert_eq!(team.body["org_id"], tenant.org.as_str());
}

#[sqlx::test]
async fn teams_and_members_take_the_slug_or_the_id(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let members = call(&app, "GET", &format!("{V1}/orgs/acme/members"), None).await;
    let member = members.body["data"][0]["id"].as_str().unwrap().to_owned();

    for team in ["payments", tenant.team.as_str()] {
        // Act
        let memberships = call(&app, "GET", &format!("{V1}/teams/{team}/memberships"), None).await;
        let renamed = call(
            &app,
            "PATCH",
            &format!("{V1}/teams/{team}"),
            Some(json!({"name": format!("Payments via {team}")})),
        )
        .await;

        // Assert
        ok(&memberships);
        assert_eq!(
            memberships.body["data"][0]["id"],
            tenant.membership.as_str()
        );
        ok(&renamed);
        assert_eq!(renamed.body["id"], tenant.team.as_str());
    }
    // The member route and its alias resolve a slug or an id the same way.
    for route in ["members", "developers"] {
        for name in ["alice", member.as_str()] {
            // Act
            let renamed = call(
                &app,
                "PATCH",
                &format!("{V1}/{route}/{name}"),
                Some(json!({"display_name": format!("Alice via {route} {name}")})),
            )
            .await;

            // Assert
            ok(&renamed);
            assert_eq!(renamed.body["id"], member.as_str(), "{route} {name}");
        }
    }
}

#[sqlx::test]
async fn keys_and_admin_keys_take_the_name_or_the_id(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let key = laptop_key(&app, &tenant.membership).await;
    let issued = call(
        &app,
        "POST",
        &format!("{V1}/admin-keys"),
        Some(json!({"name": "ci-deploy"})),
    )
    .await;
    assert_eq!(issued.status, StatusCode::CREATED, "{issued:?}");
    let admin_key = issued.body["key"]["id"].as_str().unwrap().to_owned();

    // Act
    let by_id = call(
        &app,
        "PATCH",
        &format!("{V1}/keys/{key}"),
        Some(json!({"expires_at": null})),
    )
    .await;
    let by_label = call(&app, "POST", &format!("{V1}/keys/laptop/revoke"), None).await;
    let admin_by_name = call(
        &app,
        "POST",
        &format!("{V1}/admin-keys/ci-deploy/revoke"),
        None,
    )
    .await;
    let admin_by_id = call(
        &app,
        "POST",
        &format!("{V1}/admin-keys/{admin_key}/revoke"),
        None,
    )
    .await;

    // Assert
    ok(&by_id);
    ok(&by_label);
    assert_eq!(by_label.body["id"], key.as_str());
    assert_eq!(by_label.body["status"], "revoked");
    ok(&admin_by_name);
    assert_eq!(admin_by_name.body["id"], admin_key.as_str());
    // Already revoked by name: the id names the same key.
    assert_eq!(admin_by_id.status, StatusCode::CONFLICT, "{admin_by_id:?}");
    assert_eq!(admin_by_id.kind(), "inactive");
}

#[sqlx::test]
async fn a_name_that_matches_nothing_is_a_404(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;

    for (method, path, body) in [
        ("GET", format!("{V1}/orgs/globex/teams"), None),
        (
            "PATCH",
            format!("{V1}/orgs/globex"),
            Some(json!({"name": "G"})),
        ),
        ("GET", format!("{V1}/orgs/globex/spend"), None),
        ("GET", format!("{V1}/orgs/globex/policy"), None),
        ("GET", format!("{V1}/teams/search/memberships"), None),
        ("GET", format!("{V1}/teams/search/policy"), None),
        (
            "PATCH",
            format!("{V1}/members/bob"),
            Some(json!({"display_name": "B"})),
        ),
        (
            "PATCH",
            format!("{V1}/developers/bob"),
            Some(json!({"display_name": "B"})),
        ),
        ("POST", format!("{V1}/keys/desktop/revoke"), None),
        ("POST", format!("{V1}/admin-keys/nobody/revoke"), None),
        // Not a valid slug at all: still just nothing found.
        ("GET", format!("{V1}/orgs/Not%20A%20Slug/teams"), None),
    ] {
        // Act
        let reply = call(&app, method, &path, body).await;

        // Assert
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}: {reply:?}");
        assert_eq!(reply.kind(), "not_found", "{path}");
    }
}

#[sqlx::test]
async fn a_name_shared_across_orgs_is_refused_and_the_id_still_works(pool: PgPool) {
    // Arrange: `payments` in two orgs.
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    call(
        &app,
        "POST",
        &format!("{V1}/orgs"),
        Some(json!({"slug": "globex", "name": "Globex"})),
    )
    .await;
    let other = call(
        &app,
        "POST",
        &format!("{V1}/orgs/globex/teams"),
        Some(json!({"slug": "payments", "name": "Payments"})),
    )
    .await;
    assert_eq!(other.status, StatusCode::CREATED, "{other:?}");

    // Act
    let by_slug = call(
        &app,
        "GET",
        &format!("{V1}/teams/payments/memberships"),
        None,
    )
    .await;
    let by_id = call(
        &app,
        "GET",
        &format!("{V1}/teams/{}/memberships", tenant.team),
        None,
    )
    .await;

    // Assert
    assert_eq!(by_slug.status, StatusCode::CONFLICT, "{by_slug:?}");
    assert_eq!(by_slug.kind(), "ambiguous");
    assert_eq!(
        by_slug.message(),
        "more than one team has this name; use its id"
    );
    ok(&by_id);
}

#[sqlx::test]
async fn a_uuid_shaped_name_is_refused_and_a_hex_slug_stays_a_slug(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let uuid_shaped = "0f8e2a1c-1111-4222-8333-444455556666";
    let hex = "0f8e2a1c111142228333444455556666";

    // Act
    let org = call(
        &app,
        "POST",
        &format!("{V1}/orgs"),
        Some(json!({"slug": uuid_shaped, "name": "U"})),
    )
    .await;
    let label = call(
        &app,
        "POST",
        &format!("{V1}/memberships/{}/keys", tenant.membership),
        Some(json!({"label": uuid_shaped.to_uppercase()})),
    )
    .await;
    let admin_key = call(
        &app,
        "POST",
        &format!("{V1}/admin-keys"),
        Some(json!({"name": uuid_shaped})),
    )
    .await;
    let hex_org = call(
        &app,
        "POST",
        &format!("{V1}/orgs"),
        Some(json!({"slug": hex, "name": "Hex"})),
    )
    .await;
    let hex_teams = call(&app, "GET", &format!("{V1}/orgs/{hex}/teams"), None).await;

    // Assert
    for reply in [&org, &label, &admin_key] {
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
    }
    assert_eq!(org.message(), "breaks a rule (garmr_slug_format)");
    assert_eq!(label.message(), "breaks a rule (keys_label_not_uuid)");
    assert_eq!(
        admin_key.message(),
        "breaks a rule (admin_keys_name_not_uuid)"
    );
    assert_eq!(hex_org.status, StatusCode::CREATED, "{hex_org:?}");
    ok(&hex_teams);
}

#[sqlx::test]
async fn a_uuid_in_the_path_is_always_an_id(pool: PgPool) {
    // Arrange: no org has this id.
    let app = admin(&pool);
    tenant(&app).await;
    let missing = uuid::Uuid::new_v4().to_string();

    // Act
    let lower = call(&app, "GET", &format!("{V1}/orgs/{missing}/teams"), None).await;
    let upper = call(
        &app,
        "GET",
        &format!("{V1}/orgs/{}/teams", missing.to_uppercase()),
        None,
    )
    .await;

    // Assert
    assert_eq!(lower.status, StatusCode::NOT_FOUND, "{lower:?}");
    assert_eq!(upper.status, StatusCode::NOT_FOUND, "{upper:?}");
}

#[sqlx::test]
async fn a_membership_still_needs_its_id(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;

    // Act
    let reply = call(&app, "GET", &format!("{V1}/memberships/alice/keys"), None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
    assert_eq!(
        reply.message(),
        "a membership in the path must be its id (a UUID)"
    );
}

/// `text` as micros, exactly.
fn micros_of(text: &Value) -> i64 {
    Micros::parse_usd(text.as_str().expect("a string"))
        .expect("decimal dollars")
        .get()
}

#[sqlx::test]
async fn limit_usd_is_the_micros_in_dollars_exactly(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let limits = [
        ("12.5", "12.50"),
        ("0.000001", "0.000001"),
        ("999.999999", "999.999999"),
        ("1000", "1000.00"),
    ];

    for (index, (sent, shown)) in limits.into_iter().enumerate() {
        // Act
        let period = ["daily", "weekly", "monthly", "daily"][index];
        let effective_from = format!("2030-01-0{}T00:00:00Z", index + 1);
        let reply = call(
            &app,
            "POST",
            &format!("{V1}/orgs/acme/budgets"),
            Some(json!({"scope": "org", "period": period, "limit_usd": sent, "effective_from": effective_from})),
        )
        .await;

        // Assert
        assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
        assert_eq!(reply.body["limit_usd"], shown);
        assert_eq!(
            micros_of(&reply.body["limit_usd"]),
            reply.body["limit_micros"].as_i64().unwrap()
        );
    }
    let tokens_only = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/budgets"),
        Some(json!({"scope": "org", "period": "monthly", "limit_tokens": 10})),
    )
    .await;
    assert_eq!(tokens_only.body["limit_usd"], Value::Null);
    let listed = call(&app, "GET", &format!("{V1}/orgs/acme/budgets"), None).await;
    for budget in listed.body["data"].as_array().unwrap() {
        match budget["limit_micros"].as_i64() {
            Some(micros) => assert_eq!(micros_of(&budget["limit_usd"]), micros),
            None => assert_eq!(budget["limit_usd"], Value::Null),
        }
    }
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn list_budgets_shows_limit_tool_calls_for_a_tool_calls_only_budget(pool: PgPool) {
    // Arrange: seed an org with a tool-calls-only budget.
    let app = admin(&pool);
    let source = r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[budgets]]
org = "acme"
scope = "org"
period = "daily"
limit_tool_calls = 300
"#;
    garmr::admin::seed::Seed::parse(source)
        .expect("parse")
        .apply(&pool)
        .await
        .expect("apply");

    // Act
    let listed = call(&app, "GET", &format!("{V1}/orgs/acme/budgets"), None).await;

    // Assert
    assert_eq!(listed.status, StatusCode::OK, "{listed:?}");
    let items = listed.body["data"].as_array().expect("data array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["enabled"], true);
    assert_eq!(items[0]["limit_micros"], Value::Null);
    assert_eq!(items[0]["limit_usd"], Value::Null);
    assert_eq!(items[0]["limit_tokens"], Value::Null);
    assert_eq!(items[0]["limit_tool_calls"], 300);
}

#[sqlx::test]
async fn price_overrides_spend_and_the_catalog_show_dollars(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let rates = json!({
        "input": "2.5", "output": "12", "cache_write_5m": "3.125",
        "cache_write_1h": "5", "cache_read": "0.25"
    });

    // Act
    let created = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/price-overrides"),
        Some(json!({"model": "claude-fable-5-1", "rates_usd_per_mtok": rates})),
    )
    .await;
    let listed = call(
        &app,
        "GET",
        &format!("{V1}/orgs/acme/price-overrides"),
        None,
    )
    .await;
    let spend = call(&app, "GET", &format!("{V1}/orgs/acme/spend"), None).await;
    let catalog = call(&app, "GET", &format!("{V1}/catalog"), None).await;

    // Assert
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    for version in [&created.body, &listed.body["data"][0]] {
        for (field, shown) in [
            ("input", "2.50"),
            ("output", "12.00"),
            ("cache_write_5m", "3.125"),
            ("cache_write_1h", "5.00"),
            ("cache_read", "0.25"),
        ] {
            let usd = &version[format!("{field}_usd")];
            assert_eq!(usd, shown, "{field}");
            assert_eq!(
                micros_of(usd),
                version[format!("{field}_micros")].as_i64().unwrap()
            );
        }
    }
    let period = &spend.body["data"][0]["periods"][0];
    assert_eq!(period["spent_usd"], "0.00");
    assert_eq!(period["spent_micros"], 0);
    let model = &catalog.body["models"][0];
    for field in [
        "input",
        "output",
        "cache_write_5m",
        "cache_write_1h",
        "cache_read",
    ] {
        assert_eq!(
            micros_of(&model["rates_usd_per_mtok"][field]),
            model["rates_micros_per_mtok"][field].as_i64().unwrap(),
            "{field}"
        );
    }
}
