//! Unit tests for seed validation: every refusal names its entry.

use super::*;

const ORG: &str = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
                   [[teams]]\norg = \"acme\"\nslug = \"payments\"\nname = \"Payments\"\n";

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
            "a team budget needs a team and no developer",
        ),
        (
            budget("scope = \"team_default_developer\"\nteam = \"payments\"\ndeveloper = \"a\"\n"),
            "a team_default_developer budget needs a team and no developer",
        ),
        (
            budget("scope = \"developer\"\nteam = \"payments\"\n"),
            "a developer budget needs a team and a developer",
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
            "[[keys]]\norg = \"acme\"\nteam = \"payments\"\ndeveloper = \"alice\"\n\
             label = \"{}\"\nkey_sha256 = \"{hash}\"\n",
            hash.len()
        )
    };
    let membership = "[[developers]]\norg = \"acme\"\nslug = \"alice\"\ndisplay_name = \"A\"\n\
                      [[memberships]]\norg = \"acme\"\nteam = \"payments\"\ndeveloper = \"alice\"\n";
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
