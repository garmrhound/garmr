use std::sync::Arc;

use time::{OffsetDateTime, UtcDateTime, macros::utc_datetime};

use super::*;
use crate::{
    budget::BudgetScope,
    identity::hash_key,
    money::Micros,
    period::Period,
    policy::{Enforcement, StoreUnavailable},
    pricing::{Catalog, Catalogs, Priced},
    usage::Usage,
};

const ALICE_KEY: &str = "sk-garmr-test-alice";
const BOB_KEY: &str = "sk-garmr-test-bob";
const NOW: UtcDateTime = utc_datetime!(2026-11-15 12:00);

fn seed() -> Seed {
    let source = format!(
        r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[orgs]]
slug = "quiet"
name = "Quiet"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[members]]
org = "acme"
slug = "bob"
display_name = "Bob"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[memberships]]
org = "acme"
team = "payments"
member = "bob"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{alice}"

[[keys]]
org = "acme"
team = "payments"
member = "bob"
label = "ci"
key_sha256 = "{bob}"

[[budgets]]
org = "acme"
scope = "team_default_member"
team = "payments"
period = "daily"
limit_usd = "50.00"
limit_tokens = 20000000

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "daily"
limit_usd = "100.00"

[[budgets]]
org = "acme"
scope = "org"
period = "monthly"
limit_usd = "1000"
effective_from = 2030-01-01T00:00:00Z

[[policies]]
org = "acme"
enforcement = "loose"
on_store_unavailable = "block"

[[price_overrides]]
org = "acme"
discount_ppm = 100000
"#,
        alice = hex::encode(hash_key(ALICE_KEY)),
        bob = hex::encode(hash_key(BOB_KEY)),
    );
    Seed::parse(&source).expect("valid seed")
}

fn catalog() -> Arc<Catalog> {
    Arc::new(Catalog::built_in().expect("catalog"))
}

fn snapshot() -> crate::control::ControlSnapshot {
    seed()
        .snapshot(&Catalogs::new([catalog()]), NOW)
        .expect("snapshot")
}

fn now() -> OffsetDateTime {
    OffsetDateTime::from(NOW)
}

#[test]
fn every_seeded_key_resolves_to_its_member() {
    // Act
    let snapshot = snapshot();

    // Assert
    let alice = snapshot
        .lookup(&hash_key(ALICE_KEY), now())
        .expect("alice's key");
    let bob = snapshot
        .lookup(&hash_key(BOB_KEY), now())
        .expect("bob's key");
    assert_eq!(
        (
            alice.org.as_str(),
            alice.team.as_str(),
            alice.developer.as_str(),
            alice.key_label.as_str()
        ),
        ("acme", "payments", "alice", "laptop")
    );
    assert_eq!(bob.developer, "bob");
    assert_eq!(alice.org_id, bob.org_id);
    assert_eq!(alice.team_id, bob.team_id);
    assert_ne!(alice.membership_id, bob.membership_id);
    assert_ne!(alice.key_id, bob.key_id);
    assert_eq!(snapshot.key_count(), 2);
    assert_eq!(snapshot.lookup(&hash_key("sk-garmr-other"), now()), None);
}

#[test]
fn a_member_budget_wins_over_the_team_default_and_future_budgets_wait() {
    // Arrange
    let snapshot = snapshot();
    let alice = snapshot.lookup(&hash_key(ALICE_KEY), now()).expect("alice");
    let bob = snapshot.lookup(&hash_key(BOB_KEY), now()).expect("bob");
    let rules = snapshot.rules(alice.org_id).expect("acme's rules");

    // Act
    let alice_limits = rules.limits(&alice, NOW);
    let bob_limits = rules.limits(&bob, NOW);
    let later = rules.limits(&alice, utc_datetime!(2030-01-02 00:00));

    // Assert
    let shown = |limits: &[crate::budget::rules::Limit]| {
        limits
            .iter()
            .map(|limit| (limit.scope, limit.period, limit.micros, limit.tokens))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shown(&alice_limits),
        [(
            BudgetScope::Developer,
            Period::Daily,
            Some(Micros::new(100_000_000)),
            None
        )]
    );
    assert_eq!(
        shown(&bob_limits),
        [(
            BudgetScope::Developer,
            Period::Daily,
            Some(Micros::new(50_000_000)),
            Some(20_000_000)
        )]
    );
    assert_eq!(later.len(), 2, "the org budget starts in 2030");
    assert_eq!(later[0].scope, BudgetScope::Org);
}

#[test]
fn policies_are_in_force_from_the_moment_the_seed_loads() {
    // Arrange
    let snapshot = snapshot();
    let alice = snapshot.lookup(&hash_key(ALICE_KEY), now()).expect("alice");
    let rules = snapshot.rules(alice.org_id).expect("acme's rules");

    // Act
    let policies = rules.policies(alice.team_id, NOW);
    let before = rules.policies(alice.team_id, utc_datetime!(2026-11-15 11:59));

    // Assert
    assert_eq!(policies.enforcement, Enforcement::Loose);
    assert_eq!(policies.on_store_unavailable, StoreUnavailable::Block);
    assert_eq!(
        before.enforcement,
        Enforcement::Strict,
        "the default before"
    );
}

#[test]
fn a_price_override_is_in_the_org_s_book() {
    // Arrange
    let snapshot = snapshot();
    let alice = snapshot.lookup(&hash_key(ALICE_KEY), now()).expect("alice");
    let book = snapshot
        .rules(alice.org_id)
        .and_then(|rules| rules.prices.get(crate::provider::ANTHROPIC))
        .cloned()
        .expect("an anthropic book");
    let plain = crate::pricing::PriceBook::new(catalog(), Vec::new());
    let usage = Usage {
        input_tokens: 1_000_000,
        ..Usage::ANTHROPIC_ZERO
    };

    // Act
    let discounted = book.price(Some("claude-haiku-5-5"), &usage, NOW);
    let list = plain.price(Some("claude-haiku-5-5"), &usage, NOW);

    // Assert
    let (Priced::Cost { amount: paid, .. }, Priced::Cost { amount: full, .. }) = (discounted, list)
    else {
        panic!("both priced");
    };
    assert_eq!(paid.get() * 10, full.get() * 9, "10% off");
}

#[test]
fn an_org_with_no_rows_still_has_rules_at_catalog_prices() {
    // Arrange: "quiet" has no teams, keys, budgets or policies.
    let snapshot = snapshot();
    let alice = snapshot.lookup(&hash_key(ALICE_KEY), now()).expect("alice");

    // Act
    let orgs_with_rules = snapshot.org_count();

    // Assert
    assert_eq!(orgs_with_rules, 2);
    assert!(snapshot.rules(alice.org_id).is_some());
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_grants_load_into_the_ephemeral_snapshot_and_evaluate() {
    // Arrange: org ceiling `files:*`, team narrows to `tool:read` + `resource:file:///docs/`,
    // alice's key narrows to `tool:read` only; bob has no key grant so inherits team grants.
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

[[members]]
org = "acme"
slug = "bob"
display_name = "Bob"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[memberships]]
org = "acme"
team = "payments"
member = "bob"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{alice}"

[[keys]]
org = "acme"
team = "payments"
member = "bob"
label = "ci"
key_sha256 = "{bob}"

[[mcp_grants]]
org = "acme"
scope = "org"
server = "files"
kind = "all"
name = "*"

[[mcp_grants]]
org = "acme"
scope = "team"
team = "payments"
server = "files"
kind = "tool"
name = "read"

[[mcp_grants]]
org = "acme"
scope = "team"
team = "payments"
server = "files"
kind = "resource"
name = "file:///docs/"

[[mcp_grants]]
org = "acme"
scope = "key"
team = "payments"
member = "alice"
key = "laptop"
server = "files"
kind = "tool"
name = "read"
"#,
        alice = hex::encode(hash_key(ALICE_KEY)),
        bob = hex::encode(hash_key(BOB_KEY)),
    );
    let seed = Seed::parse(&source).expect("valid seed");

    // Act
    let snapshot = seed
        .snapshot(&Catalogs::new([catalog()]), NOW)
        .expect("snapshot");
    let alice_id = snapshot.lookup(&hash_key(ALICE_KEY), now()).expect("alice");
    let bob_id = snapshot.lookup(&hash_key(BOB_KEY), now()).expect("bob");

    // Assert
    assert_eq!(snapshot.mcp_grants().len(), 4);
    let alice_grants = snapshot.grants_for(&alice_id);
    let bob_grants = snapshot.grants_for(&bob_id);
    assert_eq!(alice_grants.entries().len(), 4);
    assert_eq!(bob_grants.entries().len(), 3);
    let alice_ids: Vec<_> = alice_grants
        .entries()
        .iter()
        .map(|g| g.id.as_deref())
        .collect();
    assert_eq!(
        alice_ids,
        vec![
            Some("seed:mcp_grants[0]"),
            Some("seed:mcp_grants[1]"),
            Some("seed:mcp_grants[2]"),
            Some("seed:mcp_grants[3]"),
        ]
    );
}

#[cfg(feature = "mcp")]
#[test]
fn a_key_scoped_grant_lands_only_on_the_named_key_when_a_membership_has_two_keys() {
    // Arrange: alice has two keys (`laptop` and `ci`) under the same membership.
    // Only `ci` has a key-scoped narrowing grant.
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
        laptop = hex::encode(hash_key(ALICE_KEY)),
        ci = hex::encode(hash_key(BOB_KEY)),
    );
    let seed = Seed::parse(&source).expect("valid seed");

    // Act
    let snapshot = seed
        .snapshot(&Catalogs::new([catalog()]), NOW)
        .expect("snapshot");
    let laptop_id = snapshot
        .lookup(&hash_key(ALICE_KEY), now())
        .expect("laptop");
    let ci_id = snapshot.lookup(&hash_key(BOB_KEY), now()).expect("ci");
    let laptop_grants = snapshot.grants_for(&laptop_id);
    let ci_grants = snapshot.grants_for(&ci_id);

    // Assert
    assert_eq!(laptop_grants.entries().len(), 1);
    assert_eq!(ci_grants.entries().len(), 2);
    assert_eq!(
        ci_grants.entries()[1].id.as_deref(),
        Some("seed:mcp_grants[1]")
    );
}

#[cfg(feature = "mcp")]
#[test]
fn tool_calls_budgets_load_into_the_ephemeral_snapshot() {
    // Arrange: an org budget with limit_tool_calls alone, a team default with
    // limit_tool_calls, and a member budget combining all three measures.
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

[[members]]
org = "acme"
slug = "bob"
display_name = "Bob"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[memberships]]
org = "acme"
team = "payments"
member = "bob"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{alice}"

[[keys]]
org = "acme"
team = "payments"
member = "bob"
label = "ci"
key_sha256 = "{bob}"

[[budgets]]
org = "acme"
scope = "org"
period = "daily"
limit_tool_calls = 1000

[[budgets]]
org = "acme"
scope = "team_default_member"
team = "payments"
period = "daily"
limit_tool_calls = 50

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "daily"
limit_usd = "25.00"
limit_tokens = 500000
limit_tool_calls = 200
"#,
        alice = hex::encode(hash_key(ALICE_KEY)),
        bob = hex::encode(hash_key(BOB_KEY)),
    );
    let seed = Seed::parse(&source).expect("valid seed");

    // Act
    let snapshot = seed
        .snapshot(&Catalogs::new([catalog()]), NOW)
        .expect("snapshot");
    let alice = snapshot.lookup(&hash_key(ALICE_KEY), now()).expect("alice");
    let bob = snapshot.lookup(&hash_key(BOB_KEY), now()).expect("bob");
    let rules = snapshot.rules(alice.org_id).expect("acme's rules");
    let alice_limits = rules.limits(&alice, NOW);
    let bob_limits = rules.limits(&bob, NOW);

    // Assert
    let shown = |limits: &[crate::budget::rules::Limit]| {
        limits
            .iter()
            .map(|limit| {
                (
                    limit.scope,
                    limit.period,
                    limit.micros,
                    limit.tokens,
                    limit.tool_calls,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shown(&alice_limits),
        [
            (BudgetScope::Org, Period::Daily, None, None, Some(1000)),
            (
                BudgetScope::Developer,
                Period::Daily,
                Some(Micros::new(25_000_000)),
                Some(500_000),
                Some(200),
            ),
        ]
    );
    assert_eq!(
        shown(&bob_limits),
        [
            (BudgetScope::Org, Period::Daily, None, None, Some(1000)),
            (BudgetScope::Developer, Period::Daily, None, None, Some(50),),
        ]
    );
}
