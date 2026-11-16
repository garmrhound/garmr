//! The old paths answer as the new ones do, with the deprecation headers.

use axum::{Router, http::StatusCode};
use garmr::single_port::mount;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    DEPRECATED_SINCE, V1, assert_deprecated, assert_not_deprecated, assert_same_answer,
    notices_for, successor, watch_warnings,
};
use crate::aliases::fixtures::{Reply, TOKEN, admin, call, request, send, tenant};

/// A reply's body without what differs between two members.
fn without_identity(reply: &Reply) -> Value {
    let mut body = reply.body.clone();
    for field in ["id", "slug", "display_name", "email", "created_at"] {
        body[field] = Value::Null;
    }
    body
}

#[sqlx::test]
async fn the_old_paths_answer_as_the_new_ones_do(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let org = format!("{V1}/orgs/acme");

    // Act + Assert: lists, whole and paged.
    for query in ["", "?limit=1", "?limit=500"] {
        let new = call(&app, "GET", &format!("{org}/members{query}"), None).await;
        let old = call(&app, "GET", &format!("{org}/developers{query}"), None).await;
        assert_same_answer(&old, &new, query);
        assert_eq!(old.status, StatusCode::OK);
    }

    // Creating: the same status and shape.
    let member =
        |slug: &str| json!({"slug": slug, "display_name": "Bob", "email": "bob@example.com"});
    let new = call(&app, "POST", &format!("{org}/members"), Some(member("bob"))).await;
    let old = call(
        &app,
        "POST",
        &format!("{org}/developers"),
        Some(member("carol")),
    )
    .await;
    assert_eq!(new.status, StatusCode::CREATED, "{new:?}");
    assert_eq!(old.status, StatusCode::CREATED, "{old:?}");
    assert_eq!(without_identity(&old), without_identity(&new));
    assert_eq!(new.body["slug"], "bob");
    assert_eq!(old.body["slug"], "carol");

    // Changing: the same status and body, by slug and by id.
    for name in ["alice".to_owned(), old.id()] {
        let change = json!({"display_name": "Same name"});
        let new = call(
            &app,
            "PATCH",
            &format!("{V1}/members/{name}"),
            Some(change.clone()),
        )
        .await;
        let old = call(
            &app,
            "PATCH",
            &format!("{V1}/developers/{name}"),
            Some(change),
        )
        .await;
        assert_same_answer(&old, &new, &name);
        assert_eq!(old.status, StatusCode::OK, "{old:?}");
    }
}

/// What a request is aimed at: an org's members, or one member.
enum Target {
    OrgMembers(&'static str),
    Member(String),
}

impl Target {
    /// Its path under `route`, `members` or `developers`.
    fn path(&self, route: &str) -> String {
        match self {
            Self::OrgMembers(org) => format!("{V1}/orgs/{org}/{route}"),
            Self::Member(name) => format!("{V1}/{route}/{name}"),
        }
    }
}

#[sqlx::test]
async fn the_old_paths_fail_as_the_new_ones_do(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let rename = Some(json!({"display_name": "N"}));
    let cases = [
        ("GET", Target::OrgMembers("globex"), None),
        (
            "POST",
            Target::OrgMembers("acme"),
            Some(json!({"slug": "alice", "display_name": "Again"})),
        ),
        (
            "POST",
            Target::OrgMembers("acme"),
            Some(json!({"display_name": "No slug"})),
        ),
        (
            "POST",
            Target::OrgMembers("acme"),
            Some(json!({"slug": "dave", "sneaky": 1, "display_name": "D"})),
        ),
        ("PATCH", Target::Member("nobody".into()), rename.clone()),
        ("PATCH", Target::Member(Uuid::new_v4().to_string()), rename),
        ("PATCH", Target::Member("alice".into()), Some(json!({}))),
    ];

    for (method, target, body) in cases {
        // Act: the same request on each route.
        let new = call(&app, method, &target.path("members"), body.clone()).await;
        let old = call(&app, method, &target.path("developers"), body).await;

        // Assert
        assert_same_answer(&old, &new, &target.path("members"));
        assert!(old.status.is_client_error(), "{method}: {old:?}");
    }
}

#[sqlx::test]
async fn an_old_path_says_it_is_deprecated_and_where_the_new_one_is(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let member = call(&app, "GET", &format!("{V1}/orgs/acme/members"), None)
        .await
        .body["data"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let missing = Uuid::new_v4();

    // Act + Assert: lists, by slug and by id, a query left out of the link.
    for org in ["acme", tenant.org.as_str()] {
        for query in ["", "?limit=1"] {
            let reply = call(
                &app,
                "GET",
                &format!("{V1}/orgs/{org}/developers{query}"),
                None,
            )
            .await;
            assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
            assert_deprecated(&reply, &format!("{V1}/orgs/{org}/members"), org);
        }
    }
    // Creating and changing.
    let created = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/developers"),
        Some(json!({"slug": "bob", "display_name": "Bob"})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert_deprecated(&created, &format!("{V1}/orgs/acme/members"), "create");
    for name in ["alice", member.as_str()] {
        let changed = call(
            &app,
            "PATCH",
            &format!("{V1}/developers/{name}"),
            Some(json!({"display_name": "Changed"})),
        )
        .await;
        assert_eq!(changed.status, StatusCode::OK, "{changed:?}");
        assert_deprecated(&changed, &format!("{V1}/members/{name}"), name);
    }
    // Errors from the handler carry them too: a 404, a 400, a 409.
    let not_found = call(
        &app,
        "PATCH",
        &format!("{V1}/developers/{missing}"),
        Some(json!({"display_name": "N"})),
    )
    .await;
    assert_eq!(not_found.status, StatusCode::NOT_FOUND);
    assert_deprecated(&not_found, &format!("{V1}/members/{missing}"), "404");
    let invalid = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/developers"),
        Some(json!({})),
    )
    .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert_deprecated(&invalid, &format!("{V1}/orgs/acme/members"), "400");
    let taken = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/developers"),
        Some(json!({"slug": "bob", "display_name": "Bob again"})),
    )
    .await;
    assert_eq!(taken.status, StatusCode::CONFLICT);
    assert_deprecated(&taken, &format!("{V1}/orgs/acme/members"), "409");
}

#[sqlx::test]
async fn the_link_is_the_exact_successor_or_left_out_never_a_broken_one(pool: PgPool) {
    // Arrange: names the client controls, as the HTTP stack passes them on.
    let app = admin(&pool);
    tenant(&app).await;
    // (the name as sent, whether it is made of RFC 3986 path characters)
    let names = [
        ("alice", true),
        // Percent-encoded: a CR LF, a slash and UTF-8 stay one encoded name.
        ("a%0d%0ab", true),
        ("a%2Fb", true),
        ("%C3%A9", true),
        // Bytes a URI path may not hold, which the stack lets through: UTF-8
        // sent as it is, and a few ASCII ones.
        ("é", false),
        ("🙂", false),
        ("a\"b", false),
        ("a\\b", false),
        ("a|b", false),
        ("a[b]", false),
        ("a^b", false),
        ("a{b}", false),
        ("a%zzb", false),
        ("a%2", false),
    ];
    let change = json!({"display_name": "N"});

    for (name, valid) in names {
        // Act: the same request on the old route and on the new one.
        let old = call(
            &app,
            "PATCH",
            &format!("{V1}/developers/{name}"),
            Some(change.clone()),
        )
        .await;
        let new = call(
            &app,
            "PATCH",
            &format!("{V1}/members/{name}"),
            Some(change.clone()),
        )
        .await;

        // Assert: the status and body are the handler's, the notice is
        // there, and the link is exact or absent.
        assert_same_answer(&old, &new, name);
        assert_eq!(old.headers["deprecation"], DEPRECATED_SINCE, "{name}");
        if valid {
            assert_eq!(
                old.headers["link"],
                successor(&format!("{V1}/members/{name}")).as_str(),
                "{name}"
            );
        } else {
            assert!(old.headers.get("link").is_none(), "{name}: {old:?}");
        }
        assert_not_deprecated(&new, name);
    }
}

#[sqlx::test]
async fn the_new_paths_and_every_other_route_carry_no_deprecation_headers(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let org = format!("{V1}/orgs/acme");
    let new_member = json!({"slug": "bob", "display_name": "Bob"});

    // Act + Assert
    let replies = [
        call(&app, "GET", &format!("{org}/members"), None).await,
        call(&app, "POST", &format!("{org}/members"), Some(new_member)).await,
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
        call(&app, "POST", &format!("{org}/members"), Some(json!({}))).await,
        call(&app, "GET", &format!("{V1}/orgs"), None).await,
        call(&app, "GET", &format!("{org}/teams"), None).await,
        call(&app, "GET", &format!("{V1}/audit"), None).await,
    ];
    for reply in &replies {
        assert_not_deprecated(reply, "a canonical route");
    }
    assert_eq!(replies[0].status, StatusCode::OK);
    assert_eq!(replies[3].status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_call_without_a_valid_token_gets_a_plain_401_with_no_deprecation_headers(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let calls = [
        ("GET", format!("{V1}/orgs/acme/developers")),
        ("POST", format!("{V1}/orgs/acme/developers")),
        ("PATCH", format!("{V1}/developers/alice")),
    ];
    let wrong = format!("Bearer {TOKEN}x");

    for (method, path) in calls {
        for authorization in [None, Some(wrong.as_str())] {
            // Act
            let reply = send(&app, request(method, &path, authorization, None)).await;

            // Assert
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
            assert_eq!(reply.headers["www-authenticate"], "Bearer");
            assert_not_deprecated(&reply, &path);
        }
    }
}

#[sqlx::test]
async fn the_old_paths_are_deprecated_in_single_port_mode_too(pool: PgPool) {
    // Arrange: the admin API mounted on the gateway's listener.
    watch_warnings();
    let app = mount(Router::new(), Some(admin(&pool)), None);
    tenant_through(&app).await;

    // Act
    let replies = [
        call(
            &app,
            "GET",
            &format!("{V1}/orgs/acme/developers?limit=1"),
            None,
        )
        .await,
        call(
            &app,
            "PATCH",
            &format!("{V1}/developers/alice"),
            Some(json!({"display_name": "A"})),
        )
        .await,
        call(&app, "GET", &format!("{V1}/orgs/acme/members"), None).await,
    ];

    // Assert: the headers and the link as on the admin listener; one notice
    // for each old path, none for the new one.
    assert_deprecated(&replies[0], &format!("{V1}/orgs/acme/members"), "list");
    assert_deprecated(&replies[1], &format!("{V1}/members/alice"), "patch");
    assert_not_deprecated(&replies[2], "new path");
    assert_eq!(notices_for(&replies[0]).len(), 1);
    assert_eq!(notices_for(&replies[1]).len(), 1);
    assert_eq!(notices_for(&replies[2]).len(), 0);
}

/// An org `acme` with a member `alice`, through the mounted app.
async fn tenant_through(app: &Router) {
    let org = call(
        app,
        "POST",
        &format!("{V1}/orgs"),
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await;
    assert_eq!(org.status, StatusCode::CREATED, "{org:?}");
    let member = call(
        app,
        "POST",
        &format!("{V1}/orgs/acme/members"),
        Some(json!({"slug": "alice", "display_name": "Alice"})),
    )
    .await;
    assert_eq!(member.status, StatusCode::CREATED, "{member:?}");
}
