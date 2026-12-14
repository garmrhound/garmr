//! The seed file: applied once, through the admin service, as caller `seed`.

use garmr::admin::seed::{Seed, SeedError, SeedOutcome};
use sqlx::PgPool;

use crate::admin::fixtures::*;

const EXAMPLE: &str = include_str!("../../../config/seed.example.toml");

const MINIMAL: &str = r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "aa00000000000000000000000000000000000000000000000000000000000000"

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "daily"
limit_usd = "12.50"
effective_from = 2026-11-01T00:00:00Z
"#;

#[sqlx::test]
async fn the_example_seed_applies(pool: PgPool) {
    // Arrange
    let seed = Seed::parse(EXAMPLE).expect("parse");

    // Act
    let outcome = seed.apply(&pool).await.expect("apply");

    // Assert
    let SeedOutcome::Applied(summary) = outcome else {
        panic!("expected the seed to apply, got {outcome:?}");
    };
    assert!(
        summary.orgs >= 1 && summary.memberships >= 1 && summary.budgets >= 1,
        "{summary:?}"
    );
}

#[sqlx::test]
async fn a_seed_writes_through_the_audited_service_as_seed(pool: PgPool) {
    // Arrange
    let seed = Seed::parse(MINIMAL).expect("parse");

    // Act
    seed.apply(&pool).await.expect("apply");

    // Assert
    let mut conn = conn(&pool).await;
    let rows = audit_rows(&mut conn).await;
    assert_eq!(
        rows.iter()
            .map(|row| row.action.as_str())
            .collect::<Vec<_>>(),
        [
            "org.create",
            "team.create",
            "developer.create",
            "membership.add",
            "key.import",
            "budget.create"
        ]
    );
    assert!(rows.iter().all(|row| row.actor == "seed"));
    let budget: (i64, String, String) =
        sqlx::query_as("SELECT limit_micros, scope, effective_from::text FROM budgets")
            .fetch_one(&mut *conn)
            .await
            .expect("budget");
    assert_eq!(
        budget,
        (
            12_500_000,
            "developer".into(),
            "2026-11-01 00:00:00+00".into()
        )
    );
}

#[sqlx::test]
async fn a_seed_applies_only_to_an_empty_control_plane(pool: PgPool) {
    // Arrange
    let seed = Seed::parse(MINIMAL).expect("parse");
    seed.apply(&pool).await.expect("first");

    // Act
    let second = seed.apply(&pool).await.expect("second");

    // Assert
    assert!(matches!(second, SeedOutcome::Skipped), "{second:?}");
    let mut conn = conn(&pool).await;
    assert_eq!(count(&mut conn, "orgs").await, 1);
}

#[sqlx::test]
async fn two_gateways_starting_together_seed_once(pool: PgPool) {
    // Arrange
    let seed = Seed::parse(MINIMAL).expect("parse");

    // Act
    let (first, second) = tokio::join!(seed.apply(&pool), seed.apply(&pool));

    // Assert
    let outcomes = [first.expect("first"), second.expect("second")];
    let applied = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, SeedOutcome::Applied(_)))
        .count();
    assert_eq!(applied, 1, "{outcomes:?}");
    let mut conn = conn(&pool).await;
    assert_eq!(count(&mut conn, "orgs").await, 1);
}

#[sqlx::test]
async fn a_seed_that_fails_part_way_writes_nothing(pool: PgPool) {
    // Arrange: the second team's slug is malformed, which only the database
    // checks.
    let source = format!(
        "{MINIMAL}
[[teams]]
org = \"acme\"
slug = \"Search Team\"
name = \"Search\"
"
    );
    let seed = Seed::parse(&source).expect("parse");

    // Act
    let error = seed.apply(&pool).await.expect_err("must fail");

    // Assert
    let message = format!("{:#}", anyhow::Error::from(error));
    assert!(message.contains("teams[1] (acme/Search Team)"), "{message}");
    assert!(message.contains("garmr_slug_format"), "{message}");
    let mut conn = conn(&pool).await;
    assert_eq!(count(&mut conn, "orgs").await, 0);
    assert_eq!(audit_count(&mut conn).await, 0);
}

#[test]
fn a_seed_with_a_broken_reference_names_the_entry() {
    // Arrange
    let cases = [
        (
            "[[teams]]\norg = \"nope\"\nslug = \"payments\"\nname = \"Payments\"\n",
            "teams[0] (nope/payments): org \"nope\" is not in the seed",
        ),
        (
            "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
             [[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"alice\"\n",
            "memberships[0] (acme/payments/alice): team \"payments\" is not in org \"acme\"",
        ),
        (
            &format!(
                "{}\n[[keys]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"bob\"\nlabel = \"x\"\nkey_sha256 = \"{}\"\n",
                MINIMAL,
                "bb".repeat(32)
            ),
            "keys[1] (acme/payments/bob x): member \"bob\" has no membership in team \"payments\"",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let error = Seed::parse(source).expect_err("must fail");

        // Assert
        assert_eq!(error.to_string(), format!("invalid seed file: {expected}"));
    }
}

#[test]
fn a_seed_with_a_malformed_value_names_the_entry_and_never_echoes_a_hash() {
    // Arrange
    let budget = |extra: &str| {
        format!(
            "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
             [[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"monthly\"\n{extra}"
        )
    };
    let bad_hash = "zz".repeat(32);
    let cases = [
        (
            budget("limit_usd = \"12.345678901\"\n"),
            "budgets[0] (acme org monthly): limit_usd",
        ),
        (
            budget(""),
            #[cfg(not(feature = "mcp"))]
            "budgets[0] (acme org monthly): a budget needs limit_usd or limit_tokens",
            #[cfg(feature = "mcp")]
            "budgets[0] (acme org monthly): a budget needs limit_usd, limit_tokens or limit_tool_calls",
        ),
        (
            budget("limit_usd = \"1\"\nteam = \"payments\"\n"),
            "budgets[0] (acme/payments org monthly): an org budget takes no team or member",
        ),
        (
            format!(
                "{MINIMAL}\n[[keys]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"alice\"\nlabel = \"ci\"\nkey_sha256 = \"{bad_hash}\"\n"
            ),
            "keys[1] (acme/payments/alice ci): key_sha256 must be 64 hex characters",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = Seed::parse(&source).expect_err("must fail").to_string();

        // Assert
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains(&bad_hash), "{message}");
    }
}

#[test]
fn a_seed_rejects_unknown_fields() {
    // Arrange
    let source = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\nowner = \"me\"\n";

    // Act
    let error = Seed::parse(source).expect_err("must fail");

    // Assert
    assert!(matches!(error, SeedError::Parse { .. }), "{error:?}");
}

#[cfg(not(feature = "mcp"))]
#[test]
fn a_seed_with_mcp_grants_is_refused_without_the_mcp_feature() {
    // Arrange
    let source = format!(
        "{MINIMAL}
[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"files\"
kind = \"all\"
name = \"*\"
"
    );

    // Act
    let error = Seed::parse(&source).expect_err("must fail without mcp feature");

    // Assert
    assert!(error.to_string().contains("--features mcp"), "{error}");
}

#[cfg(not(feature = "mcp"))]
#[test]
fn a_seed_with_limit_tool_calls_is_refused_without_the_mcp_feature() {
    // Arrange
    let source = format!(
        "{MINIMAL}
[[budgets]]
org = \"acme\"
scope = \"org\"
period = \"daily\"
limit_tool_calls = 100
"
    );

    // Act
    let error = Seed::parse(&source).expect_err("must fail without mcp feature");

    // Assert
    assert!(error.to_string().contains("--features mcp"), "{error}");
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn a_seed_with_mcp_grants_applies_audits_and_loads_into_snapshot(pool: PgPool) {
    // Arrange
    let source = format!(
        "{MINIMAL}
[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"files\"
kind = \"all\"
name = \"*\"

[[mcp_grants]]
org = \"acme\"
scope = \"team\"
team = \"payments\"
server = \"files\"
kind = \"tool\"
name = \"read\"

[[mcp_grants]]
org = \"acme\"
scope = \"member\"
member = \"alice\"
server = \"files\"
kind = \"resource\"
name = \"x://Host/a%7Eb\"

[[mcp_grants]]
org = \"acme\"
scope = \"key\"
team = \"payments\"
member = \"alice\"
key = \"laptop\"
server = \"files\"
kind = \"prompt\"
name = \"summarise\"
"
    );
    let seed = Seed::parse(&source).expect("parse");

    // Act
    let outcome = seed.apply(&pool).await.expect("apply");

    // Assert
    let SeedOutcome::Applied(summary) = outcome else {
        panic!("expected seed to apply, got {outcome:?}");
    };
    assert_eq!(summary.mcp_grants, 4);

    let mut conn = conn(&pool).await;
    let rows = audit_rows(&mut conn).await;
    let grant_audits: Vec<_> = rows
        .iter()
        .filter(|row| row.action == "allowlist_grant.create")
        .collect();
    assert_eq!(grant_audits.len(), 4);
    assert!(grant_audits.iter().all(|row| row.actor == "seed"));
    assert!(grant_audits.iter().all(|row| {
        let after = row.after.as_ref().expect("audit after");
        after.get("created_at").is_some()
            && after.get("created_by").and_then(|v| v.as_str()) == Some("seed")
    }));

    let catalog = std::sync::Arc::new(garmr::pricing::Catalog::built_in().expect("catalog"));
    let snapshot = garmr::store::PgStore::from_pool(pool)
        .load_snapshot(&catalog)
        .await
        .expect("load snapshot");
    assert_eq!(snapshot.mcp_grants().len(), 4);
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn a_failing_mcp_grant_rolls_back_the_whole_seed_and_names_the_entry(pool: PgPool) {
    // Arrange: a database constraint rejects the second grant on `broken`,
    // proving that a failure inside `write_mcp_grants` reports the seed entry
    // through `SeedError::Apply` and rolls back every earlier write.
    sqlx::query(
        "ALTER TABLE allowlist_grants
         ADD CONSTRAINT test_reject_broken_server CHECK (server_slug::text <> 'broken')",
    )
    .execute(&pool)
    .await
    .expect("add check constraint");

    let source = format!(
        "{MINIMAL}
[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"files\"
kind = \"all\"
name = \"*\"

[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"broken\"
kind = \"all\"
name = \"*\"
"
    );
    let seed = Seed::parse(&source).expect("parse");

    // Act
    let error = seed.apply(&pool).await.expect_err("must fail");

    // Assert
    let message = format!("{:#}", anyhow::Error::from(error));
    assert!(message.contains("mcp_grants[1] (acme org)"), "{message}");
    assert!(message.contains("test_reject_broken_server"), "{message}");
    let mut conn = conn(&pool).await;
    assert_eq!(count(&mut conn, "orgs").await, 0);
    let grants_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM allowlist_grants")
        .fetch_one(&mut *conn)
        .await
        .expect("count allowlist_grants");
    assert_eq!(grants_count, 0);
    assert_eq!(audit_count(&mut conn).await, 0);
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn a_key_scoped_seed_grant_lands_on_the_right_key_when_a_membership_has_two_keys(
    pool: PgPool,
) {
    // Arrange: one membership with two keys (`laptop` and `ci`). Only `ci` gets
    // a key-scoped narrowing grant.
    let laptop_secret = "sk-garmr-alice-laptop";
    let ci_secret = "sk-garmr-alice-ci";
    let source = format!(
        r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{laptop}"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "ci"
key_sha256 = "{ci}"

[[mcp_grants]]
org = "acme"
scope = "org"
server = "files"
kind = "all"
name = "*"

[[mcp_grants]]
org = "acme"
scope = "key"
team = "payments"
member = "alice"
key = "ci"
server = "files"
kind = "tool"
name = "read"
"#,
        laptop = hex::encode(garmr::identity::hash_key(laptop_secret)),
        ci = hex::encode(garmr::identity::hash_key(ci_secret)),
    );
    let seed = Seed::parse(&source).expect("parse");

    // Act
    seed.apply(&pool).await.expect("apply");
    let catalog = std::sync::Arc::new(garmr::pricing::Catalog::built_in().expect("catalog"));
    let snapshot = garmr::store::PgStore::from_pool(pool)
        .load_snapshot(&catalog)
        .await
        .expect("load snapshot");
    let now = time::OffsetDateTime::now_utc();
    let laptop_id = snapshot
        .lookup(&garmr::identity::hash_key(laptop_secret), now)
        .expect("laptop identity");
    let ci_id = snapshot
        .lookup(&garmr::identity::hash_key(ci_secret), now)
        .expect("ci identity");

    // Assert
    let laptop_grants = snapshot.grants_for(&laptop_id);
    let ci_grants = snapshot.grants_for(&ci_id);
    assert_eq!(laptop_grants.entries().len(), 1);
    assert_eq!(ci_grants.entries().len(), 2);
    assert_eq!(
        ci_grants.entries()[1].level,
        garmr::mcp::grants::PrincipalLevel::Key
    );
    assert_eq!(
        ci_grants.entries()[1].target,
        garmr::mcp::grants::Target::Mcp(garmr::mcp::grants::McpTarget::tool("files", "read"))
    );
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn a_seed_with_limit_tool_calls_applies_and_loads_into_snapshot(pool: PgPool) {
    // Arrange: a seed with a tool-call-only org budget and a combined member budget.
    let secret = "sk-garmr-seed-tool-calls-alice";
    let source = format!(
        r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{hash}"

[[budgets]]
org = "acme"
scope = "org"
period = "daily"
limit_tool_calls = 300

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "weekly"
limit_usd = "12.50"
limit_tokens = 250000
limit_tool_calls = 75
"#,
        hash = hex::encode(garmr::identity::hash_key(secret)),
    );
    let seed = Seed::parse(&source).expect("parse");

    // Act
    let outcome = seed.apply(&pool).await.expect("apply");

    // Assert
    let SeedOutcome::Applied(summary) = outcome else {
        panic!("expected seed to apply, got {outcome:?}");
    };
    assert_eq!(summary.budgets, 2);

    let catalog = std::sync::Arc::new(garmr::pricing::Catalog::built_in().expect("catalog"));
    let snapshot = garmr::store::PgStore::from_pool(pool)
        .load_snapshot(&catalog)
        .await
        .expect("load snapshot");
    let now = time::OffsetDateTime::now_utc();
    let alice = snapshot
        .lookup(&garmr::identity::hash_key(secret), now)
        .expect("alice");
    let rules = snapshot.rules(alice.org_id).expect("org rules");
    let limits = rules.limits(&alice, now.to_utc());
    assert_eq!(limits.len(), 2);
    assert_eq!(limits[0].scope, garmr::budget::BudgetScope::Org);
    assert_eq!(limits[0].period, garmr::period::Period::Daily);
    assert_eq!(limits[0].micros, None);
    assert_eq!(limits[0].tokens, None);
    assert_eq!(limits[0].tool_calls, Some(300));

    assert_eq!(limits[1].scope, garmr::budget::BudgetScope::Developer);
    assert_eq!(limits[1].period, garmr::period::Period::Weekly);
    assert_eq!(
        limits[1].micros,
        Some(garmr::money::Micros::new(12_500_000))
    );
    assert_eq!(limits[1].tokens, Some(250_000));
    assert_eq!(limits[1].tool_calls, Some(75));
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn a_seed_with_limit_tool_calls_records_limit_tool_calls_in_audit(pool: PgPool) {
    // Arrange
    let source = r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[budgets]]
org = "acme"
scope = "org"
period = "daily"
limit_tool_calls = 300

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "weekly"
limit_usd = "12.50"
limit_tokens = 250000
limit_tool_calls = 75
"#;
    let seed = Seed::parse(source).expect("parse");

    // Act
    let outcome = seed.apply(&pool).await.expect("apply");
    assert!(matches!(outcome, SeedOutcome::Applied(_)));

    // Assert
    let afters: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT after FROM admin_audit WHERE action = 'budget.create' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("audit rows");
    assert_eq!(afters.len(), 2);
    assert_eq!(afters[0]["limit_tool_calls"], 300);
    assert_eq!(afters[1]["limit_tool_calls"], 75);
}
