//! Responses use the new names, whichever path or body asked, and the audit
//! log shows rows written under the old ones in the new ones.

use std::{collections::BTreeSet, time::Duration};

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::V1;
use crate::aliases::{
    fixtures::{Reply, admin, admin_with_refresher, call, call_as, tenant, within},
    old_name_in,
};

#[sqlx::test]
async fn a_missing_member_is_not_found_as_a_member(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;
    let missing = Uuid::new_v4();

    for route in ["members", "developers"] {
        for name in ["nobody".to_owned(), missing.to_string()] {
            // Act
            let reply = call(
                &app,
                "PATCH",
                &format!("{V1}/{route}/{name}"),
                Some(json!({"display_name": "N"})),
            )
            .await;

            // Assert
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{route} {name}");
            assert_eq!(reply.kind(), "not_found");
            assert_eq!(reply.message(), "member not found", "{route} {name}");
        }
    }
}

#[sqlx::test]
async fn a_shared_or_archived_member_is_refused_as_a_member(pool: PgPool) {
    // Arrange: `alice` in two orgs, and an archived member.
    let app = admin(&pool);
    let first = tenant(&app).await;
    let globex = call(
        &app,
        "POST",
        &format!("{V1}/orgs"),
        Some(json!({"slug": "globex", "name": "G"})),
    )
    .await;
    call(
        &app,
        "POST",
        &format!("{V1}/orgs/{}/members", globex.id()),
        Some(json!({"slug": "alice", "display_name": "Alice too"})),
    )
    .await;
    let bob = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/members"),
        Some(json!({"slug": "bob", "display_name": "Bob"})),
    )
    .await;
    call(
        &app,
        "PATCH",
        &format!("{V1}/members/bob"),
        Some(json!({"archived": true})),
    )
    .await;

    // Act
    let ambiguous = call(
        &app,
        "PATCH",
        &format!("{V1}/members/alice"),
        Some(json!({"display_name": "A"})),
    )
    .await;
    let inactive = call(
        &app,
        "POST",
        &format!("{V1}/teams/{}/memberships", first.team),
        Some(json!({"member_id": bob.id()})),
    )
    .await;

    // Assert
    assert_eq!(ambiguous.status, StatusCode::CONFLICT, "{ambiguous:?}");
    assert_eq!(ambiguous.kind(), "ambiguous");
    assert_eq!(
        ambiguous.message(),
        "more than one member has this name; use its id"
    );
    assert_eq!(inactive.status, StatusCode::CONFLICT, "{inactive:?}");
    assert_eq!(inactive.kind(), "inactive");
    assert_eq!(inactive.message(), "member is archived, removed or revoked");
}

/// A stored audit row, as an older Garmr wrote it.
async fn insert_audit(
    pool: &PgPool,
    action: &str,
    kind: &str,
    before: Option<Value>,
    after: Option<Value>,
) {
    sqlx::query(
        "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, before, after, request_id)
         VALUES ('seed', $1, $2, $3, $4::jsonb, $5::jsonb, 'req_legacy')",
    )
    .bind(action)
    .bind(kind)
    .bind(Uuid::new_v4())
    .bind(before.map(|value| value.to_string()))
    .bind(after.map(|value| value.to_string()))
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test]
async fn the_audit_log_shows_rows_written_under_the_old_names_in_the_new_ones(pool: PgPool) {
    // Arrange: rows as stored before the rename, plus the stored words of
    // a slug that merely looks like one.
    let member = Uuid::new_v4().to_string();
    insert_audit(
        &pool,
        "developer.create",
        "developer",
        None,
        Some(json!({"slug": "developer", "developer_id": member,
                    "on_unknown_model": "charge_reservation"})),
    )
    .await;
    insert_audit(
        &pool,
        "membership.add",
        "membership",
        None,
        Some(json!({"developer_id": member, "team_id": Uuid::new_v4()})),
    )
    .await;
    insert_audit(
        &pool,
        "policy.set",
        "policy",
        Some(json!({"on_unknown_model": "block"})),
        Some(json!({"on_unknown_model": "charge_reservation"})),
    )
    .await;
    insert_audit(
        &pool,
        "budget.create",
        "budget",
        None,
        Some(json!({"scope": "team_default_developer"})),
    )
    .await;
    insert_audit(
        &pool,
        "budget.disable",
        "budget",
        None,
        Some(json!({"scope": "developer"})),
    )
    .await;

    // Act
    let reply = call(&admin(&pool), "GET", &format!("{V1}/audit"), None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let rows = reply.body["data"].as_array().unwrap();
    let shown = |row: usize| {
        (
            rows[row]["action"].as_str().unwrap(),
            rows[row]["entity_kind"].as_str().unwrap(),
        )
    };
    assert_eq!(shown(0), ("member.create", "member"));
    assert_eq!(
        rows[0]["after"],
        json!({"slug": "developer", "member_id": member, "on_unpriced_model": "hold_estimate"}),
        "a slug that is an old name stays; the keys and values are renamed"
    );
    assert_eq!(shown(1), ("membership.add", "membership"));
    assert_eq!(rows[1]["after"]["member_id"], member.as_str());
    assert_eq!(rows[2]["before"], json!({"on_unpriced_model": "block"}));
    assert_eq!(
        rows[2]["after"],
        json!({"on_unpriced_model": "hold_estimate"})
    );
    assert_eq!(rows[3]["after"], json!({"scope": "team_default_member"}));
    assert_eq!(rows[4]["after"], json!({"scope": "member"}));
    // Stored as written.
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT action, entity_kind FROM admin_audit ORDER BY id LIMIT 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        [("developer.create".to_owned(), "developer".to_owned())]
    );
}

#[sqlx::test]
async fn an_audit_entry_names_who_made_the_change_as_changed_by(pool: PgPool) {
    // Arrange: a row the seed wrote, a change made with the admin token and
    // one made with an admin key.
    let app = admin(&pool);
    insert_audit(&pool, "org.create", "org", None, None).await;
    let issued = call(
        &app,
        "POST",
        &format!("{V1}/admin-keys"),
        Some(json!({"name": "ci"})),
    )
    .await;
    let secret = issued.body["secret"].as_str().unwrap().to_owned();
    let org = json!({"slug": "acme", "name": "Acme"});
    call(&app, "POST", &format!("{V1}/orgs"), Some(org)).await;
    let team = json!({"slug": "payments", "name": "Payments"});
    call_as(
        &app,
        &secret,
        "POST",
        &format!("{V1}/orgs/acme/teams"),
        Some(team),
    )
    .await;

    // Act
    let reply = call(&app, "GET", &format!("{V1}/audit"), None).await;

    // Assert: the same values as stored, under the new key, and no `actor`.
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let rows = reply.body["data"].as_array().unwrap();
    let changed_by: Vec<&str> = rows
        .iter()
        .map(|row| row["changed_by"].as_str().unwrap())
        .collect();
    assert_eq!(
        changed_by,
        ["seed", "bootstrap-admin", "bootstrap-admin", "admin-key:ci"]
    );
    let keys =
        |row: &Value| -> BTreeSet<String> { row.as_object().unwrap().keys().cloned().collect() };
    let expected: BTreeSet<String> = [
        "id",
        "at",
        "changed_by",
        "action",
        "entity_kind",
        "entity_id",
        "before",
        "after",
        "request_id",
    ]
    .map(str::to_owned)
    .into();
    for row in rows {
        assert_eq!(keys(row), expected, "{row}");
    }
}

/// Keeps `reply`'s body for the scan, and returns it.
fn keep(bodies: &mut Vec<(String, Value)>, label: &str, reply: Reply) -> Reply {
    assert!(reply.status.is_success(), "{label}: {reply:?}");
    bodies.push((label.to_owned(), reply.body.clone()));
    reply
}

/// How a flow spells the names renamed in the vocabulary freeze.
struct Spelled {
    /// The route segment for members: `/orgs/{id}/<it>`, `/<it>/{id}`.
    members: &'static str,
    member_id: &'static str,
    member_scope: &'static str,
    default_scope: &'static str,
    unpriced_key: &'static str,
    hold_value: &'static str,
}

const NEW_SPELLING: Spelled = Spelled {
    members: "members",
    member_id: "member_id",
    member_scope: "member",
    default_scope: "team_default_member",
    unpriced_key: "on_unpriced_model",
    hold_value: "hold_estimate",
};

const OLD_SPELLING: Spelled = Spelled {
    members: "developers",
    member_id: "developer_id",
    member_scope: "developer",
    default_scope: "team_default_developer",
    unpriced_key: "on_unknown_model",
    hold_value: "charge_reservation",
};

/// Schema constraint names, which 409 and 422 messages quote as the schema
/// spells them: the one place a response may use an old word
/// (`docs/deprecations.md`).
const CONSTRAINT_NAMES: [&str; 4] = [
    "developers_slug_unique",
    "developers_email_format",
    "developers_org_fk",
    "memberships_developer_fk",
];

/// `text` without the schema's constraint names.
fn without_constraint_names(text: &str) -> String {
    CONSTRAINT_NAMES
        .iter()
        .fold(text.to_owned(), |text, name| text.replace(name, ""))
}

/// One flow through the API, every read after it, and the errors it can
/// make, with `spelled` names in the requests: no response body uses an old
/// name, whichever the request used.
async fn no_response_uses_an_old_name_after(pool: PgPool, spelled: &Spelled) {
    // Arrange: slugs that don't contain an old name by accident.
    let (app, cache, _refresher) = admin_with_refresher(&pool).await;
    let mut bodies = Vec::new();
    let org = keep(
        &mut bodies,
        "org",
        call(
            &app,
            "POST",
            &format!("{V1}/orgs"),
            Some(json!({"slug": "acme", "name": "Acme"})),
        )
        .await,
    )
    .id();
    let orgs = format!("{V1}/orgs/{org}");
    let team = keep(
        &mut bodies,
        "team",
        call(
            &app,
            "POST",
            &format!("{orgs}/teams"),
            Some(json!({"slug": "payments", "name": "Payments"})),
        )
        .await,
    )
    .id();

    // Act: members, memberships, budgets and policies, then every read.
    let members = spelled.members;
    let alice = keep(
        &mut bodies,
        "create",
        call(
            &app,
            "POST",
            &format!("{orgs}/{members}"),
            Some(json!({"slug": "alice", "display_name": "Alice"})),
        )
        .await,
    )
    .id();
    keep(
        &mut bodies,
        "update",
        call(
            &app,
            "PATCH",
            &format!("{V1}/{members}/alice"),
            Some(json!({"display_name": "Alice A"})),
        )
        .await,
    );
    let membership = keep(
        &mut bodies,
        "add membership",
        call(
            &app,
            "POST",
            &format!("{V1}/teams/{team}/memberships"),
            Some(json!({ spelled.member_id: alice })),
        )
        .await,
    )
    .id();
    for (label, body) in [
        (
            "member budget",
            json!({"scope": spelled.member_scope, "membership_id": membership, "period": "daily", "limit_usd": "1"}),
        ),
        (
            "default budget",
            json!({"scope": spelled.default_scope, "team_id": team, "period": "weekly", "limit_tokens": 100}),
        ),
    ] {
        keep(
            &mut bodies,
            label,
            call(&app, "POST", &format!("{orgs}/budgets"), Some(body)).await,
        );
    }
    keep(
        &mut bodies,
        "disable",
        call(
            &app,
            "POST",
            &format!("{orgs}/budgets/disable"),
            Some(json!({"scope": spelled.member_scope, "membership_id": membership, "period": "daily"})),
        )
        .await,
    );
    for (label, setting) in [("hold", spelled.hold_value), ("block", "block")] {
        keep(
            &mut bodies,
            label,
            call(
                &app,
                "POST",
                &format!("{orgs}/policies"),
                Some(json!({ spelled.unpriced_key: setting })),
            )
            .await,
        );
    }
    let org_id: Uuid = org.parse().unwrap();
    within(Duration::from_secs(2), || async {
        cache
            .snapshot()
            .rules(org_id)
            .is_some_and(|rules| rules.policies.len() == 2)
    })
    .await
    .expect("the gateway reloads within 2 s");
    for (label, path) in [
        ("members", format!("{orgs}/members")),
        ("members (old path)", format!("{orgs}/developers")),
        ("memberships", format!("{V1}/teams/{team}/memberships")),
        ("budgets", format!("{orgs}/budgets")),
        ("policies", format!("{orgs}/policies")),
        ("org policy", format!("{orgs}/policy")),
        ("team policy", format!("{V1}/teams/{team}/policy")),
        ("spend", format!("{orgs}/spend")),
    ] {
        keep(&mut bodies, label, call(&app, "GET", &path, None).await);
    }
    keep(
        &mut bodies,
        "remove membership",
        call(
            &app,
            "DELETE",
            &format!("{V1}/memberships/{membership}"),
            None,
        )
        .await,
    );
    keep(
        &mut bodies,
        "audit",
        call(&app, "GET", &format!("{V1}/audit"), None).await,
    );
    let duplicate = json!({"slug": "alice", "display_name": "Again"});
    for (label, path, method, body, status) in [
        (
            "missing member",
            format!("{V1}/{members}/nobody"),
            "PATCH",
            json!({"display_name": "N"}),
            StatusCode::NOT_FOUND,
        ),
        (
            "bad scope target",
            format!("{orgs}/budgets"),
            "POST",
            json!({"scope": spelled.member_scope, "period": "daily", "limit_usd": "1"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "no member for a membership",
            format!("{V1}/teams/{team}/memberships"),
            "POST",
            json!({}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "a member slug taken",
            format!("{orgs}/{members}"),
            "POST",
            duplicate,
            StatusCode::CONFLICT,
        ),
    ] {
        let reply = call(&app, method, &path, Some(body)).await;
        assert_eq!(reply.status, status, "{label}: {reply:?}");
        bodies.push((label.to_owned(), reply.body));
    }

    // Assert: no old name in any body, the schema's constraint names
    // excepted (Decision 3). (The refusal of a body that spells one name both
    // ways names the old one on purpose; `bodies` tests it.)
    assert!(bodies.len() >= 24, "{}", bodies.len());
    for (label, body) in bodies {
        let text = without_constraint_names(&body.to_string());
        assert_eq!(old_name_in(&text), None, "{label}: {body}");
    }
}

#[sqlx::test]
async fn no_response_uses_an_old_name(pool: PgPool) {
    no_response_uses_an_old_name_after(pool, &NEW_SPELLING).await;
}

#[sqlx::test]
async fn no_response_uses_an_old_name_when_the_request_did(pool: PgPool) {
    no_response_uses_an_old_name_after(pool, &OLD_SPELLING).await;
}

#[sqlx::test]
async fn a_constraint_name_in_an_error_keeps_the_schema_s_words(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    tenant(&app).await;

    // Act: a member slug taken.
    let reply = call(
        &app,
        "POST",
        &format!("{V1}/orgs/acme/members"),
        Some(json!({"slug": "alice", "display_name": "Again"})),
    )
    .await;

    // Assert: the one known exception to "responses use the new names".
    assert_eq!(reply.status, StatusCode::CONFLICT, "{reply:?}");
    assert_eq!(reply.message(), "already exists (developers_slug_unique)");
    assert_eq!(
        old_name_in(&without_constraint_names(reply.message())),
        None
    );
}
