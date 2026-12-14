//! Unit tests for seed validation: every refusal names its entry.

use super::*;
use crate::alias;

const ORG: &str = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
                   [[teams]]\norg = \"acme\"\nslug = \"payments\"\nname = \"Payments\"\n";

/// A member `a`, with no membership yet.
const MEMBER: &str = "[[members]]\norg = \"acme\"\nslug = \"a\"\ndisplay_name = \"A\"\n";

fn problem(source: &str) -> String {
    Seed::parse(source).expect_err("must fail").to_string()
}

#[test]
fn policies_and_overrides_need_known_orgs_and_teams() {
    // Arrange
    let cases = [
        (
            format!("{ORG}[[policies]]\norg = \"acme\"\nteam = \"search\"\n"),
            "policies[0] (acme/search): team \"search\" is not in org \"acme\"",
        ),
        (
            "[[price_overrides]]\norg = \"nope\"\ndiscount_ppm = 1\n".to_owned(),
            "price_overrides[0] (nope every model): org \"nope\" is not in the seed",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert_eq!(message, format!("invalid seed file: {expected}"));
    }
}

#[test]
fn budget_targets_must_match_their_scope() {
    // Arrange
    let budget = |fields: &str| {
        format!("{ORG}[[budgets]]\norg = \"acme\"\nperiod = \"daily\"\nlimit_usd = \"1\"\n{fields}")
    };
    let cases = [
        (
            budget("scope = \"team\"\n"),
            "a team budget needs a team and no member",
        ),
        (
            budget("scope = \"team_default_member\"\nteam = \"payments\"\nmember = \"a\"\n"),
            "a team_default_member budget needs a team and no member",
        ),
        (
            budget("scope = \"member\"\nteam = \"payments\"\n"),
            "a member budget needs a team and a member",
        ),
        (
            budget("scope = \"org\"\nmember = \"a\"\n"),
            "an org budget takes no team or member",
        ),
        (
            format!(
                "{MEMBER}{}",
                budget("scope = \"member\"\nteam = \"payments\"\nmember = \"a\"\n")
            ),
            "member \"a\" has no membership in team \"payments\"",
        ),
        // The old spellings are refused in the new words.
        (
            budget("scope = \"team_default_developer\"\nteam = \"payments\"\ndeveloper = \"a\"\n"),
            "a team_default_member budget needs a team and no member",
        ),
        (
            budget("scope = \"developer\"\nteam = \"payments\"\n"),
            "a member budget needs a team and a member",
        ),
        (
            budget("scope = \"team\"\nteam = \"search\"\n"),
            "team \"search\" is not in org \"acme\"",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert!(message.ends_with(expected), "{message}");
    }
}

#[test]
fn values_that_do_not_parse_are_named() {
    // Arrange
    let rates = |input: &str| {
        format!(
            "{ORG}[[price_overrides]]\norg = \"acme\"\n\
             [price_overrides.rates_usd_per_mtok]\ninput = \"{input}\"\noutput = \"20\"\n\
             cache_write_5m = \"5\"\ncache_write_1h = \"8\"\ncache_read = \"0.4\"\n"
        )
    };
    let cases = [
        (rates("four"), "rates_usd_per_mtok.input: "),
        (
            rates("1000.01"),
            "every override rate must be above zero and at most $1,000",
        ),
        (
            format!("{ORG}[[price_overrides]]\norg = \"acme\"\ndiscount_ppm = 1000000\n"),
            "discount must be from 0 up to 99.9999%",
        ),
        (
            format!("{ORG}[[policies]]\norg = \"acme\"\neffective_from = 2026-11-01T00:00:00\n"),
            "effective_from needs a date, time and UTC offset",
        ),
        (
            format!(
                "{ORG}[[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\nlimit_tokens = 1000000000000001\n"
            ),
            "a token limit must be at most 10^15",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert!(message.contains(expected), "{message}");
    }
}

#[test]
fn a_complete_entry_set_parses_into_typed_values() {
    // Arrange
    let source = format!(
        "{ORG}[[price_overrides]]\norg = \"acme\"\nmodel = \"claude-opus-5-5\"\n\
         effective_from = 2026-11-01T00:00:00+02:00\n\
         [price_overrides.rates_usd_per_mtok]\ninput = \"4\"\noutput = \"20\"\n\
         cache_write_5m = \"5\"\ncache_write_1h = \"8\"\ncache_read = \"0.4\"\n"
    );

    // Act
    let seed = Seed::parse(&source).expect("parse");

    // Assert
    let entry = &seed.price_overrides[0];
    assert_eq!(
        entry.rates.map(|rates| rates.cache_read),
        Some(Micros::new(400_000))
    );
    assert_eq!(
        entry.effective_from.map(OffsetDateTime::unix_timestamp),
        Some(1_793_484_000)
    );
}

#[test]
fn a_key_entry_never_shows_its_hash() {
    // Arrange
    let entry = KeyEntry {
        entry: "keys[0] (acme/payments/alice laptop)".into(),
        org: "acme".into(),
        team: "payments".into(),
        developer: "alice".into(),
        label: "laptop".into(),
        sha256: [0xab; 32],
    };

    // Act
    let shown = format!("{entry:?}");

    // Assert
    assert!(shown.contains("keys[0]"), "{shown}");
    assert!(!shown.contains("ab, ") && !shown.contains("171"), "{shown}");
}

#[test]
fn repeated_entries_and_the_placeholder_hash_are_refused() {
    // Arrange
    let key = |hash: &str| {
        format!(
            "[[keys]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"alice\"\n\
             label = \"{}\"\nkey_sha256 = \"{hash}\"\n",
            hash.len()
        )
    };
    let membership = "[[members]]\norg = \"acme\"\nslug = \"alice\"\ndisplay_name = \"A\"\n\
                      [[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"alice\"\n";
    let cases = [
        (
            format!("{ORG}[[orgs]]\nslug = \"acme\"\nname = \"Again\"\n"),
            "orgs[1] (acme): the org appears twice in the seed",
        ),
        (
            format!("{ORG}[[teams]]\norg = \"acme\"\nslug = \"payments\"\nname = \"P\"\n"),
            "teams[1] (acme/payments): the team appears twice in the seed",
        ),
        (
            format!("{ORG}{MEMBER}{MEMBER}"),
            "members[1] (acme/a): the member appears twice in the seed",
        ),
        (
            format!(
                "{ORG}{membership}{}{}",
                key(&"ab".repeat(32)),
                key(&"ab".repeat(32))
            ),
            "the key_sha256 appears twice in the seed",
        ),
        (
            format!("{ORG}{membership}{}", key(&"0".repeat(64))),
            "key_sha256 is the example placeholder",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert!(message.contains(expected), "{message}");
    }
}

#[test]
fn seed_text_in_errors_cannot_forge_a_log_line() {
    // Arrange: a team slug with a newline and a bidi override.
    let source = "[[teams]]\norg = \"x\"\nslug = \"p\\nlevel=error \\u202E\"\nname = \"P\"\n";

    // Act
    let message = problem(source);

    // Assert
    assert!(
        !message.contains('\n') && !message.contains('\u{202e}'),
        "{message}"
    );
    assert!(message.contains("\\u{a}level=error"), "{message}");
}

#[test]
fn a_missing_seed_file_names_the_path() {
    // Act
    let error = Seed::load(Path::new("/nonexistent/seed.toml")).expect_err("must fail");

    // Assert
    assert_eq!(
        error.to_string(),
        "cannot read seed file /nonexistent/seed.toml"
    );
}

#[test]
fn the_example_seed_file_loads() {
    // Act
    let seed = Seed::load(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/config/seed.example.toml"
    )))
    .expect("load");

    // Assert
    assert_eq!((seed.orgs.len(), seed.budgets.len()), (1, 4));
}

#[test]
fn policies_take_an_enforcement_and_overrides_a_provider() {
    // Arrange
    let source = format!(
        "{ORG}[[policies]]\norg = \"acme\"\nteam = \"payments\"\nenforcement = \"loose\"\n\
         [[price_overrides]]\norg = \"acme\"\ndiscount_ppm = 1\n\
         [[price_overrides]]\norg = \"acme\"\nprovider = \"bedrock\"\ndiscount_ppm = 2\n"
    );

    // Act
    let seed = Seed::parse(&source).expect("valid");

    // Assert
    assert_eq!(seed.policies[0].enforcement, Some(Enforcement::Loose));
    assert_eq!(seed.price_overrides[0].provider, "anthropic", "the default");
    assert_eq!(seed.price_overrides[1].provider, "bedrock");
}

#[test]
fn an_override_provider_must_be_a_provider_name() {
    // Arrange
    let source = format!("{ORG}[[price_overrides]]\norg = \"acme\"\nprovider = \"Bed Rock\"\n");

    // Act
    let message = problem(&source);

    // Assert
    assert!(
        message.ends_with("provider \"Bed Rock\" is not a valid provider name"),
        "{message}"
    );
}

// ---- The vocabulary freeze: old names are read as aliases ----

const HASH: &str = "ab00000000000000000000000000000000000000000000000000000000000000";

/// One seed that uses every renamed name, spelled with `@…@` placeholders.
const TEMPLATE: &str = r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[@MEMBERS@]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "payments"
@MEMBER@ = "alice"

[[keys]]
org = "acme"
team = "payments"
@MEMBER@ = "alice"
label = "laptop"
key_sha256 = "ab00000000000000000000000000000000000000000000000000000000000000"

[[budgets]]
org = "acme"
scope = "@TEAM_DEFAULT@"
team = "payments"
period = "daily"
limit_usd = "50"

[[budgets]]
org = "acme"
scope = "@SCOPE@"
team = "payments"
@MEMBER@ = "alice"
period = "daily"
limit_usd = "100"

[[policies]]
org = "acme"
@UNPRICED@ = "@HOLD@"
"#;

fn current_names() -> String {
    TEMPLATE
        .replace("@MEMBERS@", "members")
        .replace("@MEMBER@", "member")
        .replace("@TEAM_DEFAULT@", "team_default_member")
        .replace("@SCOPE@", "member")
        .replace("@UNPRICED@", "on_unpriced_model")
        .replace("@HOLD@", "hold_estimate")
}

fn old_names() -> String {
    TEMPLATE
        .replace("@MEMBERS@", "developers")
        .replace("@MEMBER@", "developer")
        .replace("@TEAM_DEFAULT@", "team_default_developer")
        .replace("@SCOPE@", "developer")
        .replace("@UNPRICED@", "on_unknown_model")
        .replace("@HOLD@", "charge_reservation")
}

fn renames(seed: &Seed) -> Vec<alias::Rename> {
    seed.deprecations()
        .iter()
        .map(|notice| notice.rename())
        .collect()
}

#[test]
fn the_old_names_parse_to_the_same_entries_as_the_new_ones() {
    // Act
    let old = Seed::parse(&old_names()).expect("old names");
    let new = Seed::parse(&current_names()).expect("new names");

    // Assert
    assert_eq!(old.orgs, new.orgs);
    assert_eq!(old.teams, new.teams);
    assert_eq!(old.developers, new.developers);
    assert_eq!(old.memberships, new.memberships);
    assert_eq!(old.keys, new.keys);
    assert_eq!(old.budgets, new.budgets);
    assert_eq!(old.policies, new.policies);
    assert_eq!(
        new.policies[0].on_unknown_model,
        Some(UnknownModel::ChargeReservation)
    );
}

#[test]
fn the_new_names_give_no_notice() {
    // Act
    let seed = Seed::parse(&current_names()).expect("parse");

    // Assert
    assert_eq!(seed.deprecations(), []);
}

#[test]
fn every_old_name_gives_exactly_one_notice_in_first_use_order() {
    // Act
    let seed = Seed::parse(&old_names()).expect("parse");

    // Assert: the table, the key (used four times), both scopes, the policy
    // key, then its value.
    assert_eq!(
        renames(&seed),
        [
            alias::MEMBERS_TABLE,
            alias::MEMBER_KEY,
            alias::SCOPE_TEAM_DEFAULT_MEMBER,
            alias::SCOPE_MEMBER,
            alias::ON_UNPRICED_MODEL,
            alias::HOLD_ESTIMATE,
        ]
    );
}

#[test]
fn different_renames_are_independent_in_one_file() {
    // Arrange: the old key with the new value, and the old table with the
    // new key.
    let source = old_names()
        .replace("developer = ", "member = ")
        .replace("charge_reservation", "hold_estimate")
        .replace("team_default_developer", "team_default_member")
        .replace("scope = \"developer\"", "scope = \"member\"");

    // Act
    let seed = Seed::parse(&source).expect("parse");

    // Assert
    assert_eq!(
        renames(&seed),
        [alias::MEMBERS_TABLE, alias::ON_UNPRICED_MODEL]
    );
}

#[test]
fn an_old_policy_value_under_the_new_key_gives_the_value_notice_only() {
    // Arrange
    let source =
        format!("{ORG}[[policies]]\norg = \"acme\"\non_unpriced_model = \"charge_reservation\"\n");

    // Act
    let seed = Seed::parse(&source).expect("parse");

    // Assert
    assert_eq!(renames(&seed), [alias::HOLD_ESTIMATE]);
    assert_eq!(
        seed.policies[0].on_unknown_model,
        Some(UnknownModel::ChargeReservation)
    );
}

#[test]
fn block_is_not_a_renamed_value() {
    // Arrange
    let source = format!("{ORG}[[policies]]\norg = \"acme\"\non_unpriced_model = \"block\"\n");

    // Act
    let seed = Seed::parse(&source).expect("parse");

    // Assert
    assert_eq!(seed.deprecations(), []);
    assert_eq!(seed.policies[0].on_unknown_model, Some(UnknownModel::Block));
}

#[test]
fn a_name_spelled_both_ways_is_refused_with_the_rename_s_text() {
    // Arrange
    let members = |first: &str, second: &str| {
        format!(
            "{ORG}[[{first}]]\norg = \"acme\"\nslug = \"a\"\ndisplay_name = \"A\"\n\
             [[{second}]]\norg = \"acme\"\nslug = \"b\"\ndisplay_name = \"B\"\n"
        )
    };
    let memberships = |first: &str, second: &str| {
        format!(
            "{ORG}{MEMBER}[[members]]\norg = \"acme\"\nslug = \"b\"\ndisplay_name = \"B\"\n\
             [[memberships]]\norg = \"acme\"\nteam = \"payments\"\n{first} = \"a\"\n\
             [[memberships]]\norg = \"acme\"\nteam = \"payments\"\n{second} = \"b\"\n"
        )
    };
    let budgets = |first: &str, second: &str| {
        format!(
            "{ORG}[[budgets]]\norg = \"acme\"\nscope = \"{first}\"\nteam = \"payments\"\n\
             period = \"daily\"\nlimit_usd = \"1\"\n\
             [[budgets]]\norg = \"acme\"\nscope = \"{second}\"\nteam = \"payments\"\n\
             period = \"weekly\"\nlimit_usd = \"1\"\n"
        )
    };
    let policies = |first: &str, second: &str| {
        format!(
            "{ORG}[[policies]]\norg = \"acme\"\n{first}\n[[policies]]\norg = \"acme\"\n{second}\n"
        )
    };
    let cases = [
        (members("members", "developers"), alias::MEMBERS_TABLE),
        (memberships("member", "developer"), alias::MEMBER_KEY),
        (
            budgets("team_default_member", "team_default_developer"),
            alias::SCOPE_TEAM_DEFAULT_MEMBER,
        ),
        (
            policies(
                "on_unpriced_model = \"block\"",
                "on_unknown_model = \"block\"",
            ),
            alias::ON_UNPRICED_MODEL,
        ),
        (
            policies(
                "on_unpriced_model = \"hold_estimate\"",
                "on_unpriced_model = \"charge_reservation\"",
            ),
            alias::HOLD_ESTIMATE,
        ),
    ];

    for (source, rename) in cases {
        // Act
        let message = problem(&source);

        // Assert: across entries the refusal is about the seed.
        assert_eq!(message, format!("invalid seed file: seed: {}", rename.both));
        assert!(!message.contains("duplicate field"), "{message}");
    }
}

#[test]
fn a_member_scope_spelled_both_ways_is_refused() {
    // Arrange
    let source = format!(
        "{ORG}{MEMBER}\
         [[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"a\"\n\
         [[budgets]]\norg = \"acme\"\nscope = \"member\"\nteam = \"payments\"\nmember = \"a\"\n\
         period = \"daily\"\nlimit_usd = \"1\"\n\
         [[budgets]]\norg = \"acme\"\nscope = \"developer\"\nteam = \"payments\"\nmember = \"a\"\n\
         period = \"weekly\"\nlimit_usd = \"1\"\n"
    );

    // Act
    let message = problem(&source);

    // Assert
    assert_eq!(
        message,
        format!("invalid seed file: seed: {}", alias::SCOPE_MEMBER.both)
    );
}

#[test]
fn a_member_named_both_ways_in_one_entry_is_refused_naming_the_entry() {
    // Arrange
    let both = "member = \"a\"\ndeveloper = \"a\"\n";
    let cases = [
        (
            format!("{ORG}{MEMBER}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\n{both}"),
            "memberships[0] (acme/payments/?)",
        ),
        (
            format!(
                "{ORG}{MEMBER}[[keys]]\norg = \"acme\"\nteam = \"payments\"\n{both}\
                 label = \"laptop\"\nkey_sha256 = \"{HASH}\"\n"
            ),
            "keys[0] (acme/payments/? laptop)",
        ),
        (
            format!(
                "{ORG}{MEMBER}[[budgets]]\norg = \"acme\"\nscope = \"member\"\n\
                 team = \"payments\"\n{both}period = \"daily\"\nlimit_usd = \"1\"\n"
            ),
            "budgets[0] (acme/payments/? member daily)",
        ),
    ];

    for (source, entry) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert_eq!(
            message,
            format!("invalid seed file: {entry}: {}", alias::MEMBER_KEY.both)
        );
    }
}

#[test]
fn both_policy_keys_in_one_entry_are_refused_naming_the_entry() {
    // Arrange
    let source = format!(
        "{ORG}[[policies]]\norg = \"acme\"\nteam = \"payments\"\n\
         on_unpriced_model = \"block\"\non_unknown_model = \"block\"\n"
    );

    // Act
    let message = problem(&source);

    // Assert
    assert_eq!(
        message,
        format!(
            "invalid seed file: policies[0] (acme/payments): {}",
            alias::ON_UNPRICED_MODEL.both
        )
    );
}

#[test]
fn a_membership_or_key_with_no_member_says_it_needs_one() {
    // Arrange
    let cases = [
        (
            format!("{ORG}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\n"),
            "memberships[0] (acme/payments/?): needs a member",
        ),
        (
            format!(
                "{ORG}[[keys]]\norg = \"acme\"\nteam = \"payments\"\nlabel = \"laptop\"\n\
                 key_sha256 = \"{HASH}\"\n"
            ),
            "keys[0] (acme/payments/? laptop): needs a member",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert_eq!(message, format!("invalid seed file: {expected}"));
    }
}

#[test]
fn a_membership_of_an_unknown_member_names_the_member() {
    // Arrange
    let source =
        format!("{ORG}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"ghost\"\n");

    // Act
    let message = problem(&source);

    // Assert
    assert_eq!(
        message,
        "invalid seed file: memberships[0] (acme/payments/ghost): member \"ghost\" is not in \
         org \"acme\""
    );
}

#[test]
fn a_misspelled_name_is_offered_only_current_spellings() {
    // Arrange
    let membership = |field: &str| {
        format!("{ORG}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\n{field}\n")
    };
    let cases = [
        (
            "[[memberz]]\n".to_owned(),
            "expected one of `orgs`, `teams`, `members`, `memberships`, `keys`, `budgets`, \
             `policies`, `price_overrides`, `mcp_grants`",
        ),
        (
            membership("membr = \"a\""),
            "expected one of `org`, `team`, `member`",
        ),
        (
            format!("{ORG}[[budgets]]\norg = \"acme\"\nscope = \"memberr\"\n"),
            "expected one of `org`, `team`, `team_default_member`, `member`",
        ),
        (
            format!("{ORG}[[policies]]\norg = \"acme\"\non_unpriced_model = \"nope\"\n"),
            "expected `hold_estimate` or `block`",
        ),
    ];

    for (source, expected) in cases {
        // Act
        let message = problem(&source);

        // Assert
        assert!(message.ends_with(expected), "{message}");
        assert!(!message.contains("developer"), "{message}");
        assert!(!message.contains("on_unknown_model"), "{message}");
    }
}

#[test]
fn the_example_seed_file_uses_no_old_name_and_gives_no_notice() {
    // Arrange
    let path = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/config/seed.example.toml"
    ));
    let text = std::fs::read_to_string(path).expect("read");

    // Act
    let seed = Seed::load(path).expect("load");

    // Assert
    assert_eq!(seed.deprecations(), []);
    for old in ["developer", "on_unknown_model", "charge_reservation"] {
        assert!(!text.contains(old), "{old}");
    }
}

#[cfg(not(feature = "mcp"))]
#[test]
fn mcp_grants_are_refused_without_the_mcp_feature_and_never_echo_uris() {
    // Arrange
    let source = format!(
        "{ORG}
[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"files\"
kind = \"resource\"
name = \"file:///docs/secret-uri-token\"
"
    );

    // Act
    let error = Seed::parse(&source).expect_err("must fail without mcp feature");

    // Assert
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("--features mcp"), "{shown}");
    assert!(!shown.contains("secret-uri-token"), "{shown}");
}

#[cfg(feature = "mcp")]
mod mcp_grants_validation {
    use super::*;
    use crate::{
        mcp::grants::{McpTarget, Target, TargetKind},
        pricing::{Catalog, Catalogs},
    };
    use std::sync::Arc;
    use time::macros::utc_datetime;

    const TENANT_WITH_KEY: &str = r#"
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
"#;

    #[test]
    fn mcp_grants_parse_across_all_four_scopes_and_normalise_resource_uris() {
        // Arrange
        let source = format!(
            "{TENANT_WITH_KEY}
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
scope = \"member\"
member = \"alice\"
server = \"files\"
kind = \"resource\"
name = \"*\"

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

        // Act
        let seed = Seed::parse(&source).expect("valid mcp_grants");
        let catalog = Arc::new(Catalog::built_in().expect("catalog"));
        let snapshot = seed
            .snapshot(&Catalogs::new([catalog]), utc_datetime!(2026-11-15 12:00))
            .expect("snapshot");
        let hash: [u8; 32] =
            hex::decode("aa00000000000000000000000000000000000000000000000000000000000000")
                .unwrap()
                .try_into()
                .unwrap();
        let alice = snapshot
            .lookup(&hash, time::OffsetDateTime::now_utc())
            .expect("alice");
        let grants = snapshot.grants_for(&alice);

        // Assert
        assert_eq!(grants.entries().len(), 5);
        assert!(
            grants
                .entries()
                .iter()
                .any(|g| g.target == Target::Mcp(McpTarget::server_all("files")))
        );
        assert!(
            grants
                .entries()
                .iter()
                .any(|g| g.target == Target::Mcp(McpTarget::tool("files", "read")))
        );
        assert!(
            grants
                .entries()
                .iter()
                .any(|g| g.target == Target::Mcp(McpTarget::resource("files", "x://host/a~b")))
        );
        assert!(
            grants.entries().iter().any(
                |g| g.target == Target::Mcp(McpTarget::kind_all("files", TargetKind::Resource))
            )
        );
        assert!(
            grants
                .entries()
                .iter()
                .any(|g| g.target == Target::Mcp(McpTarget::prompt("files", "summarise")))
        );
    }

    #[test]
    fn mcp_grants_reject_broken_references_scope_mismatches_and_ambiguous_keys() {
        // Arrange
        let dup_keys = format!(
            "{TENANT_WITH_KEY}
[[keys]]
org = \"acme\"
team = \"payments\"
member = \"alice\"
label = \"laptop\"
key_sha256 = \"bb00000000000000000000000000000000000000000000000000000000000000\"

[[mcp_grants]]
org = \"acme\"
scope = \"key\"
team = \"payments\"
member = \"alice\"
key = \"laptop\"
server = \"files\"
kind = \"tool\"
name = \"read\"
"
        );
        let cases = [
            (
                format!(
                    "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"nope\"\nscope = \"org\"\nserver = \"files\"\nkind = \"all\"\nname = \"*\"\n"
                ),
                "org \"nope\" is not in the seed",
            ),
            (
                format!(
                    "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"acme\"\nscope = \"org\"\nteam = \"payments\"\nserver = \"files\"\nkind = \"all\"\nname = \"*\"\n"
                ),
                "an org grant takes no team, member or key",
            ),
            (
                format!(
                    "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"acme\"\nscope = \"team\"\nserver = \"files\"\nkind = \"all\"\nname = \"*\"\n"
                ),
                "a team grant needs a team and no member or key",
            ),
            (
                format!(
                    "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"acme\"\nscope = \"member\"\nteam = \"payments\"\nmember = \"alice\"\nserver = \"files\"\nkind = \"all\"\nname = \"*\"\n"
                ),
                "a member grant needs a member and no team or key",
            ),
            (
                format!(
                    "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"acme\"\nscope = \"key\"\nteam = \"payments\"\nmember = \"alice\"\nserver = \"files\"\nkind = \"all\"\nname = \"*\"\n"
                ),
                "a key grant needs a team, member and key",
            ),
            (
                format!(
                    "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"acme\"\nscope = \"key\"\nteam = \"payments\"\nmember = \"alice\"\nkey = \"missing\"\nserver = \"files\"\nkind = \"all\"\nname = \"*\"\n"
                ),
                "key \"missing\" is not in membership \"payments/alice\"",
            ),
            (dup_keys, "key \"laptop\" is ambiguous"),
        ];

        for (source, expected) in cases {
            // Act
            let message = problem(&source);

            // Assert
            assert!(
                message.contains(expected),
                "expected `{expected}` in `{message}`"
            );
        }
    }

    #[test]
    fn mcp_grants_reject_invalid_targets_and_uris_without_echoing_them() {
        // Arrange
        let cases = [
            (
                "server = \"Bad_Slug\"\nkind = \"tool\"\nname = \"read\"",
                "server must be 1–63 lowercase letters, digits and inner hyphens",
                "Bad_Slug",
            ),
            (
                "server = \"other\"\nkind = \"tool\"\nname = \"read\"",
                "server slug is reserved",
                "",
            ),
            (
                "server = \"files\"\nkind = \"all\"\nname = \"secret-tool-name\"",
                "kind \"all\" requires name = \"*\"",
                "secret-tool-name",
            ),
            (
                "server = \"files\"\nkind = \"tool\"\nname = \" padded-secret \"",
                "name must be 1–2048 characters with no leading or trailing whitespace",
                "padded-secret",
            ),
            (
                "server = \"files\"\nkind = \"tool\"\nname = \"read\\nsecret-tool\"",
                "name must not contain control characters",
                "secret-tool",
            ),
            (
                "server = \"files\"\nkind = \"prompt\"\nname = \"sum\\tsecret-prompt\"",
                "name must not contain control characters",
                "secret-prompt",
            ),
            (
                "server = \"files\"\nkind = \"resource\"\nname = \"file:///docs/../secret-path\"",
                "name: resource URI contains a dot segment",
                "secret-path",
            ),
            (
                "server = \"files\"\nkind = \"resource\"\nname = \"file:///docs/%2Fsecret-slash\"",
                "name: resource URI contains an encoded slash",
                "secret-slash",
            ),
            (
                "server = \"files\"\nkind = \"resource\"\nname = \"x://\"",
                "name: resource URI is unreadable or invalid",
                "x://",
            ),
        ];

        for (fields, expected, must_not_echo) in cases {
            let source = format!(
                "{TENANT_WITH_KEY}\n[[mcp_grants]]\norg = \"acme\"\nscope = \"org\"\n{fields}\n"
            );

            // Act
            let error = Seed::parse(&source).expect_err("must fail");
            let shown = format!("{error} {error:?}");

            // Assert
            assert!(
                shown.contains(expected),
                "expected `{expected}` in `{shown}`"
            );
            if !must_not_echo.is_empty() {
                assert!(
                    !shown.contains(must_not_echo),
                    "leaked `{must_not_echo}` in `{shown}`"
                );
            }
        }
    }

    #[test]
    fn duplicate_mcp_grants_including_normalised_resource_uris_are_refused() {
        // Arrange: second entry normalises to the same URI as the first.
        let source = format!(
            "{TENANT_WITH_KEY}
[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"files\"
kind = \"resource\"
name = \"x://host/a~b\"

[[mcp_grants]]
org = \"acme\"
scope = \"org\"
server = \"files\"
kind = \"resource\"
name = \"x://Host/a%7Eb\"
"
        );

        // Act
        let message = problem(&source);

        // Assert
        assert!(
            message.contains("the grant appears twice in the seed"),
            "{message}"
        );
        assert!(!message.contains("a%7Eb"), "{message}");
    }

    #[test]
    fn a_budget_with_limit_tool_calls_parses_alone_and_combined_and_checks_bounds() {
        // Arrange: tool-call limit alone, zero (blocks all calls), max (10^15), and combined.
        let source = format!(
            "{TENANT_WITH_KEY}
[[budgets]]
org = \"acme\"
scope = \"org\"
period = \"daily\"
limit_tool_calls = 500

[[budgets]]
org = \"acme\"
scope = \"team\"
team = \"payments\"
period = \"weekly\"
limit_tool_calls = 0

[[budgets]]
org = \"acme\"
scope = \"team_default_member\"
team = \"payments\"
period = \"monthly\"
limit_tool_calls = 1000000000000000

[[budgets]]
org = \"acme\"
scope = \"member\"
team = \"payments\"
member = \"alice\"
period = \"daily\"
limit_usd = \"10.00\"
limit_tokens = 100000
limit_tool_calls = 25
"
        );

        // Act
        let seed = Seed::parse(&source).expect("valid tool_calls budgets");

        // Assert
        assert_eq!(seed.budgets.len(), 4);
        assert_eq!(seed.budgets[0].limit.limit_micros(), None);
        assert_eq!(seed.budgets[0].limit.limit_tokens(), None);
        assert_eq!(seed.budgets[0].limit.limit_tool_calls(), Some(500));
        assert_eq!(seed.budgets[1].limit.limit_tool_calls(), Some(0));
        assert_eq!(
            seed.budgets[2].limit.limit_tool_calls(),
            Some(1_000_000_000_000_000)
        );
        assert_eq!(
            seed.budgets[3].limit.limit_micros(),
            Some(Micros::new(10_000_000))
        );
        assert_eq!(seed.budgets[3].limit.limit_tokens(), Some(100_000));
        assert_eq!(seed.budgets[3].limit.limit_tool_calls(), Some(25));

        // Out of range: 10^15 + 1.
        let over_max = format!(
            "{TENANT_WITH_KEY}\n[[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\n\
             limit_tool_calls = 1000000000000001\n"
        );
        let message = problem(&over_max);
        assert!(
            message.contains("a tool-call limit must be at most 10^15"),
            "{message}"
        );

        // No measure at all names limit_tool_calls too.
        let no_measure = format!(
            "{TENANT_WITH_KEY}\n[[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\n"
        );
        let message = problem(&no_measure);
        assert!(
            message.contains("a budget needs limit_usd, limit_tokens or limit_tool_calls"),
            "{message}"
        );
    }
}

#[cfg(not(feature = "mcp"))]
#[test]
fn a_budget_with_limit_tool_calls_is_refused_without_the_mcp_feature() {
    // Arrange
    let source = format!(
        "{ORG}[[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\n\
         limit_tool_calls = 100\n"
    );

    // Act
    let error = Seed::parse(&source).expect_err("must fail without mcp feature");

    // Assert
    assert!(
        matches!(error, SeedError::Invalid { .. }),
        "expected SeedError::Invalid, got {error:?}"
    );
    assert!(error.to_string().contains("--features mcp"), "{error}");
}

#[test]
fn two_budgets_for_one_target_period_and_start_are_refused_naming_both() {
    // Arrange: a version replaces every measure of the one before it, so
    // these two would leave only the token cap.
    let budget = |limit: &str, start: &str| {
        format!(
            "[[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\n{limit}\n{start}"
        )
    };
    let source = format!(
        "{ORG}{}{}",
        budget("limit_usd = \"100.00\"", ""),
        budget("limit_tokens = 500", "")
    );

    // Act
    let message = problem(&source);

    // Assert
    assert_eq!(
        message,
        "invalid seed file: budgets[1] (acme org daily): has the same org, target, period \
         and effective_from as budgets[0] (acme org daily); a later budget replaces every \
         limit of the earlier one, so put both limits in one entry"
    );
}

#[test]
fn budgets_for_one_target_differ_by_period_scope_or_start() {
    // Arrange: each pair differs in exactly one of the key's parts.
    let budget =
        |fields: &str| format!("[[budgets]]\norg = \"acme\"\nlimit_usd = \"1\"\n{fields}\n");
    let cases = [
        (
            "scope = \"org\"\nperiod = \"daily\"",
            "scope = \"org\"\nperiod = \"weekly\"",
        ),
        (
            "scope = \"team\"\nteam = \"payments\"\nperiod = \"daily\"",
            "scope = \"team_default_member\"\nteam = \"payments\"\nperiod = \"daily\"",
        ),
        (
            "scope = \"org\"\nperiod = \"daily\"",
            "scope = \"org\"\nperiod = \"daily\"\neffective_from = 2026-01-01T00:00:00Z",
        ),
        (
            "scope = \"org\"\nperiod = \"daily\"\neffective_from = 2026-01-01T00:00:00Z",
            "scope = \"org\"\nperiod = \"daily\"\neffective_from = 2026-02-01T00:00:00Z",
        ),
    ];

    for (first, second) in cases {
        // Act
        let parsed = Seed::parse(&format!("{ORG}{}{}", budget(first), budget(second)));

        // Assert
        assert!(parsed.is_ok(), "{first} / {second}: {parsed:?}");
    }
}
