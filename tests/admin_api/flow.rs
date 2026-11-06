//! Changes through the API: each audited once, keys issued once and live
//! on the gateway within a second, and the read views.

use std::time::Duration;

use axum::http::{StatusCode, header::CACHE_CONTROL};
use garmr::{identity::KeyStore, request_id::REQUEST_ID_HEADER};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::fixtures::{Reply, TOKEN, admin, admin_with_refresher, call, call_as, tenant, within};

async fn audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The newest audit row's actor, action and request ID.
async fn last_audit(pool: &PgPool) -> (String, String, Option<String>) {
    sqlx::query_as("SELECT actor, action, request_id FROM admin_audit ORDER BY id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_new_key_is_shown_once_stored_as_its_hash_and_works_within_a_second(pool: PgPool) {
    // Arrange
    let (app, cache, _refresher) = admin_with_refresher(&pool).await;
    let tenant = tenant(&app).await;

    // Act
    let created = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", tenant.membership),
        Some(json!({"label": "laptop"})),
    )
    .await;

    // Assert: the secret comes back once, uncached.
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert_eq!(created.headers[CACHE_CONTROL], "no-store");
    let secret = created.body["secret"].as_str().expect("secret").to_owned();
    let key_id = created.body["key"]["id"].as_str().unwrap().to_owned();
    // Only its hash is stored.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT key_sha256 FROM keys WHERE id = $1::uuid")
        .bind(&key_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, Sha256::digest(secret.as_bytes()).to_vec());
    // Listing never shows the secret or the hash.
    let listed = call(
        &app,
        "GET",
        &format!("/admin/v1/memberships/{}/keys", tenant.membership),
        None,
    )
    .await;
    let text = listed.body.to_string();
    assert!(!text.contains(&secret));
    assert!(!text.contains("sha256"), "{text}");
    assert_eq!(listed.body["data"][0]["id"], key_id.as_str());
    // The gateway accepts it within a second.
    let accepted = within(Duration::from_secs(1), || async {
        cache.resolve(&secret).await.unwrap().is_some()
    })
    .await;
    assert!(
        accepted.is_some(),
        "the new key was not accepted within 1 s"
    );
}

#[sqlx::test]
async fn an_imported_key_is_registered_by_hash_without_a_secret(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let hash = "ab".repeat(32);

    // Act
    let created = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", tenant.membership),
        Some(json!({"label": "moved", "key_sha256": hash})),
    )
    .await;

    // Assert
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert!(created.body.get("secret").is_none(), "{:?}", created.body);
    assert_eq!(created.body["key"]["label"], "moved");
}

/// Sends a change and checks it wrote exactly one audit row, as `actor`,
/// with the response's request ID.
async fn audited(
    pool: &PgPool,
    actor: &str,
    action: &str,
    send: impl std::future::Future<Output = Reply>,
) -> Reply {
    let before = audit_rows(pool).await;
    let reply = send.await;
    assert!(reply.status.is_success(), "{action}: {reply:?}");
    assert_eq!(audit_rows(pool).await, before + 1, "{action}");
    let (logged_actor, logged, request_id) = last_audit(pool).await;
    assert_eq!(logged_actor, actor, "{action}");
    assert_eq!(logged, action);
    assert_eq!(
        request_id.as_deref(),
        reply.headers[REQUEST_ID_HEADER].to_str().ok(),
        "{action}"
    );
    reply
}

/// One change of each kind, made with `token`: each writes one audit row
/// naming `actor`.
async fn every_change_writes_one_audit_row_as(pool: PgPool, token: &str, actor: &str) {
    // Arrange
    let app = admin(&pool);
    let org = audited(
        &pool,
        actor,
        "org.create",
        call_as(
            &app,
            token,
            "POST",
            "/admin/v1/orgs",
            Some(json!({"slug": "acme", "name": "Acme"})),
        ),
    )
    .await
    .id();
    let orgs = format!("/admin/v1/orgs/{org}");

    // Act + Assert, one change of each kind.
    audited(
        &pool,
        actor,
        "org.update",
        call_as(
            &app,
            token,
            "PATCH",
            &orgs,
            Some(json!({"name": "Acme Inc"})),
        ),
    )
    .await;
    let team = audited(
        &pool,
        actor,
        "team.create",
        call_as(
            &app,
            token,
            "POST",
            &format!("{orgs}/teams"),
            Some(json!({"slug": "payments", "name": "Payments"})),
        ),
    )
    .await
    .id();
    audited(
        &pool,
        actor,
        "team.update",
        call_as(
            &app,
            token,
            "PATCH",
            &format!("/admin/v1/teams/{team}"),
            Some(json!({"name": "Pay"})),
        ),
    )
    .await;
    let developer = audited(
        &pool,
        actor,
        "developer.create",
        call_as(
            &app,
            token,
            "POST",
            &format!("{orgs}/developers"),
            Some(json!({"slug": "alice", "display_name": "Alice", "email": "alice@example.com"})),
        ),
    )
    .await
    .id();
    let updated = audited(
        &pool,
        actor,
        "developer.update",
        call_as(
            &app,
            token,
            "PATCH",
            &format!("/admin/v1/developers/{developer}"),
            Some(json!({"email": null})),
        ),
    )
    .await;
    assert_eq!(updated.body["email"], Value::Null);
    let membership = audited(
        &pool,
        actor,
        "membership.add",
        call_as(
            &app,
            token,
            "POST",
            &format!("/admin/v1/teams/{team}/memberships"),
            Some(json!({"developer_id": developer})),
        ),
    )
    .await
    .id();
    let key = audited(
        &pool,
        actor,
        "key.create",
        call_as(
            &app,
            token,
            "POST",
            &format!("/admin/v1/memberships/{membership}/keys"),
            Some(json!({"label": "laptop"})),
        ),
    )
    .await;
    let key = key.body["key"]["id"].as_str().unwrap().to_owned();
    audited(
        &pool,
        actor,
        "key.set_expiry",
        call_as(
            &app,
            token,
            "PATCH",
            &format!("/admin/v1/keys/{key}"),
            Some(json!({"expires_at": "2099-01-01T00:00:00Z"})),
        ),
    )
    .await;
    audited(
        &pool,
        actor,
        "key.revoke",
        call_as(
            &app,
            token,
            "POST",
            &format!("/admin/v1/keys/{key}/revoke"),
            None,
        ),
    )
    .await;
    audited(&pool, actor, "budget.create", call_as(&app, token, "POST", &format!("{orgs}/budgets"), Some(json!({"scope": "developer", "membership_id": membership, "period": "monthly", "limit_usd": "12.50"})))).await;
    audited(
        &pool,
        actor,
        "budget.disable",
        call_as(
            &app,
            token,
            "POST",
            &format!("{orgs}/budgets/disable"),
            Some(json!({"scope": "developer", "membership_id": membership, "period": "monthly"})),
        ),
    )
    .await;
    audited(
        &pool,
        actor,
        "policy.set",
        call_as(
            &app,
            token,
            "POST",
            &format!("{orgs}/policies"),
            Some(
                json!({"team_id": team, "enforcement": "strict", "on_store_unavailable": "block"}),
            ),
        ),
    )
    .await;
    audited(
        &pool,
        actor,
        "price_override.create",
        call_as(
            &app,
            token,
            "POST",
            &format!("{orgs}/price-overrides"),
            Some(json!({"discount_ppm": 100_000})),
        ),
    )
    .await;
    audited(
        &pool,
        actor,
        "membership.remove",
        call_as(
            &app,
            token,
            "DELETE",
            &format!("/admin/v1/memberships/{membership}"),
            None,
        ),
    )
    .await;
}

#[sqlx::test]
async fn every_change_writes_one_audit_row(pool: PgPool) {
    every_change_writes_one_audit_row_as(pool, TOKEN, "bootstrap-admin").await;
}

#[sqlx::test]
async fn every_change_made_with_an_admin_key_names_the_key(pool: PgPool) {
    // Arrange: a key issued with the bootstrap token.
    let issued = call(
        &admin(&pool),
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "ci"})),
    )
    .await;
    assert_eq!(issued.status, StatusCode::CREATED, "{issued:?}");
    let secret = issued.body["secret"].as_str().unwrap().to_owned();

    // Act + Assert
    every_change_writes_one_audit_row_as(pool, &secret, "admin-key:ci").await;
}

#[sqlx::test]
async fn reads_change_nothing(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let before = audit_rows(&pool).await;
    let orgs = format!("/admin/v1/orgs/{}", tenant.org);

    // Act
    for path in [
        "/admin/v1/orgs".to_owned(),
        format!("{orgs}/teams"),
        format!("{orgs}/developers"),
        format!("/admin/v1/teams/{}/memberships", tenant.team),
        format!("/admin/v1/memberships/{}/keys", tenant.membership),
        format!("{orgs}/budgets"),
        format!("{orgs}/policies"),
        format!("{orgs}/price-overrides"),
        format!("{orgs}/spend"),
        "/admin/v1/catalog".to_owned(),
        "/admin/v1/audit".to_owned(),
    ] {
        let reply = call(&app, "GET", &path, None).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {reply:?}");
    }

    // Assert
    assert_eq!(audit_rows(&pool).await, before);
}

#[sqlx::test]
async fn the_audit_log_pages_by_id(pool: PgPool) {
    // Arrange: an org, team, developer and membership: four rows.
    let app = admin(&pool);
    tenant(&app).await;

    // Act
    let mut seen = Vec::new();
    let mut after: Option<i64> = None;
    loop {
        let path = match after {
            Some(after) => format!("/admin/v1/audit?limit=3&after={after}"),
            None => "/admin/v1/audit?limit=3".to_owned(),
        };
        let page = call(&app, "GET", &path, None).await;
        assert_eq!(page.status, StatusCode::OK, "{page:?}");
        seen.extend(page.body["data"].as_array().unwrap().iter().map(|entry| {
            (
                entry["id"].as_i64().unwrap(),
                entry["action"].as_str().unwrap().to_owned(),
            )
        }));
        match page.body["next_after"].as_i64() {
            Some(next) => after = Some(next),
            None => break,
        }
    }

    // Assert
    let actions: Vec<&str> = seen.iter().map(|(_, action)| action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "org.create",
            "team.create",
            "developer.create",
            "membership.add"
        ]
    );
    assert!(seen.windows(2).all(|pair| pair[0].0 < pair[1].0));
}

#[sqlx::test]
async fn spend_shows_every_subject_and_current_period(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;

    // Act
    let reply = call(
        &app,
        "GET",
        &format!("/admin/v1/orgs/{}/spend", tenant.org),
        None,
    )
    .await;

    // Assert: the org, its team and its membership, each with three periods.
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let subjects = reply.body["data"].as_array().unwrap();
    let mut kinds: Vec<&str> = subjects
        .iter()
        .map(|subject| subject["subject_kind"].as_str().unwrap())
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["membership", "org", "team"]);
    for subject in subjects {
        let periods: Vec<&str> = subject["periods"]
            .as_array()
            .unwrap()
            .iter()
            .map(|period| period["period"].as_str().unwrap())
            .collect();
        assert_eq!(periods, ["daily", "weekly", "monthly"]);
        assert_eq!(subject["periods"][0]["spent_micros"], 0);
    }
}

#[sqlx::test]
async fn the_policy_in_effect_is_the_gateway_s(pool: PgPool) {
    // Arrange: the org blocks during outages; the team then asks for loose
    // enforcement, which can't loosen the org's strict default.
    let (app, cache, _refresher) = admin_with_refresher(&pool).await;
    let tenant = tenant(&app).await;
    let policies = format!("/admin/v1/orgs/{}/policies", tenant.org);
    call(
        &app,
        "POST",
        &policies,
        Some(json!({"on_store_unavailable": "block"})),
    )
    .await;
    call(
        &app,
        "POST",
        &policies,
        Some(json!({"team_id": tenant.team, "enforcement": "loose"})),
    )
    .await;
    let org_id: uuid::Uuid = tenant.org.parse().unwrap();
    within(Duration::from_secs(1), || async {
        cache
            .snapshot()
            .rules(org_id)
            .is_some_and(|rules| rules.policies.len() == 2)
    })
    .await
    .expect("the gateway reloads within 1 s");

    // Act
    let org = call(
        &app,
        "GET",
        &format!("/admin/v1/orgs/{}/policy", tenant.org),
        None,
    )
    .await;
    let team = call(
        &app,
        "GET",
        &format!("/admin/v1/teams/{}/policy", tenant.team),
        None,
    )
    .await;

    // Assert
    assert_eq!(org.status, StatusCode::OK, "{org:?}");
    assert_eq!(org.body["on_store_unavailable"], "block");
    assert_eq!(org.body["enforcement"], "strict");
    assert_eq!(team.body["on_store_unavailable"], "block");
    assert_eq!(team.body["enforcement"], "strict");
}

#[sqlx::test]
async fn the_catalog_lists_todays_models_in_micros(pool: PgPool) {
    // Act
    let reply = call(&admin(&pool), "GET", "/admin/v1/catalog", None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["provider"], "anthropic");
    let models = reply.body["models"].as_array().unwrap();
    assert!(!models.is_empty());
    assert!(
        models
            .iter()
            .all(|model| model["rates_micros_per_mtok"]["input"].as_i64().unwrap() > 0)
    );
}

#[sqlx::test]
async fn spend_shows_counted_spend_and_pages_by_subject(pool: PgPool) {
    // Arrange: $1.50 and 300 tokens counted for the membership this month.
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start,
                                     spent_micros, spent_tokens)
         VALUES ('membership', $1::uuid, 'monthly', date_trunc('month', now() AT TIME ZONE 'UTC')::date,
                 1500000, 300)",
    )
    .bind(&tenant.membership)
    .execute(&pool)
    .await
    .unwrap();
    let spend = format!("/admin/v1/orgs/{}/spend", tenant.org);

    // Act: one subject per page.
    let mut pages = Vec::new();
    let mut path = format!("{spend}?limit=1");
    loop {
        let page = call(&app, "GET", &path, None).await;
        assert_eq!(page.status, StatusCode::OK, "{page:?}");
        pages.push(page.body["data"].clone());
        match page.body["next_after"].as_str() {
            Some(next) => path = format!("{spend}?limit=1&after={next}"),
            None => break,
        }
    }

    // Assert: three subjects (and a final empty page), the membership's
    // monthly spend shown.
    let subjects: Vec<&Value> = pages
        .iter()
        .flat_map(|page| page.as_array().unwrap())
        .collect();
    assert_eq!(subjects.len(), 3);
    let membership = subjects
        .iter()
        .find(|subject| subject["subject_id"] == tenant.membership.as_str())
        .expect("the membership");
    assert_eq!(membership["periods"][2]["period"], "monthly");
    assert_eq!(membership["periods"][2]["spent_micros"], 1_500_000);
    assert_eq!(membership["periods"][2]["spent_tokens"], 300);
    assert_eq!(membership["periods"][0]["spent_micros"], 0);
}
