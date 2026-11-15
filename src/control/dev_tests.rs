use std::collections::HashMap;

use time::OffsetDateTime;

use super::*;
use crate::{budget::BudgetScope, pricing::Catalog};

/// A key in `garmr keygen`'s shape.
const PINNED: &str = "sk-garmr-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    move |name| vars.get(name).cloned()
}

fn dev(vars: &[(&str, &str)]) -> DevSettings {
    match EphemeralSource::from_env(env(vars)).expect("valid") {
        EphemeralSource::Dev(settings) => settings,
        EphemeralSource::Seed(_) => panic!("expected the dev identity"),
    }
}

fn refused(vars: &[(&str, &str)]) -> String {
    EphemeralSource::from_env(env(vars))
        .expect_err("must be refused")
        .to_string()
}

fn catalogs() -> Catalogs {
    Catalogs::new([Arc::new(Catalog::built_in().expect("catalog"))])
}

#[test]
fn without_settings_a_key_is_generated_and_the_cap_is_five_dollars() {
    // Act
    let settings = dev(&[]);

    // Assert
    assert!(settings.key.is_none());
    assert_eq!(settings.daily_limit, Micros::new(5_000_000));
    assert_eq!(DEFAULT_DEV_DAILY, Micros::new(5_000_000));
}

#[test]
fn a_pinned_key_and_cap_are_read_exactly() {
    // Act
    let settings = dev(&[(DEV_KEY_ENV, PINNED), (DEV_DAILY_USD_ENV, "12.345678")]);

    // Assert
    assert_eq!(settings.key.as_ref().map(Secret::expose), Some(PINNED));
    assert_eq!(settings.daily_limit, Micros::new(12_345_678));
}

#[test]
fn a_pinned_key_can_come_from_a_file() {
    // Arrange
    let dir = std::env::temp_dir().join(format!("garmr-dev-key-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("key");
    std::fs::write(&path, format!("{PINNED}\n")).unwrap();
    let file_var = format!("{DEV_KEY_ENV}_FILE");

    // Act
    let settings = dev(&[(&file_var, path.to_str().unwrap())]);

    // Assert
    assert_eq!(settings.key.as_ref().map(Secret::expose), Some(PINNED));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_key_not_shaped_like_a_generated_one_is_refused_without_echoing_it() {
    let cases = [
        "sk-garmr-short",
        "not-a-garmr-key-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd",
        "sk-garmr-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg",
        "sk-garmr-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0",
    ];
    for key in cases {
        // Act
        let message = refused(&[(DEV_KEY_ENV, key)]);

        // Assert
        assert!(message.contains(DEV_KEY_ENV), "{message}");
        assert!(!message.contains(key), "{message}");
    }
}

#[test]
fn a_bad_daily_cap_is_refused_without_echoing_it() {
    for cap in ["", "five", "-1", "5.1234567", "1e3", "1000000001", " 7"] {
        // Act
        let message = refused(&[(DEV_DAILY_USD_ENV, cap)]);

        // Assert
        assert!(message.contains(DEV_DAILY_USD_ENV), "{cap:?}: {message}");
        if !cap.trim().is_empty() {
            assert!(!message.contains(cap.trim()), "{cap:?}: {message}");
        }
    }
}

#[test]
fn a_zero_cap_is_allowed_and_blocks_everything() {
    // Act
    let settings = dev(&[(DEV_DAILY_USD_ENV, "0")]);

    // Assert
    assert_eq!(settings.daily_limit, Micros::ZERO);
}

#[test]
fn a_seed_file_needs_the_ephemeral_opt_in() {
    // Act
    let message = refused(&[(SEED_FILE_ENV, "seed.toml")]);

    // Assert
    assert!(message.contains(ALLOW_EPHEMERAL_ENV), "{message}");
    assert!(
        message.contains("seed_file"),
        "points at durable mode: {message}"
    );
}

#[test]
fn a_seed_file_with_the_opt_in_replaces_the_dev_identity() {
    // Act
    let source = EphemeralSource::from_env(env(&[
        (SEED_FILE_ENV, "config/seed.toml"),
        (ALLOW_EPHEMERAL_ENV, "1"),
    ]))
    .expect("valid");

    // Assert
    assert!(
        matches!(source, EphemeralSource::Seed(path) if path == std::path::Path::new("config/seed.toml"))
    );
}

#[test]
fn a_seed_file_alongside_the_dev_settings_is_refused() {
    for (name, value) in [(DEV_KEY_ENV, PINNED), (DEV_DAILY_USD_ENV, "5")] {
        // Act
        let message = refused(&[
            (SEED_FILE_ENV, "seed.toml"),
            (ALLOW_EPHEMERAL_ENV, "1"),
            (name, value),
        ]);

        // Assert
        assert!(message.contains(DEV_KEY_ENV), "{message}");
        assert!(!message.contains(PINNED), "{message}");
    }
}

#[test]
fn an_empty_seed_path_is_refused() {
    // Act
    let message = refused(&[(SEED_FILE_ENV, " "), (ALLOW_EPHEMERAL_ENV, "1")]);

    // Assert
    assert!(message.contains(SEED_FILE_ENV), "{message}");
}

#[test]
fn ephemeral_only_variables_are_refused_in_durable_mode() {
    // Arrange
    let none = refuse_in_durable_mode(env(&[]));

    for name in [
        SEED_FILE_ENV,
        DEV_KEY_ENV,
        DEV_DAILY_USD_ENV,
        ALLOW_EPHEMERAL_ENV,
    ] {
        // Act
        let message = refuse_in_durable_mode(env(&[(name, PINNED)]))
            .expect_err("refused")
            .to_string();

        // Assert
        assert!(message.contains(name), "{message}");
        assert!(!message.contains(PINNED), "{message}");
    }
    assert!(none.is_ok());
}

#[test]
fn a_pinned_key_is_kept_and_never_announced() {
    // Act
    let key = DevKey::resolve(Some(Secret::new(PINNED))).expect("resolved");

    // Assert
    assert!(!key.is_generated());
    assert_eq!(key.sha256(), hash_key(PINNED));
    assert_eq!(key.notice(DEFAULT_DEV_DAILY), None);
    assert!(!format!("{key:?}").contains(PINNED));
}

#[test]
fn a_generated_key_is_new_each_time_and_its_notice_shows_it_once() {
    // Act
    let first = DevKey::resolve(None).expect("generated");
    let second = DevKey::resolve(None).expect("generated");
    let notice = first.notice(Micros::new(5_000_000)).expect("a notice");

    // Assert
    assert!(first.is_generated());
    assert_ne!(first.sha256(), second.sha256());
    let DevKey::Generated(generated) = &first else {
        panic!("generated");
    };
    assert_eq!(notice.matches(generated.key()).count(), 1, "{notice}");
    assert!(notice.contains("$5"), "{notice}");
    assert!(notice.contains(DEV_KEY_ENV), "says how to pin it: {notice}");
    assert!(!format!("{first:?}").contains(generated.key()));
}

#[test]
fn the_dev_snapshot_knows_only_the_dev_key() {
    // Arrange
    let hash = hash_key(PINNED);

    // Act
    let snapshot = dev_snapshot(hash, DEFAULT_DEV_DAILY, &catalogs());

    // Assert
    let now = OffsetDateTime::now_utc();
    let identity = snapshot.lookup(&hash, now).expect("the dev key works");
    assert_eq!(*identity, dev_identity());
    assert_eq!(identity.developer, DEV_SLUG);
    assert_eq!(snapshot.key_count(), 1);
    assert_eq!(snapshot.lookup(&hash_key("sk-garmr-other"), now), None);
}

#[test]
fn the_dev_member_has_a_strict_daily_cap_and_every_provider_priced() {
    // Arrange
    let identity = dev_identity();

    // Act
    let snapshot = dev_snapshot(hash_key(PINNED), Micros::new(1_250_000), &catalogs());

    // Assert
    let rules = snapshot
        .rules(identity.org_id)
        .expect("the dev org has rules");
    let at = UtcDateTime::now();
    let limits = rules.limits(&identity, at);
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].scope, BudgetScope::Developer);
    assert_eq!(limits[0].period, Period::Daily);
    assert_eq!(limits[0].micros, Some(Micros::new(1_250_000)));
    assert_eq!(limits[0].tokens, None);
    assert_eq!(
        rules.policies(identity.team_id, at).enforcement,
        Enforcement::Strict
    );
    assert!(rules.prices.get(crate::provider::ANTHROPIC).is_some());
}
