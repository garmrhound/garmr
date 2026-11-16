//! `[database] allow_insecure_tls`: a database URL that reaches a non-local
//! server needs `sslmode=verify-full`, or the file's opt-out.

use crate::config::{
    ALLOW_EPHEMERAL_ENV, ANTHROPIC_API_KEY_ENV, Config, ConfigError, DATABASE_URL_ENV,
    tests::{TempFile, config_toml},
};

/// What the load says, word for word: static text, never a part of the URL.
const REFUSAL: &str = "invalid config: DATABASE_URL reaches a non-local server without verified \
     TLS: use sslmode=verify-full, or set [database] allow_insecure_tls = true";
const UNREADABLE: &str = "invalid config: DATABASE_URL is not a valid Postgres connection URL";
const OPT_OUT: &str = "[database]\nallow_insecure_tls = true\n";

/// A URL with a recognisable user, password, host, port and database name,
/// none of which may ever appear in a message.
const RECOGNISABLE_URL: &str = "postgres://svc-recognisable:p4ss-recognisable@pg.recognisable-host.example:6543/ledger-recognisable?sslmode=require";
const URL_PARTS: [&str; 5] = [
    "svc-recognisable",
    "p4ss-recognisable",
    "recognisable-host",
    "6543",
    "ledger-recognisable",
];

/// A local server, or a remote one whose certificate is verified.
const FINE: &[&str] = &[
    "postgres://u:p@127.0.0.1/garmr",
    "postgres://u:p@localhost:5432/garmr",
    "postgres://u:p@LOCALHOST/garmr",
    "postgres://u:p@[::1]/garmr",
    "postgres://u:p@%2Fvar%2Frun%2Fpostgresql/garmr",
    // `host` after a socket authority wins, and sqlx connects through the socket.
    "postgres://u:p@db.internal/garmr?host=/var/run/postgresql",
    // The Cloud SQL Auth Proxy case: the proxy encrypts the rest of the way.
    "postgres://u@127.0.0.1:6432/garmr?sslmode=disable",
    "postgres://u:p@db.internal/garmr?sslmode=verify-full",
    // The value is case-insensitive, and the last `sslmode` wins.
    "postgres://u:p@db.internal/garmr?sslmode=VERIFY-FULL",
    "postgres://u:p@db.internal/garmr?sslmode=disable&sslmode=verify-full",
    "postgres://u:p@[::1]/garmr?sslmode=prefer",
];

/// A non-local server without a verified certificate. The first has no
/// `sslmode` at all (libpq's default, `prefer`, applies, as does `PGSSLMODE`
/// when exported); the tests that don't need that use [`REMOTE_PREFER`].
const UNVERIFIED: &[&str] = &[
    "postgres://u:p@db.internal/garmr",
    "postgres://u:p@db.internal/garmr?sslmode=prefer",
    "postgres://u:p@db.internal/garmr?sslmode=allow",
    "postgres://u:p@db.internal/garmr?sslmode=require",
    "postgres://u:p@db.internal/garmr?sslmode=disable",
    "postgres://u:p@10.0.0.5/garmr?sslmode=disable",
    // `verify-ca` checks the chain against the public roots as well as
    // `sslrootcert`, and no hostname, so anyone with any public certificate
    // passes: not verified.
    "postgres://u:p@db.internal/garmr?sslmode=verify-ca",
    "postgres://u:p@db.internal/garmr?sslmode=verify-ca&sslrootcert=/etc/garmr/ca.pem",
    // The last `sslmode` wins, and the key is case-sensitive: `SSLMODE` is
    // an unknown parameter and the default applies.
    "postgres://u:p@db.internal/garmr?sslmode=verify-full&sslmode=disable",
    "postgres://u:p@db.internal/garmr?SSLMODE=verify-full",
    // `host` and `hostaddr` replace the authority's host.
    "postgres://u:p@localhost/garmr?host=db.internal",
    "postgres://u:p@localhost/garmr?hostaddr=10.0.0.5",
    "postgres://u:p@127.0.0.1/garmr?hostaddr=10.0.0.5&sslmode=prefer",
    // Spellings of loopback that aren't one (to the parser), or aren't one host.
    "postgres://u:p@[::ffff:127.0.0.1]/garmr",
    "postgres://u:p@127.1/garmr",
    "postgres://u:p@localhost./garmr",
    "postgres://u:p@0.0.0.0/garmr",
    "postgres://u:p@%6cocalhost/garmr",
    "postgres://u:p@localhost,db.internal/garmr",
    RECOGNISABLE_URL,
];

/// A remote server, `sslmode` spelled out so the verdict doesn't depend on
/// the process's `PGSSLMODE`.
const REMOTE_PREFER: &str = "postgres://u:p@db.internal/garmr?sslmode=prefer";

/// Strings sqlx can't read as a Postgres URL. Refused whatever the file says:
/// the rule can't tell where they would connect, and neither can connecting.
const UNREADABLE_URLS: &[&str] = &[
    "not a url",
    // A typo for `verify-full`.
    "postgres://u:p@db.internal/garmr?sslmode=verify_full",
    "postgres://u:p@db.internal/garmr?sslmode=verify-full&port=abc",
    "postgres://u:p@db.internal/garmr?hostaddr=not-an-ip",
    "postgres://u:p@/garmr",
    "postgres://svc-recognisable:p4ss-recognisable@pg.recognisable-host.example:99999999/ledger-recognisable",
];

/// The Anthropic key and `url` as the database.
fn env_for(url: &'static str) -> impl Fn(&str) -> Option<String> {
    move |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some(url.to_string()),
        _ => None,
    }
}

fn refusal(result: Result<Config, ConfigError>) -> String {
    match result {
        Err(error @ ConfigError::Invalid(_)) => error.to_string(),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn a_local_or_verified_server_needs_no_opt_out() {
    for &url in FINE {
        // Act
        let config = Config::parse(&config_toml(""), env_for(url)).unwrap();

        // Assert
        let database = config.database().expect("durable");
        assert!(!database.allow_insecure_tls, "{url}");
        assert!(!database.is_cleartext_remote(), "{url}");
    }
}

#[test]
fn the_opt_out_changes_nothing_for_a_local_or_verified_server() {
    for &url in FINE {
        // Act
        let config = Config::parse(&config_toml(OPT_OUT), env_for(url)).unwrap();

        // Assert: nothing to warn about, so nothing is warned about.
        let database = config.database().expect("durable");
        assert!(database.allow_insecure_tls, "{url}");
        assert!(!database.is_cleartext_remote(), "{url}");
    }
}

#[test]
fn a_remote_server_without_verified_tls_is_refused_with_static_text() {
    for &url in UNVERIFIED {
        // Act
        let message = refusal(Config::parse(&config_toml(""), env_for(url)));

        // Assert
        assert_eq!(message, REFUSAL, "{url}");
    }
}

#[test]
fn the_opt_out_set_to_false_still_refuses() {
    // Arrange
    let source = config_toml("[database]\nallow_insecure_tls = false\n");

    // Act
    let message = refusal(Config::parse(&source, env_for(REMOTE_PREFER)));

    // Assert
    assert_eq!(message, REFUSAL);
}

#[test]
fn the_opt_out_lets_a_remote_server_without_verified_tls_start() {
    for &url in UNVERIFIED {
        // Act
        let config = Config::parse(&config_toml(OPT_OUT), env_for(url)).unwrap();

        // Assert: it stays flagged, so startup warns once.
        let database = config.database().expect("durable");
        assert!(database.allow_insecure_tls, "{url}");
        assert!(database.is_cleartext_remote(), "{url}");
    }
}

#[test]
fn a_url_sqlx_cannot_read_is_refused_with_static_text_opt_out_or_not() {
    for &url in UNREADABLE_URLS {
        for extra in ["", OPT_OUT] {
            // Act
            let result = Config::parse(&config_toml(extra), env_for(url));

            // Assert
            let shown = format!("{result:?}");
            assert_eq!(refusal(result), UNREADABLE, "{url} {extra:?}");
            for part in URL_PARTS {
                assert!(!shown.contains(part), "{part} in {shown}");
            }
        }
    }
}

#[test]
fn the_refusal_never_holds_any_part_of_the_url() {
    // Act
    let result = Config::parse(&config_toml(""), env_for(RECOGNISABLE_URL));

    // Assert: in the message, its debug form and every source in the chain.
    let error = result.unwrap_err();
    let shown = [
        format!("{error}"),
        format!("{error:?}"),
        format!("{error:#}"),
    ];
    for text in &shown {
        for part in URL_PARTS {
            assert!(!text.contains(part), "{part} in {text}");
        }
    }
    assert_eq!(shown[0], REFUSAL);
}

#[test]
fn a_database_url_alone_with_no_file_is_refused_too() {
    // Arrange: durable mode also starts from DATABASE_URL with no file.
    let env = env_for(REMOTE_PREFER);

    // Act
    let message = refusal(Config::load_from(None, env));

    // Assert: the way out is a file, which the message names.
    assert_eq!(message, REFUSAL);
}

#[test]
fn a_database_url_from_its_file_follows_the_same_rule() {
    // Arrange
    let url = TempFile::with("tls-db-url", format!("{REMOTE_PREFER}\n").as_bytes());
    let path = url.path();
    let env = move |name: &str| match name {
        "DATABASE_URL_FILE" => Some(path.clone()),
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        _ => None,
    };

    // Act
    let refused = Config::parse(&config_toml(""), &env);
    let allowed = Config::parse(&config_toml(OPT_OUT), &env);

    // Assert
    assert_eq!(refusal(refused), REFUSAL);
    assert!(allowed.is_ok(), "{allowed:?}");
}

#[test]
fn the_opt_out_without_a_database_url_is_refused() {
    // Arrange: the ephemeral opt-in is set, so only `[database]` is wrong.
    let env = |name: &str| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        ALLOW_EPHEMERAL_ENV => Some("1".to_string()),
        _ => None,
    };

    // Act
    let message = refusal(Config::parse(&config_toml(OPT_OUT), env));

    // Assert
    assert!(message.contains(DATABASE_URL_ENV), "{message}");
    assert!(message.contains("[database]"), "{message}");
}

#[test]
fn the_opt_out_must_be_a_boolean() {
    // Arrange
    let source = config_toml("[database]\nallow_insecure_tls = \"yes\"\n");

    // Act
    let result = Config::parse(&source, env_for(REMOTE_PREFER));

    // Assert
    assert!(
        matches!(result, Err(ConfigError::Parse { .. })),
        "{result:?}"
    );
}
