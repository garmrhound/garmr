//! The seed file: `[[developers]]`, `developer`, the old scopes,
//! `on_unknown_model` and `charge_reservation` are read with a notice each;
//! a file that spells one name both ways is refused; the schema keeps its
//! own words.
//!
//! The typed entries of an old-names and a new-names seed are compared in
//! the unit tests (their fields are private); here the two are compared by
//! what they do.

use std::{
    net::TcpListener,
    process::{Command, Output},
};

use garmr::{
    admin::seed::{Seed, SeedError},
    alias::{
        HOLD_ESTIMATE, MEMBER_KEY, MEMBERS_TABLE, ON_UNPRICED_MODEL, Rename, SCOPE_MEMBER,
        SCOPE_TEAM_DEFAULT_MEMBER,
    },
    config::ALLOW_EPHEMERAL_ENV,
    control::ControlSnapshot,
    identity::hash_key,
    keygen::{GeneratedKey, keygen_output},
    pricing::{Catalog, Catalogs},
};
use sqlx::PgPool;
use time::{OffsetDateTime, UtcDateTime, macros::utc_datetime};

use super::{common::coverage, logged_notices, old_name_in, temp_file};

const KEY: &str = "sk-garmr-alias-seed-key";
const NOW: UtcDateTime = utc_datetime!(2026-11-16 12:00);
/// Display names and labels the refusals must never repeat.
const SECRET_NAME: &str = "Zq-secret-display-name";

/// The spellings a seed can use for the renamed names.
struct Names {
    members_table: &'static str,
    member: &'static str,
    team_default: &'static str,
    member_scope: &'static str,
    unpriced: &'static str,
    hold: &'static str,
}

const NEW: Names = Names {
    members_table: "members",
    member: "member",
    team_default: "team_default_member",
    member_scope: "member",
    unpriced: "on_unpriced_model",
    hold: "hold_estimate",
};

const OLD: Names = Names {
    members_table: "developers",
    member: "developer",
    team_default: "team_default_developer",
    member_scope: "developer",
    unpriced: "on_unknown_model",
    hold: "charge_reservation",
};

const DIRECTORY: &str = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
     [[teams]]\norg = \"acme\"\nslug = \"payments\"\nname = \"Payments\"\n";

/// A seed that uses every renamed name, once, spelled as `names`.
fn seed_text(names: &Names) -> String {
    format!(
        r#"{DIRECTORY}
[[{members}]]
org = "acme"
slug = "alice"
display_name = "{SECRET_NAME}"

[[memberships]]
org = "acme"
team = "payments"
{member} = "alice"

[[keys]]
org = "acme"
team = "payments"
{member} = "alice"
label = "laptop"
key_sha256 = "{hash}"

[[budgets]]
org = "acme"
scope = "{team_default}"
team = "payments"
period = "daily"
limit_usd = "50"

[[budgets]]
org = "acme"
scope = "{member_scope}"
team = "payments"
{member} = "alice"
period = "daily"
limit_usd = "100"

[[policies]]
org = "acme"
{unpriced} = "{hold}"
"#,
        members = names.members_table,
        member = names.member,
        team_default = names.team_default,
        member_scope = names.member_scope,
        unpriced = names.unpriced,
        hold = names.hold,
        hash = hex::encode(hash_key(KEY)),
    )
}

/// One member `a`, in the new words, for the cases below to build on.
const MEMBER_A: &str = "[[members]]\norg = \"acme\"\nslug = \"a\"\ndisplay_name = \"A\"\n";
/// Membership of `a` in `payments`, in the new words.
const MEMBERSHIP_A: &str = "[[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"a\"\n";

fn renames(seed: &Seed) -> Vec<Rename> {
    seed.deprecations()
        .iter()
        .map(|notice| notice.rename())
        .collect()
}

fn parse(text: &str) -> Seed {
    Seed::parse(text).unwrap_or_else(|error| panic!("{error}\n{text}"))
}

/// What a snapshot of `seed` does for the seeded key: who it is, the limits
/// and the policies in force. Ids are fresh per snapshot, so they are left out.
fn behaviour(seed: &Seed) -> String {
    let catalog = Catalog::built_in().expect("catalog");
    let snapshot: ControlSnapshot = seed
        .snapshot(&Catalogs::new([std::sync::Arc::new(catalog)]), NOW)
        .expect("snapshot");
    let identity = snapshot
        .lookup(&hash_key(KEY), OffsetDateTime::from(NOW))
        .expect("the seeded key");
    let rules = snapshot.rules(identity.org_id).expect("the org's rules");
    format!(
        "{}/{}/{} {} keys={} {:?} {:?}",
        identity.org,
        identity.team,
        identity.developer,
        identity.key_label,
        snapshot.key_count(),
        rules.limits(&identity, NOW),
        rules.policies(identity.team_id, NOW),
    )
}

#[test]
fn a_seed_in_the_old_names_does_what_the_same_seed_in_the_new_names_does() {
    // Arrange
    let old = parse(&seed_text(&OLD));
    let new = parse(&seed_text(&NEW));

    // Act
    let (from_old, from_new) = (behaviour(&old), behaviour(&new));

    // Assert
    assert_eq!(from_old, from_new);
    assert!(
        from_new.contains("acme/payments/alice laptop keys=1"),
        "{from_new}"
    );
    assert!(from_new.contains("scope: Developer"), "{from_new}");
}

#[test]
fn a_seed_in_the_new_names_gives_no_notice_and_the_old_names_give_six() {
    // Act
    let new = parse(&seed_text(&NEW));
    let old = parse(&seed_text(&OLD));

    // Assert
    assert_eq!(new.deprecations(), []);
    assert_eq!(
        renames(&old),
        [
            MEMBERS_TABLE,
            MEMBER_KEY,
            SCOPE_TEAM_DEFAULT_MEMBER,
            SCOPE_MEMBER,
            ON_UNPRICED_MODEL,
            HOLD_ESTIMATE,
        ]
    );
}

#[test]
fn each_old_name_alone_is_accepted_with_exactly_its_one_notice() {
    // Arrange: each source uses one old spelling and the new words elsewhere,
    // except where a member's name has to match its membership's.
    let budget = |fields: &str| {
        format!(
            "[[budgets]]\norg = \"acme\"\nteam = \"payments\"\nperiod = \"daily\"\n\
             limit_usd = \"1\"\n{fields}"
        )
    };
    let old_membership =
        "[[memberships]]\norg = \"acme\"\nteam = \"payments\"\ndeveloper = \"a\"\n";
    let key = |member: &str| {
        format!(
            "[[keys]]\norg = \"acme\"\nteam = \"payments\"\n{member} = \"a\"\nlabel = \"k\"\n\
             key_sha256 = \"{}\"\n",
            hex::encode(hash_key(KEY))
        )
    };
    let cases = [
        (
            "[[developers]]\norg = \"acme\"\nslug = \"a\"\ndisplay_name = \"A\"\n".to_owned(),
            MEMBERS_TABLE,
        ),
        (format!("{MEMBER_A}{old_membership}"), MEMBER_KEY),
        (
            format!("{MEMBER_A}{old_membership}{}", key("developer")),
            MEMBER_KEY,
        ),
        (
            format!(
                "{MEMBER_A}{old_membership}{}",
                budget("scope = \"member\"\ndeveloper = \"a\"\n")
            ),
            MEMBER_KEY,
        ),
        (
            format!(
                "{MEMBER_A}{MEMBERSHIP_A}{}",
                budget("scope = \"developer\"\nmember = \"a\"\n")
            ),
            SCOPE_MEMBER,
        ),
        (
            budget("scope = \"team_default_developer\"\n"),
            SCOPE_TEAM_DEFAULT_MEMBER,
        ),
        (
            "[[policies]]\norg = \"acme\"\non_unknown_model = \"block\"\n".to_owned(),
            ON_UNPRICED_MODEL,
        ),
        (
            "[[policies]]\norg = \"acme\"\non_unpriced_model = \"charge_reservation\"\n".to_owned(),
            HOLD_ESTIMATE,
        ),
    ];

    for (body, rename) in cases {
        // Act
        let seed = parse(&format!("{DIRECTORY}{body}"));

        // Assert
        assert_eq!(renames(&seed), [rename], "{body}");
    }
}

#[test]
fn the_old_key_with_the_new_value_is_accepted_with_the_key_notice_only() {
    // Arrange
    let source =
        format!("{DIRECTORY}[[policies]]\norg = \"acme\"\non_unknown_model = \"hold_estimate\"\n");

    // Act
    let seed = parse(&source);

    // Assert
    assert_eq!(renames(&seed), [ON_UNPRICED_MODEL]);
}

#[test]
fn a_half_migrated_file_loads_with_a_notice_for_each_old_name_it_still_uses() {
    // Arrange: the old table with the new key, the new scope with the old
    // policy key and value.
    let source = seed_text(&OLD)
        .replace("developer = ", "member = ")
        .replace("scope = \"developer\"", "scope = \"member\"")
        .replace("team_default_developer", "team_default_member");

    // Act
    let seed = parse(&source);

    // Assert
    assert_eq!(
        renames(&seed),
        [MEMBERS_TABLE, ON_UNPRICED_MODEL, HOLD_ESTIMATE]
    );
}

/// The refusal for `source`, which must be an invalid seed.
fn refusal(source: &str) -> String {
    Seed::parse(source)
        .expect_err("must be refused")
        .to_string()
}

#[test]
fn a_name_spelled_both_ways_is_refused_naming_both_and_no_value_from_the_file() {
    // Arrange: the new-names seed plus one entry that spells one name the
    // old way. Each case is the entry, the rename and the two spellings the
    // refusal must name.
    let extra_key = format!(
        "[[keys]]\norg = \"acme\"\nteam = \"payments\"\ndeveloper = \"alice\"\n\
         label = \"{SECRET_NAME}\"\nkey_sha256 = \"{}\"\n",
        "cd".repeat(32)
    );
    let cases: [(String, Rename, [&str; 2]); 6] = [
        (
            "[[developers]]\norg = \"acme\"\nslug = \"bob\"\ndisplay_name = \"B\"\n".to_owned(),
            MEMBERS_TABLE,
            ["[[members]]", "[[developers]]"],
        ),
        (extra_key, MEMBER_KEY, ["member", "developer"]),
        (
            "[[budgets]]\norg = \"acme\"\nscope = \"developer\"\nteam = \"payments\"\n\
             member = \"alice\"\nperiod = \"weekly\"\nlimit_usd = \"1\"\n"
                .to_owned(),
            SCOPE_MEMBER,
            ["\"member\"", "\"developer\""],
        ),
        (
            "[[budgets]]\norg = \"acme\"\nscope = \"team_default_developer\"\n\
             team = \"payments\"\nperiod = \"weekly\"\nlimit_usd = \"1\"\n"
                .to_owned(),
            SCOPE_TEAM_DEFAULT_MEMBER,
            ["team_default_member", "team_default_developer"],
        ),
        (
            "[[policies]]\norg = \"acme\"\non_unknown_model = \"block\"\n".to_owned(),
            ON_UNPRICED_MODEL,
            ["on_unpriced_model", "on_unknown_model"],
        ),
        (
            "[[policies]]\norg = \"acme\"\non_unpriced_model = \"charge_reservation\"\n".to_owned(),
            HOLD_ESTIMATE,
            ["hold_estimate", "charge_reservation"],
        ),
    ];

    for (entry, rename, spellings) in cases {
        // Act
        let message = refusal(&format!("{}\n{entry}", seed_text(&NEW)));

        // Assert
        assert_eq!(message, format!("invalid seed file: seed: {}", rename.both));
        for spelling in spellings {
            assert!(message.contains(spelling), "{spelling} in {message}");
        }
        assert!(!message.contains("duplicate field"), "{message}");
        assert!(!message.contains(SECRET_NAME), "{message}");
        assert!(!message.contains(&"cd".repeat(32)), "{message}");
    }
}

#[test]
fn a_name_spelled_both_ways_in_one_entry_is_refused_naming_the_entry() {
    // Arrange
    let cases = [
        (
            format!(
                "{DIRECTORY}{MEMBER_A}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\n\
                 member = \"a\"\ndeveloper = \"a\"\n"
            ),
            "memberships[0] (acme/payments/?)",
            MEMBER_KEY,
        ),
        (
            format!(
                "{DIRECTORY}[[policies]]\norg = \"acme\"\non_unpriced_model = \"block\"\n\
                 on_unknown_model = \"block\"\n"
            ),
            "policies[0] (acme)",
            ON_UNPRICED_MODEL,
        ),
    ];

    for (source, entry, rename) in cases {
        // Act
        let message = refusal(&source);

        // Assert
        assert_eq!(
            message,
            format!("invalid seed file: {entry}: {}", rename.both)
        );
    }
}

#[test]
fn a_membership_or_key_with_neither_spelling_needs_a_member() {
    // Arrange
    let cases = [
        format!("{DIRECTORY}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\n"),
        format!(
            "{DIRECTORY}[[keys]]\norg = \"acme\"\nteam = \"payments\"\nlabel = \"k\"\n\
             key_sha256 = \"{}\"\n",
            hex::encode(hash_key(KEY))
        ),
    ];

    for source in cases {
        // Act
        let message = refusal(&source);

        // Assert
        assert!(message.ends_with(": needs a member"), "{message}");
        assert!(!message.contains("missing field"), "{message}");
        assert_eq!(old_name_in(&message), None, "{message}");
    }
}

#[test]
fn no_seed_error_and_no_keygen_output_names_an_old_spelling() {
    // Arrange: the refusals a seed can draw, in the words of the old file as
    // well as the new one. (The refusals for a name spelled both ways name
    // the old spelling on purpose, like a notice, and are checked above.)
    let budget = |fields: &str| {
        format!(
            "{DIRECTORY}[[budgets]]\norg = \"acme\"\nperiod = \"daily\"\nlimit_usd = \"1\"\n{fields}"
        )
    };
    let sources = [
        budget("scope = \"org\"\nmember = \"a\"\n"),
        budget("scope = \"org\"\ndeveloper = \"a\"\n"),
        budget("scope = \"team_default_developer\"\nteam = \"payments\"\ndeveloper = \"a\"\n"),
        budget("scope = \"team_default_member\"\nteam = \"payments\"\nmember = \"a\"\n"),
        budget("scope = \"developer\"\nteam = \"payments\"\n"),
        budget("scope = \"member\"\nteam = \"payments\"\n"),
        budget("scope = \"developer\"\nteam = \"payments\"\ndeveloper = \"a\"\n"),
        budget("scope = \"member\"\nteam = \"payments\"\nmember = \"a\"\n"),
        format!("{DIRECTORY}{MEMBER_A}{MEMBER_A}"),
        format!(
            "{DIRECTORY}[[developers]]\norg = \"acme\"\nslug = \"a\"\ndisplay_name = \"A\"\n[[developers]]\norg = \"acme\"\nslug = \"a\"\ndisplay_name = \"A\"\n"
        ),
        format!(
            "{DIRECTORY}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\ndeveloper = \"ghost\"\n"
        ),
        format!(
            "{DIRECTORY}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"ghost\"\n"
        ),
        format!("{DIRECTORY}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\n"),
        format!(
            "{DIRECTORY}{MEMBER_A}[[keys]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"a\"\nlabel = \"k\"\nkey_sha256 = \"{}\"\n",
            hex::encode(hash_key(KEY))
        ),
    ];

    for source in sources {
        // Act
        let message = refusal(&source);

        // Assert
        assert_eq!(old_name_in(&message), None, "{message}");
    }
    let keygen = keygen_output(&GeneratedKey::generate().expect("key"));
    assert_eq!(old_name_in(&keygen), None, "{keygen}");
}

#[test]
fn a_mistyped_name_is_offered_only_current_spellings() {
    // Arrange
    let cases = [
        format!("{DIRECTORY}[[budgets]]\norg = \"acme\"\nscope = \"memberr\"\n"),
        format!("{DIRECTORY}[[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmembr = \"a\"\n"),
        "[[memberz]]\n".to_owned(),
        format!("{DIRECTORY}[[policies]]\norg = \"acme\"\non_unpriced_model = \"nope\"\n"),
        format!("{DIRECTORY}[[policies]]\norg = \"acme\"\non_unpriced = \"block\"\n"),
    ];

    for source in cases {
        // Act
        let error = Seed::parse(&source).expect_err("must be refused");

        // Assert
        let message = error.to_string();
        assert!(matches!(error, SeedError::Parse { .. }), "{message}");
        assert!(message.contains("expected"), "{message}");
        assert_eq!(old_name_in(&message), None, "{message}");
    }
}

#[test]
fn the_example_seed_uses_no_old_name_and_gives_no_notice() {
    // Arrange
    let example = std::fs::read_to_string("config/seed.example.toml").unwrap();

    // Act
    let seed = parse(&example);

    // Assert
    assert_eq!(seed.deprecations(), []);
    assert_eq!(old_name_in(&example), None);
}

/// The seed's rows as the schema stores them.
async fn stored_rows(pool: &PgPool) -> (Vec<String>, Vec<Option<String>>, Vec<String>) {
    let scopes = sqlx::query_scalar("SELECT scope FROM budgets ORDER BY scope")
        .fetch_all(pool)
        .await
        .unwrap();
    let policies = sqlx::query_scalar("SELECT on_unknown_model FROM policies")
        .fetch_all(pool)
        .await
        .unwrap();
    let members = sqlx::query_scalar("SELECT slug FROM developers")
        .fetch_all(pool)
        .await
        .unwrap();
    (scopes, policies, members)
}

fn stored_by_the_schema() -> (Vec<String>, Vec<Option<String>>, Vec<String>) {
    (
        vec!["developer".to_owned(), "team_default_developer".to_owned()],
        vec![Some("charge_reservation".to_owned())],
        vec!["alice".to_owned()],
    )
}

#[sqlx::test]
async fn a_hold_estimate_policy_lands_as_charge_reservation(pool: PgPool) {
    // Arrange
    let seed = parse(&seed_text(&NEW));

    // Act
    seed.apply(&pool).await.expect("apply");

    // Assert: public words in, the schema's words stored.
    assert_eq!(stored_rows(&pool).await, stored_by_the_schema());
}

#[sqlx::test]
async fn the_old_names_land_as_the_same_stored_rows(pool: PgPool) {
    // Arrange
    let seed = parse(&seed_text(&OLD));

    // Act
    seed.apply(&pool).await.expect("apply");

    // Assert
    assert_eq!(stored_rows(&pool).await, stored_by_the_schema());
}

/// The real binary on `extra` variables, with a taken gateway port, so it
/// stops at the bind with its start-up log written.
fn start_on_a_taken_port(variables: &[(&str, &str)]) -> Output {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap().to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_garmr"));
    command
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .env("GARMR_LISTEN_ADDR", address)
        .envs(variables.iter().copied());
    command.output().unwrap()
}

/// The seeds' notices, as `main` logs them.
const OLD_SEED_NOTICES: [&str; 6] = [
    "[[developers]]",
    "the seed key developer",
    "scope = \"team_default_developer\"",
    "scope = \"developer\"",
    "on_unknown_model",
    "the value charge_reservation",
];

#[test]
fn the_binary_logs_each_notice_of_an_in_memory_seed_once() {
    // Arrange
    let path = temp_file(&seed_text(&OLD));

    // Act
    let output = start_on_a_taken_port(&[
        ("GARMR_SEED_FILE", path.to_str().unwrap()),
        (ALLOW_EPHEMERAL_ENV, "1"),
    ]);

    // Assert
    assert_eq!(logged_notices(&output.stdout), OLD_SEED_NOTICES);
}

#[test]
fn the_binary_logs_no_notice_for_an_in_memory_seed_with_current_names() {
    // Arrange
    let path = temp_file(&seed_text(&NEW));

    // Act
    let output = start_on_a_taken_port(&[
        ("GARMR_SEED_FILE", path.to_str().unwrap()),
        (ALLOW_EPHEMERAL_ENV, "1"),
    ]);

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("seed file loaded into memory"), "{stdout}");
    assert!(logged_notices(&output.stdout).is_empty(), "{stdout}");
    assert!(!stdout.contains("is deprecated"), "{stdout}");
}

/// `DATABASE_URL` with the database replaced by `database`.
fn database_url(database: &str) -> String {
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL (see .cargo/config.toml)");
    let (without_query, query) = match base.split_once('?') {
        Some((url, query)) => (url, format!("?{query}")),
        None => (base.as_str(), String::new()),
    };
    let (server, _) = without_query.rsplit_once('/').expect("URL has a path");
    format!("{server}/{database}{query}")
}

#[sqlx::test]
async fn the_binary_logs_a_durable_seed_s_notices_and_counts_its_members(pool: PgPool) {
    // Arrange
    let seed = temp_file(&seed_text(&OLD));
    let config = temp_file(&format!(
        "[database]\nseed_file = {:?}\n",
        seed.to_str().unwrap()
    ));
    let database = pool.connect_options().get_database().unwrap().to_owned();

    // Act
    let output = start_on_a_taken_port(&[
        ("GARMR_CONFIG", config.to_str().unwrap()),
        ("DATABASE_URL", &database_url(&database)),
    ]);

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(logged_notices(&output.stdout), OLD_SEED_NOTICES, "{stdout}");
    let applied: serde_json::Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|entry| entry["fields"]["message"] == "seed file applied")
        .unwrap_or_else(|| panic!("no 'seed file applied' line in {stdout}"));
    assert_eq!(applied["fields"]["members"], 1, "{applied}");
    assert!(applied["fields"].get("developers").is_none(), "{applied}");
}
