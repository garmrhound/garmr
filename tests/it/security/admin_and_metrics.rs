//! Security regressions for rotation area 3: the admin API (bootstrap token vs
//! admin service keys, single-port mode, cross-tenant integrity and concurrency
//! isolation) and the metrics bearer token.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{
        HeaderValue, Request, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER, WWW_AUTHENTICATE},
    },
};
use garmr::{
    AppState, build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, Secret},
    control::{ControlCache, ControlSnapshot},
    identity::hash_key,
    metrics::{Metrics, MetricsSink, ModelLabels},
    metrics_api::{MetricsState, build_metrics_app},
    pricing::Catalog,
    provider::{Providers, Upstream},
    record::outbox::{Forward, Outbox},
    single_port,
    store_mode::{STORE_MODE_HEADER, StoreMode},
};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::{LiveServer, send_http1_on_socket};
use crate::{
    admin_api::fixtures::{
        Captured, TOKEN as ADMIN_TOKEN, admin, admin_with_cache, admin_with_refresher, call,
        call_as, request as admin_request, send as send_admin, tenant, within,
    },
    common::{ALICE_KEY, REAL_ANTHROPIC_KEY, RecordingSink, alice_store, gate::allow_all},
};

const METRICS_TOKEN: &str = "metrics-token-0123456789abcdef-0123456789";

async fn raw_send_oneshot(
    app: &Router,
    request: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn gateway_with_cache(cache: Arc<ControlCache>, upstream_url: &str) -> Router {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "{upstream_url}"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"
"#
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("valid gateway config");
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    );
    build_app(AppState::from_providers(cache, providers, allow_all()))
}

#[test]
fn config_refuses_admin_without_database_short_tokens_and_unprotected_remote_metrics() {
    struct ConfigCase<'a> {
        label: &'a str,
        toml: &'a str,
        env: &'a [(&'a str, &'a str)],
        expected: &'a str,
    }

    // Arrange
    let cases = [
        ConfigCase {
            label: "admin without database",
            toml: "[admin]\n",
            env: &[
                ("GARMR_ALLOW_EPHEMERAL", "1"),
                ("GARMR_ADMIN_TOKEN", ADMIN_TOKEN),
                (ANTHROPIC_API_KEY_ENV, REAL_ANTHROPIC_KEY),
            ],
            expected: "[admin] needs a database",
        },
        ConfigCase {
            label: "31-byte GARMR_ADMIN_TOKEN",
            toml: "[database]\n[admin]\n",
            env: &[
                (DATABASE_URL_ENV, "postgres://localhost/garmr"),
                (
                    "GARMR_ADMIN_TOKEN",
                    "short-31-bytes-0123456789abcdef"[..31].as_ref(),
                ),
                (ANTHROPIC_API_KEY_ENV, REAL_ANTHROPIC_KEY),
            ],
            expected: "must be at least 32 bytes",
        },
        ConfigCase {
            label: "remote metrics without token",
            toml: "[database]\n[metrics]\nlisten_addr = \"0.0.0.0:19464\"\n",
            env: &[
                (DATABASE_URL_ENV, "postgres://localhost/garmr"),
                (ANTHROPIC_API_KEY_ENV, REAL_ANTHROPIC_KEY),
            ],
            expected: "metrics.listen_addr is beyond loopback",
        },
        ConfigCase {
            label: "remote single-port metrics without token",
            toml: "[server]\nlisten_addr = \"0.0.0.0:18080\"\nsingle_port = true\n[database]\n[metrics]\n",
            env: &[
                (DATABASE_URL_ENV, "postgres://localhost/garmr"),
                (ANTHROPIC_API_KEY_ENV, REAL_ANTHROPIC_KEY),
            ],
            expected: "metrics.listen_addr is beyond loopback",
        },
        ConfigCase {
            label: "31-byte GARMR_METRICS_TOKEN",
            toml: "[database]\n[metrics]\n",
            env: &[
                (DATABASE_URL_ENV, "postgres://localhost/garmr"),
                ("GARMR_METRICS_TOKEN", "0123456789012345678901234567890"),
                (ANTHROPIC_API_KEY_ENV, REAL_ANTHROPIC_KEY),
            ],
            expected: "GARMR_METRICS_TOKEN must be at least 32 bytes",
        },
        ConfigCase {
            label: "admin.listen_addr set under single_port",
            toml: "[server]\nsingle_port = true\n[database]\n[admin]\nlisten_addr = \"127.0.0.1:18081\"\n",
            env: &[
                (DATABASE_URL_ENV, "postgres://localhost/garmr"),
                ("GARMR_ADMIN_TOKEN", ADMIN_TOKEN),
                (ANTHROPIC_API_KEY_ENV, REAL_ANTHROPIC_KEY),
            ],
            expected: "admin.listen_addr can't be set with server.single_port = true",
        },
    ];

    for case in cases {
        // Act
        let err = Config::parse(case.toml, |name| {
            case.env
                .iter()
                .find_map(|(k, v)| (*k == name).then(|| (*v).to_string()))
        })
        .expect_err(case.label);

        // Assert
        let message = err.to_string();
        assert!(
            message.contains(case.expected),
            "{}: expected {:?} in {message:?}",
            case.label,
            case.expected
        );
    }
}

#[sqlx::test]
async fn unauthenticated_admin_routes_return_401_before_slug_lookup(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let _ = tenant(&app).await;
    let protected = [
        ("GET", "/admin/v1/orgs"),
        ("POST", "/admin/v1/orgs"),
        ("PATCH", "/admin/v1/orgs/acme"),
        ("GET", "/admin/v1/audit"),
        ("GET", "/admin/v1/admin-keys"),
        ("POST", "/admin/v1/admin-keys"),
        ("GET", "/admin/v1/orgs/nonexistent-slug/teams"),
    ];

    for (verb, uri) in protected {
        // Act
        let reply = send_admin(&app, admin_request(verb, uri, None, None)).await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{verb} {uri}");
        assert_eq!(reply.headers[WWW_AUTHENTICATE], "Bearer", "{verb} {uri}");
    }

    let unknown = send_admin(
        &app,
        admin_request("GET", "/admin/v1/does-not-exist", None, None),
    )
    .await;
    let unauth_delete =
        send_admin(&app, admin_request("DELETE", "/admin/v1/orgs", None, None)).await;
    let auth_delete = call(&app, "DELETE", "/admin/v1/orgs", None).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unauth_delete.status, StatusCode::UNAUTHORIZED);
    assert_eq!(auth_delete.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[sqlx::test]
async fn admin_rejects_ambiguous_headers_wrong_credentials_and_query_tokens(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let minted_key = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "gw-1"})),
    )
    .await;
    let gw_secret = minted_key.body["secret"].as_str().unwrap().to_owned();

    let mut x_api_admin = admin_request("GET", "/admin/v1/orgs", None, None);
    x_api_admin
        .headers_mut()
        .insert("x-api-key", ADMIN_TOKEN.parse().unwrap());

    let mut x_api_gw = admin_request("GET", "/admin/v1/orgs", None, None);
    x_api_gw
        .headers_mut()
        .insert("x-api-key", gw_secret.parse().unwrap());

    let mut dup_auth = admin_request("GET", "/admin/v1/orgs", None, None);
    let valid_bearer = HeaderValue::from_str(&format!("Bearer {ADMIN_TOKEN}")).unwrap();
    dup_auth
        .headers_mut()
        .append(AUTHORIZATION, valid_bearer.clone());
    dup_auth.headers_mut().append(AUTHORIZATION, valid_bearer);

    let rejected = [
        ("x-api-key with bootstrap token", x_api_admin),
        ("x-api-key with gateway key", x_api_gw),
        (
            "Bearer gateway key",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Bearer {gw_secret}")),
                None,
            ),
        ),
        (
            "Bearer metrics token",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Bearer {METRICS_TOKEN}")),
                None,
            ),
        ),
        (
            "Basic scheme",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Basic {ADMIN_TOKEN}")),
                None,
            ),
        ),
        (
            "Token scheme",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Token {ADMIN_TOKEN}")),
                None,
            ),
        ),
        (
            "double space after Bearer",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Bearer  {ADMIN_TOKEN}")),
                None,
            ),
        ),
        (
            "tab after Bearer",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Bearer\t{ADMIN_TOKEN}")),
                None,
            ),
        ),
        (
            "trailing text after token",
            admin_request(
                "GET",
                "/admin/v1/orgs",
                Some(&format!("Bearer {ADMIN_TOKEN} extra")),
                None,
            ),
        ),
        (
            "empty Bearer value",
            admin_request("GET", "/admin/v1/orgs", Some("Bearer "), None),
        ),
        ("duplicate Authorization headers", dup_auth),
        (
            "unauthenticated query token",
            admin_request(
                "GET",
                &format!("/admin/v1/orgs?token={ADMIN_TOKEN}"),
                None,
                None,
            ),
        ),
    ];

    for (label, req) in rejected {
        // Act
        let reply = send_admin(&app, req).await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{label}: {reply:?}");
    }

    // Case-insensitive Bearer scheme is valid RFC 9110 auth; query `?token=`
    // when authenticated is rejected as an unknown query parameter (400).
    let mixed_scheme = send_admin(
        &app,
        admin_request(
            "GET",
            "/admin/v1/orgs",
            Some(&format!("bEaReR {ADMIN_TOKEN}")),
            None,
        ),
    )
    .await;
    let query_with_auth = call(
        &app,
        "GET",
        &format!("/admin/v1/orgs?token={ADMIN_TOKEN}"),
        None,
    )
    .await;
    assert_eq!(mixed_scheme.status, StatusCode::OK);
    assert_eq!(query_with_auth.status, StatusCode::BAD_REQUEST);

    // Non-ASCII bytes in Authorization over raw TCP must return 401.
    let server = LiveServer::start(app).await;
    let mut raw =
        b"GET /admin/v1/orgs HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer ".to_vec();
    raw.extend_from_slice(&[0xff; 36]);
    raw.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    let (raw_reply, _) = server.raw_send(&raw, Duration::from_secs(2)).await;
    server.shutdown().await;
    assert!(raw_reply.starts_with(b"HTTP/1.1 401 "));
}

#[sqlx::test]
async fn admin_key_cannot_issue_admin_keys(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let created = call(
        &app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "ci-bot"})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert_eq!(created.headers[CACHE_CONTROL], "no-store");
    let admin_key = created.body["secret"].as_str().unwrap().to_owned();
    assert!(admin_key.starts_with("sk-garmr-admin-"));

    // Act
    let escalated = call_as(
        &app,
        &admin_key,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "backdoor"})),
    )
    .await;

    // Assert
    assert_eq!(escalated.status, StatusCode::FORBIDDEN, "{escalated:?}");
    assert_eq!(escalated.kind(), "permission_error");
}

#[sqlx::test]
async fn admin_key_names_forbid_spoof_shapes_and_audit_prefixes_actor_with_no_hashes(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let gw_created = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "laptop"})),
    )
    .await;
    assert_eq!(gw_created.headers[CACHE_CONTROL], "no-store");
    let gw_secret = gw_created.body["secret"].as_str().unwrap().to_owned();

    for bad_name in [
        "0f8e2a1c-1111-4222-8333-444455556666",
        "admin-key:root",
        "../evil",
        "UPPER",
        "with space",
        "bad\u{202e}name",
    ] {
        let reply = call(
            &app,
            "POST",
            "/admin/v1/admin-keys",
            Some(json!({"name": bad_name})),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "name {bad_name:?} should fail: {reply:?}"
        );
    }

    // Act: issue an admin key literally named "bootstrap-admin" and create an org with it.
    let named_boot = call(
        &app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "bootstrap-admin"})),
    )
    .await;
    assert_eq!(named_boot.status, StatusCode::CREATED);
    let ak_secret = named_boot.body["secret"].as_str().unwrap().to_owned();
    let org_b = call_as(
        &app,
        &ak_secret,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "beta", "name": "Beta Org"})),
    )
    .await;
    assert_eq!(org_b.status, StatusCode::CREATED);
    let org_b_id = org_b.id();

    let listed_keys = call(&app, "GET", "/admin/v1/admin-keys", None).await;
    let audit = call(&app, "GET", "/admin/v1/audit?limit=500", None).await;

    // Assert
    let entries = audit.body["data"].as_array().unwrap();
    let beta_entry = entries
        .iter()
        .find(|entry| entry["entity_id"] == org_b_id)
        .expect("audit entry for beta org");
    assert_eq!(beta_entry["changed_by"], "admin-key:bootstrap-admin");

    for payload in [&listed_keys.body.to_string(), &audit.body.to_string()] {
        assert!(!payload.contains(&ak_secret));
        assert!(!payload.contains(&gw_secret));
        assert!(!payload.contains("sha256"));
    }
}

#[sqlx::test]
async fn admin_credentials_are_refused_on_gateway_and_metrics(pool: PgPool) {
    // Arrange
    let admin_app = admin(&pool);
    let created = call(
        &admin_app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "ci-bot"})),
    )
    .await;
    let admin_key = created.body["secret"].as_str().unwrap().to_owned();

    let cache = Arc::new(alice_store());
    let gateway_app = gateway_with_cache(Arc::clone(&cache), "http://127.0.0.1:9");
    let metrics_secret = Secret::new(METRICS_TOKEN);
    let metrics_app = build_metrics_app(MetricsState::new(
        Arc::new(Metrics::new(false)),
        None,
        cache,
        Some(&metrics_secret),
    ));

    for credential in [ADMIN_TOKEN, admin_key.as_str()] {
        for (verb, uri) in [
            ("GET", "/v1/models"),
            ("GET", "/garmr/v1/budget"),
            ("POST", "/v1/messages"),
            ("POST", "/v1/chat/completions"),
        ] {
            // Act
            let body = if verb == "POST" {
                Body::from("{}")
            } else {
                Body::empty()
            };
            let req = Request::builder()
                .method(verb)
                .uri(uri)
                .header(AUTHORIZATION, format!("Bearer {credential}"))
                .header(CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap();
            let (status, _, _) = raw_send_oneshot(&gateway_app, req).await;

            // Assert
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{verb} {uri}");
        }

        let met_req = Request::get("/metrics")
            .header(AUTHORIZATION, format!("Bearer {credential}"))
            .body(Body::empty())
            .unwrap();
        let (met_status, _, _) = raw_send_oneshot(&metrics_app, met_req).await;
        assert_eq!(met_status, StatusCode::UNAUTHORIZED);
    }
}

#[sqlx::test]
async fn admin_key_self_revocation_takes_effect_immediately_on_same_keepalive_socket(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let created = call(
        &app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "self-revoke"})),
    )
    .await;
    let key_id = created.body["key"]["id"].as_str().unwrap().to_owned();
    let secret = created.body["secret"].as_str().unwrap().to_owned();

    let past = (OffsetDateTime::now_utc() - time::Duration::seconds(10))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let past_reply = call(
        &app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "past-key", "expires_at": past})),
    )
    .await;
    assert_eq!(past_reply.status, StatusCode::BAD_REQUEST);

    let expires_at = OffsetDateTime::now_utc() + time::Duration::milliseconds(1500);
    let soon = expires_at
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let expiring = call(
        &app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "short-ak", "expires_at": soon})),
    )
    .await;
    assert_eq!(expiring.status, StatusCode::CREATED);
    let expiring_secret = expiring.body["secret"].as_str().unwrap().to_owned();
    assert_eq!(
        call_as(&app, &expiring_secret, "GET", "/admin/v1/orgs", None)
            .await
            .status,
        StatusCode::OK
    );

    let server = LiveServer::start(app.clone()).await;
    let mut socket = TcpStream::connect(server.addr()).await.unwrap();

    // Act: authenticate -> self-revoke -> authenticate again at 0 ms on the SAME socket.
    let get_orgs = format!(
        "GET /admin/v1/orgs HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {secret}\r\n\r\n"
    );
    let revoke_self = format!(
        "POST /admin/v1/admin-keys/{key_id}/revoke HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Authorization: Bearer {secret}\r\nContent-Length: 0\r\n\r\n"
    );
    let (st1, _, _) = send_http1_on_socket(&mut socket, get_orgs.as_bytes()).await;
    let (st2, _, _) = send_http1_on_socket(&mut socket, revoke_self.as_bytes()).await;
    let (st3, _, _) = send_http1_on_socket(&mut socket, get_orgs.as_bytes()).await;
    drop(socket);
    server.shutdown().await;

    let double_revoke = call(
        &app,
        "POST",
        &format!("/admin/v1/admin-keys/{key_id}/revoke"),
        None,
    )
    .await;
    while OffsetDateTime::now_utc() <= expires_at + time::Duration::milliseconds(100) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after_expiry = call_as(&app, &expiring_secret, "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!((st1, st2, st3), (200, 200, 401));
    assert_eq!(double_revoke.status, StatusCode::CONFLICT);
    assert_eq!(after_expiry.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn revoked_gateway_key_hash_cannot_be_reimported_and_zero_hash_is_refused(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let raw_key = format!("sk-garmr-{}", "ab".repeat(32));
    let digest_hex = hash_key(&raw_key)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();

    let imported = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "imported-1", "key_sha256": digest_hex})),
    )
    .await;
    assert_eq!(imported.status, StatusCode::CREATED);
    let key_id = imported.body["key"]["id"].as_str().unwrap().to_owned();

    let revoked = call(
        &app,
        "POST",
        &format!("/admin/v1/keys/{key_id}/revoke"),
        None,
    )
    .await;
    assert_eq!(revoked.status, StatusCode::OK);

    // Act
    let reimported = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "imported-2", "key_sha256": digest_hex})),
    )
    .await;
    let zero_hash = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "zero", "key_sha256": "0".repeat(64)})),
    )
    .await;

    // Assert
    assert_eq!(reimported.status, StatusCode::CONFLICT, "{reimported:?}");
    assert!(reimported.message().contains("keys_sha256_unique"));
    assert_eq!(zero_hash.status, StatusCode::BAD_REQUEST, "{zero_hash:?}");
}

#[sqlx::test]
async fn restoring_removed_membership_or_archiving_org_keeps_gateway_keys_inactive(pool: PgPool) {
    // Arrange
    let (admin, cache, _refresher) = admin_with_refresher(&pool).await;
    let org = call(
        &admin,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme2", "name": "Acme 2"})),
    )
    .await
    .id();
    let team = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/teams"),
        Some(json!({"slug": "core", "name": "Core"})),
    )
    .await
    .id();
    let member = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "eve", "display_name": "Eve"})),
    )
    .await
    .id();
    let membership = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{team}/memberships"),
        Some(json!({"member_id": member})),
    )
    .await
    .id();

    let key1_created = call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{membership}/keys"),
        Some(json!({"label": "eve-1"})),
    )
    .await;
    let key1 = key1_created.body["secret"].as_str().unwrap().to_owned();
    let key1_hash = hash_key(&key1);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&key1_hash, OffsetDateTime::now_utc())
                .is_some()
        }
    })
    .await
    .expect("eve-1 active");

    let gateway = gateway_with_cache(Arc::clone(&cache), "http://127.0.0.1:9");
    let models_req = |key: &str| {
        Request::get("/v1/models")
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        raw_send_oneshot(&gateway, models_req(&key1)).await.0,
        StatusCode::OK
    );

    // Act 1: remove membership, then restore the same member on the team.
    let removed = call(
        &admin,
        "DELETE",
        &format!("/admin/v1/memberships/{membership}"),
        None,
    )
    .await;
    assert_eq!(removed.status, StatusCode::OK);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&key1_hash, OffsetDateTime::now_utc())
                .is_none()
        }
    })
    .await
    .expect("eve-1 evicted on membership removal");
    assert_eq!(
        raw_send_oneshot(&gateway, models_req(&key1)).await.0,
        StatusCode::UNAUTHORIZED
    );

    let restored = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{team}/memberships"),
        Some(json!({"member_id": member})),
    )
    .await;
    assert_eq!(restored.status, StatusCode::CREATED);
    assert_eq!(restored.id(), membership);

    // Mint a second key after restoration so we can verify both that `eve-1`
    // stayed revoked and that archiving the org deactivates `eve-2`.
    let key2_created = call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{membership}/keys"),
        Some(json!({"label": "eve-2"})),
    )
    .await;
    let key2 = key2_created.body["secret"].as_str().unwrap().to_owned();
    let key2_hash = hash_key(&key2);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&key2_hash, OffsetDateTime::now_utc())
                .is_some()
        }
    })
    .await
    .expect("eve-2 active");

    // Assert 1: `eve-1` remains 401 even after `eve-2` loaded into the refreshed snapshot.
    assert_eq!(
        raw_send_oneshot(&gateway, models_req(&key1)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        raw_send_oneshot(&gateway, models_req(&key2)).await.0,
        StatusCode::OK
    );

    // Act 2 & Assert 2: archive the org -> `eve-2` immediately stops working.
    let archived = call(
        &admin,
        "PATCH",
        &format!("/admin/v1/orgs/{org}"),
        Some(json!({"archived": true})),
    )
    .await;
    assert_eq!(archived.status, StatusCode::OK);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&key2_hash, OffsetDateTime::now_utc())
                .is_none()
        }
    })
    .await
    .expect("eve-2 evicted on org archive");
    assert_eq!(
        raw_send_oneshot(&gateway, models_req(&key2)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn secret_in_invalid_admin_json_body_is_not_echoed_or_logged(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let canary = "sk-ant-canary-body-secret-999999";
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(captured.clone())
        .finish();
    let req = admin_request(
        "POST",
        "/admin/v1/orgs",
        Some(&format!("Bearer {ADMIN_TOKEN}")),
        Some(format!(r#"{{"slug":"x","unknown_secret":"{canary}"}}"#)),
    );

    // Act
    let reply = send_admin(&app, req).with_subscriber(subscriber).await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(!reply.body.to_string().contains(canary));
    assert!(!captured.text().contains(canary));
}

#[sqlx::test]
async fn cross_org_entity_references_ambiguous_slugs_and_bidi_display_names_are_refused(
    pool: PgPool,
) {
    // Arrange
    let app = admin(&pool);
    let org_a = call(
        &app,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await
    .id();
    let team_a = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{org_a}/teams"),
        Some(json!({"slug": "shared", "name": "Shared A"})),
    )
    .await
    .id();
    let org_b = call(
        &app,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "beta", "name": "Beta"})),
    )
    .await
    .id();
    let team_b = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{org_b}/teams"),
        Some(json!({"slug": "shared", "name": "Shared B"})),
    )
    .await
    .id();
    let member_b = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{org_b}/members"),
        Some(json!({"slug": "bob", "display_name": "Bob"})),
    )
    .await
    .id();
    let membership_b = call(
        &app,
        "POST",
        &format!("/admin/v1/teams/{team_b}/memberships"),
        Some(json!({"member_id": member_b})),
    )
    .await
    .id();

    // Act
    let ambiguous = call(
        &app,
        "PATCH",
        "/admin/v1/teams/shared",
        Some(json!({"name": "Renamed"})),
    )
    .await;
    let cross_budget_team = call(
        &app,
        "POST",
        "/admin/v1/orgs/acme/budgets",
        Some(json!({"scope": "team", "team_id": team_b, "period": "daily", "limit_usd": "5.00"})),
    )
    .await;
    let cross_budget_member = call(
        &app,
        "POST",
        "/admin/v1/orgs/acme/budgets",
        Some(json!({"scope": "member", "membership_id": membership_b, "period": "daily", "limit_usd": "5.00"})),
    )
    .await;
    let cross_policy = call(
        &app,
        "POST",
        "/admin/v1/orgs/acme/policies",
        Some(json!({"team_id": team_b, "enforcement": "loose"})),
    )
    .await;
    let cross_membership = call(
        &app,
        "POST",
        &format!("/admin/v1/teams/{team_a}/memberships"),
        Some(json!({"member_id": member_b})),
    )
    .await;
    let bidi_member = call(
        &app,
        "POST",
        "/admin/v1/orgs/acme/members",
        Some(json!({"slug": "mallory", "display_name": "Mallory\u{202e}Admin"})),
    )
    .await;

    // Assert
    assert_eq!(ambiguous.status, StatusCode::CONFLICT);
    assert_eq!(ambiguous.kind(), "ambiguous");
    assert_eq!(cross_budget_team.status, StatusCode::NOT_FOUND);
    assert_eq!(cross_budget_member.status, StatusCode::NOT_FOUND);
    assert_eq!(cross_policy.status, StatusCode::NOT_FOUND);
    assert_eq!(cross_membership.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bidi_member.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn admin_body_over_64_kib_is_refused_and_in_flight_cap_isolates_unauthenticated_and_gateway_traffic(
    pool: PgPool,
) {
    // Arrange
    let cache = Arc::new(alice_store());
    let admin_app = admin_with_cache(&pool, Arc::clone(&cache));
    let gateway_app = gateway_with_cache(Arc::clone(&cache), "http://127.0.0.1:9");
    let metrics_secret = Secret::new(METRICS_TOKEN);
    let metrics_app = build_metrics_app(MetricsState::new(
        Arc::new(Metrics::new(false)),
        None,
        cache,
        Some(&metrics_secret),
    ));

    let oversized = call(
        &admin_app,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "big", "name": "a".repeat(65_537)})),
    )
    .await;
    assert_eq!(oversized.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(oversized.kind(), "request_too_large");

    let created = call(
        &admin_app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "slow-holder"})),
    )
    .await;
    let admin_key = created.body["secret"].as_str().unwrap().to_owned();

    let server = LiveServer::start(admin_app.clone()).await;
    let mut slow_sockets = Vec::new();
    let partial = format!(
        "POST /admin/v1/orgs HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Authorization: Bearer {admin_key}\r\nContent-Type: application/json\r\n\
         Content-Length: 100\r\n\r\n{{\"slug\":\"slow"
    );
    for _ in 0..8 {
        let mut sock = TcpStream::connect(server.addr()).await.unwrap();
        sock.write_all(partial.as_bytes()).await.unwrap();
        slow_sockets.push(sock);
    }
    // Wait for all 8 slow sockets to acquire their slots before probing (a
    // probe sent too early can take the 8th slot and bounce slow[7]). If a
    // slow runner still lets a probe through, top up with another slow socket
    // until all 8 slots are held and the probe sees 503 busy.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let ninth = loop {
        let reply = call(&admin_app, "GET", "/admin/v1/orgs", None).await;
        if reply.status == StatusCode::SERVICE_UNAVAILABLE
            || tokio::time::Instant::now() >= deadline
        {
            break reply;
        }
        let mut sock = TcpStream::connect(server.addr()).await.unwrap();
        sock.write_all(partial.as_bytes()).await.unwrap();
        slow_sockets.push(sock);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let unauth_wrong_shape = send_admin(
        &admin_app,
        admin_request(
            "GET",
            "/admin/v1/orgs",
            Some(&format!("Bearer {ALICE_KEY}")),
            None,
        ),
    )
    .await;
    let gw_req = Request::get("/v1/models")
        .header(AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .body(Body::empty())
        .unwrap();
    let (gw_status, _, _) = raw_send_oneshot(&gateway_app, gw_req).await;
    let met_req = Request::get("/metrics")
        .header(AUTHORIZATION, format!("Bearer {METRICS_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let (met_status, _, _) = raw_send_oneshot(&metrics_app, met_req).await;

    drop(slow_sockets);
    server.shutdown().await;

    // Assert
    assert_eq!(ninth.status, StatusCode::SERVICE_UNAVAILABLE, "{ninth:?}");
    assert_eq!(ninth.kind(), "busy");
    assert_eq!(ninth.headers[RETRY_AFTER], "1");
    assert_eq!(unauth_wrong_shape.status, StatusCode::UNAUTHORIZED);
    assert_eq!(gw_status, StatusCode::OK);
    assert_eq!(met_status, StatusCode::OK);
}

#[sqlx::test]
async fn single_port_keepalive_socket_isolates_gateway_admin_and_metrics_credentials(pool: PgPool) {
    // Arrange
    let cache = Arc::new(alice_store());
    let admin_app = admin_with_cache(&pool, Arc::clone(&cache));
    let created = call(
        &admin_app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "sp-ci"})),
    )
    .await;
    let admin_key = created.body["secret"].as_str().unwrap().to_owned();

    let gateway_app = gateway_with_cache(Arc::clone(&cache), "http://127.0.0.1:9");
    let metrics_secret = Secret::new(METRICS_TOKEN);
    let metrics_app = build_metrics_app(MetricsState::new(
        Arc::new(Metrics::new(false)),
        None,
        cache,
        Some(&metrics_secret),
    ));
    let mounted = single_port::mount(gateway_app, Some(admin_app), Some(metrics_app));
    let server = LiveServer::start(mounted).await;
    let mut socket = TcpStream::connect(server.addr()).await.unwrap();

    let gw_bearer = format!("Bearer {ALICE_KEY}");
    let boot_bearer = format!("Bearer {ADMIN_TOKEN}");
    let ak_bearer = format!("Bearer {admin_key}");
    let met_bearer = format!("Bearer {METRICS_TOKEN}");
    let matrix: &[(&str, Option<&str>, u16)] = &[
        ("/healthz", None, 200),
        ("/readyz", None, 200),
        ("/v1/models", None, 401),
        ("/v1/models", Some(&boot_bearer), 401),
        ("/v1/models", Some(&ak_bearer), 401),
        ("/v1/models", Some(&met_bearer), 401),
        ("/v1/models", Some(&gw_bearer), 200),
        ("/admin/v1/orgs", None, 401),
        ("/admin/v1/orgs", Some(&gw_bearer), 401),
        ("/admin/v1/orgs", Some(&met_bearer), 401),
        ("/admin/v1/orgs", Some(&boot_bearer), 200),
        ("/admin/v1/orgs", Some(&ak_bearer), 200),
        ("/metrics", None, 401),
        ("/metrics", Some(&gw_bearer), 401),
        ("/metrics", Some(&boot_bearer), 401),
        ("/metrics", Some(&ak_bearer), 401),
        ("/metrics", Some(&met_bearer), 200),
        ("/admin/v1/orgs", None, 401),
        ("/metrics", None, 401),
        ("/v1/models", None, 401),
    ];

    for (idx, (uri, auth, expected)) in matrix.iter().enumerate() {
        // Act
        let auth_line = auth
            .map(|value| format!("Authorization: {value}\r\n"))
            .unwrap_or_default();
        let raw = format!("GET {uri} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth_line}\r\n");
        let (status, _, body) = send_http1_on_socket(&mut socket, raw.as_bytes()).await;

        // Assert
        assert_eq!(
            status,
            *expected,
            "step {idx} ({uri}, auth={}): {}",
            auth.is_some(),
            String::from_utf8_lossy(&body)
        );
    }
    drop(socket);
    server.shutdown().await;
}

#[sqlx::test]
async fn single_port_non_canonical_paths_never_reach_admin_or_metrics(pool: PgPool) {
    // Arrange
    let cache = Arc::new(alice_store());
    let admin_app = admin_with_cache(&pool, Arc::clone(&cache));
    let _ = call(
        &admin_app,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await;
    let gateway_app = gateway_with_cache(Arc::clone(&cache), "http://127.0.0.1:9");
    let metrics_secret = Secret::new(METRICS_TOKEN);
    let metrics_app = build_metrics_app(
        MetricsState::new(
            Arc::new(Metrics::new(false)),
            None,
            cache,
            Some(&metrics_secret),
        )
        .with_store_mode(StoreMode::Durable),
    );
    let mounted = single_port::mount(gateway_app, Some(admin_app), Some(metrics_app));
    let server = LiveServer::start(mounted).await;

    let probes: &[(&str, &str, u16)] = &[
        ("/admin/v1/orgs", ADMIN_TOKEN, 200),
        ("/admin/v1/orgs/", ADMIN_TOKEN, 404),
        ("/admin", ADMIN_TOKEN, 404),
        ("/admin/", ADMIN_TOKEN, 404),
        ("//admin/v1/orgs", ADMIN_TOKEN, 404),
        ("/admin//v1/orgs", ADMIN_TOKEN, 404),
        ("/admin/v1//orgs", ADMIN_TOKEN, 404),
        ("/admin/./v1/orgs", ADMIN_TOKEN, 404),
        ("/v1/../admin/v1/orgs", ADMIN_TOKEN, 404),
        ("/admin/v1/teams/../orgs", ADMIN_TOKEN, 404),
        ("/%61dmin/v1/orgs", ADMIN_TOKEN, 404),
        ("/admin/%761/orgs", ADMIN_TOKEN, 404),
        ("/admin/v%31/orgs", ADMIN_TOKEN, 404),
        ("/admin/v1/%6frgs", ADMIN_TOKEN, 404),
        ("/admin%2fv1%2forgs", ADMIN_TOKEN, 404),
        ("/ADMIN/v1/orgs", ADMIN_TOKEN, 404),
        ("http://public.example/admin/v1/orgs", ADMIN_TOKEN, 200),
        ("/metrics", METRICS_TOKEN, 200),
        ("/metrics?x=1", METRICS_TOKEN, 200),
        ("/metrics/", METRICS_TOKEN, 404),
        ("//metrics", METRICS_TOKEN, 404),
        ("/%6detrics", METRICS_TOKEN, 404),
        ("/METRICS", METRICS_TOKEN, 404),
        ("http://public.example/metrics", METRICS_TOKEN, 200),
    ];

    for (target, token, expected) in probes {
        // Act
        let raw = format!(
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
             Connection: close\r\n\r\n"
        );
        let (reply, _) = server
            .raw_send(raw.as_bytes(), Duration::from_secs(2))
            .await;
        let text = String::from_utf8_lossy(&reply);

        // Assert
        assert!(
            text.starts_with(&format!("HTTP/1.1 {expected} ")),
            "{target} expected {expected}, got: {text}"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn metrics_requires_single_bearer_token_exposes_no_secrets_and_ephemeral_single_port_omits_admin()
 {
    // Arrange: drive one real gateway call with `per_member = true` metrics so
    // member series exist, then inspect `/metrics` auth and output hygiene.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&upstream)
        .await;

    let catalog = Catalog::built_in().expect("catalog");
    let metrics = Arc::new(Metrics::new(true));
    let sink = Arc::new(Outbox::gateway(
        Some(Arc::new(MetricsSink::new(
            Arc::clone(&metrics),
            Arc::new(ModelLabels::from_catalog(&catalog)),
        ))),
        Arc::new(Forward(Arc::new(RecordingSink::default()))),
    ));
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{}\"\n",
        upstream.uri()
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .unwrap();
    let cache = Arc::new(alice_store());
    let state = AppState::new(
        cache.clone(),
        Upstream::new(&config.upstream.unwrap()).unwrap(),
        allow_all(),
    )
    .unwrap()
    .with_usage_sink(sink)
    .with_metrics(Arc::clone(&metrics))
    .with_store_mode(StoreMode::Ephemeral);
    let gateway_app = build_app(state);

    let msg_req = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "claude-haiku-5-5",
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "hello"}]
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(
        raw_send_oneshot(&gateway_app, msg_req).await.0,
        StatusCode::OK
    );

    let metrics_secret = Secret::new(METRICS_TOKEN);
    let dedicated_metrics = build_metrics_app(
        MetricsState::new(
            Arc::clone(&metrics),
            None,
            Arc::new(ControlCache::new(ControlSnapshot::new([]))),
            Some(&metrics_secret),
        )
        .with_store_mode(StoreMode::Ephemeral),
    );

    // Act & Assert on dedicated metrics router
    let (no_auth, no_auth_headers, _) = raw_send_oneshot(
        &dedicated_metrics,
        Request::get("/metrics").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(no_auth, StatusCode::UNAUTHORIZED);
    assert_eq!(no_auth_headers[WWW_AUTHENTICATE], "Bearer");

    let (x_api, _, _) = raw_send_oneshot(
        &dedicated_metrics,
        Request::get("/metrics")
            .header("x-api-key", METRICS_TOKEN)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(x_api, StatusCode::UNAUTHORIZED);

    let (gw_on_met, _, _) = raw_send_oneshot(
        &dedicated_metrics,
        Request::get("/metrics")
            .header(AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(gw_on_met, StatusCode::UNAUTHORIZED);

    let mut dup_met = Request::get("/metrics").body(Body::empty()).unwrap();
    let bearer = HeaderValue::from_str(&format!("Bearer {METRICS_TOKEN}")).unwrap();
    dup_met.headers_mut().append(AUTHORIZATION, bearer.clone());
    dup_met.headers_mut().append(AUTHORIZATION, bearer);
    assert_eq!(
        raw_send_oneshot(&dedicated_metrics, dup_met).await.0,
        StatusCode::UNAUTHORIZED
    );

    let (other_path, _, _) = raw_send_oneshot(
        &dedicated_metrics,
        Request::get("/healthz")
            .header(AUTHORIZATION, format!("Bearer {METRICS_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(other_path, StatusCode::NOT_FOUND);

    // Act & Assert on ephemeral single_port router (admin omitted)
    let ephemeral_sp = single_port::mount(gateway_app, None, Some(dedicated_metrics));
    let (adm_status, adm_headers, _) = raw_send_oneshot(
        &ephemeral_sp,
        Request::get("/admin/v1/orgs")
            .header(AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(adm_status, StatusCode::NOT_FOUND);
    assert_eq!(adm_headers[STORE_MODE_HEADER], "ephemeral");

    let (met_status, met_headers, met_bytes) = raw_send_oneshot(
        &ephemeral_sp,
        Request::get("/metrics")
            .header(AUTHORIZATION, format!("Bearer {METRICS_TOKEN}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(met_status, StatusCode::OK);
    assert!(!met_headers.contains_key(STORE_MODE_HEADER));
    let scrape = String::from_utf8(met_bytes).unwrap();
    assert!(scrape.contains(r#"member="alice""#), "{scrape}");
    assert!(
        scrape.contains(r#"garmr_store_mode{mode="ephemeral"} 1"#),
        "{scrape}"
    );
    let alice_hex = hash_key(ALICE_KEY)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    for secret in [
        ADMIN_TOKEN,
        METRICS_TOKEN,
        REAL_ANTHROPIC_KEY,
        ALICE_KEY,
        alice_hex.as_str(),
    ] {
        assert!(
            !scrape.contains(secret),
            "secret leaked into /metrics exposition"
        );
    }
}

#[test]
fn config_refuses_non_ascii_or_multiline_admin_and_metrics_tokens() {
    // Arrange
    let non_ascii = "é".repeat(20); // 40 UTF-8 bytes, non-ASCII (unsendable in HeaderValue::to_str)
    let multiline = "adm-line1-0123456789\nadm-line2-0123456789";

    // Act
    let non_ascii_result = Config::parse("[database]\n[admin]\n", |name| match name {
        DATABASE_URL_ENV => Some("postgres://localhost/garmr".to_string()),
        "GARMR_ADMIN_TOKEN" => Some(non_ascii.clone()),
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        _ => None,
    });
    let multiline_result = Config::parse("[database]\n[metrics]\n", |name| match name {
        DATABASE_URL_ENV => Some("postgres://localhost/garmr".to_string()),
        "GARMR_METRICS_TOKEN" => Some(multiline.to_string()),
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        _ => None,
    });

    // Assert
    assert!(
        non_ascii_result.is_err(),
        "non-ASCII GARMR_ADMIN_TOKEN locks out /admin/v1 at runtime and should fail Config::parse"
    );
    assert!(
        multiline_result.is_err(),
        "multiline GARMR_METRICS_TOKEN locks out /metrics at runtime and should fail Config::parse"
    );
}

#[sqlx::test]
async fn admin_declared_content_length_over_64_kib_is_refused_from_headers(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let server = LiveServer::start(app).await;
    let raw = format!(
        "POST /admin/v1/orgs HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Authorization: Bearer {ADMIN_TOKEN}\r\nContent-Type: application/json\r\n\
         Content-Length: 65537\r\n\r\n"
    );

    // Act
    let reply = server
        .raw_send_until_head(raw.as_bytes(), Duration::from_secs(2))
        .await;
    server.shutdown().await;

    // Assert
    assert!(
        reply.starts_with(b"HTTP/1.1 413 "),
        "declared Content-Length > 64 KiB should return 413 from headers: {:?}",
        String::from_utf8_lossy(&reply)
    );
}
