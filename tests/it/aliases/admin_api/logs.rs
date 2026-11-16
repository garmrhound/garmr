//! Each authenticated call to an old path logs one notice that names no
//! request value; nothing else logs one.

use serde_json::json;
use sqlx::PgPool;

use super::{V1, notices_for, watch_warnings};
use crate::aliases::fixtures::{TOKEN, admin, call, request, send, tenant};

#[sqlx::test]
async fn each_authenticated_call_to_an_old_path_logs_one_notice_naming_no_request_value(
    pool: PgPool,
) {
    // Arrange: values that must never reach the log.
    const SLUG: &str = "zed-secret-slug";
    const NAME: &str = "Zed Secret Name";
    const EMAIL: &str = "zed@secret.example";
    watch_warnings();
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let org = format!("{V1}/orgs/{}", tenant.org);
    let member = json!({"slug": SLUG, "display_name": NAME, "email": EMAIL});

    // Act: calls by the new names, one refused at the login, then three to
    // old paths.
    let new_names = [
        call(&app, "GET", &format!("{org}/members"), None).await,
        call(
            &app,
            "POST",
            &format!("{org}/members"),
            Some(json!({"slug": "ok", "display_name": "Ok"})),
        )
        .await,
        call(
            &app,
            "PATCH",
            &format!("{V1}/members/ok"),
            Some(json!({"display_name": "Ok 2"})),
        )
        .await,
        send(
            &app,
            request("GET", &format!("{org}/developers"), None, None),
        )
        .await,
    ];
    let old_names = [
        call(&app, "GET", &format!("{org}/developers?limit=1"), None).await,
        call(&app, "POST", &format!("{org}/developers"), Some(member)).await,
        call(
            &app,
            "PATCH",
            &format!("{V1}/developers/{SLUG}"),
            Some(json!({"display_name": "Zed Renamed"})),
        )
        .await,
    ];

    // Assert: no notice for the new names or the refused call.
    for reply in &new_names {
        assert_eq!(notices_for(reply), Vec::<serde_json::Value>::new());
    }
    // One for each old call, naming the path and its replacement, tied to
    // the response by the request ID.
    let expected = [
        (
            "/admin/v1/orgs/{id}/developers",
            "/admin/v1/orgs/{id}/members",
        ),
        (
            "/admin/v1/orgs/{id}/developers",
            "/admin/v1/orgs/{id}/members",
        ),
        ("/admin/v1/developers/{id}", "/admin/v1/members/{id}"),
    ];
    for (reply, (old, new)) in old_names.iter().zip(expected) {
        let notices = notices_for(reply);
        assert_eq!(notices.len(), 1, "{old}: {notices:?}");
        let entry = &notices[0];
        let fields = &entry["fields"];
        assert_eq!(entry["level"], "WARN");
        assert_eq!(
            fields["message"],
            "deprecated admin API name; read until Garmr 1.0"
        );
        assert_eq!(fields["deprecated"], old);
        assert_eq!(fields["replacement"], new);
        // Nothing the request carried.
        let line = entry.to_string();
        for value in [
            SLUG,
            NAME,
            EMAIL,
            tenant.org.as_str(),
            TOKEN,
            "acme",
            "alice",
        ] {
            assert!(!line.contains(value), "{value} in {line}");
        }
    }
}

#[sqlx::test]
async fn calls_to_the_new_paths_and_unauthenticated_calls_log_no_notice(pool: PgPool) {
    // Arrange
    watch_warnings();
    let app = admin(&pool);
    tenant(&app).await;
    let wrong = format!("Bearer {TOKEN}x");

    // Act
    let mut replies = vec![
        call(&app, "GET", &format!("{V1}/orgs/acme/members"), None).await,
        call(
            &app,
            "PATCH",
            &format!("{V1}/members/alice"),
            Some(json!({"display_name": "A"})),
        )
        .await,
        call(
            &app,
            "PATCH",
            &format!("{V1}/members/nobody"),
            Some(json!({"display_name": "A"})),
        )
        .await,
    ];
    for (method, path) in [
        ("GET", "/orgs/acme/developers"),
        ("POST", "/orgs/acme/developers"),
        ("PATCH", "/developers/alice"),
    ] {
        let path = format!("{V1}{path}");
        replies.push(send(&app, request(method, &path, None, None)).await);
        replies.push(send(&app, request(method, &path, Some(&wrong), None)).await);
    }
    // A control: an authenticated call to an old path is noticed, so the
    // silence above is not a log that isn't being kept.
    let control = call(&app, "GET", &format!("{V1}/orgs/acme/developers"), None).await;

    // Assert
    for reply in &replies {
        assert_eq!(notices_for(reply), Vec::<serde_json::Value>::new());
    }
    assert_eq!(notices_for(&control).len(), 1);
}
