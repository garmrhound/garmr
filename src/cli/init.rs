//! `garmr init`: writes a commented starter config. It uses `[[providers]]`
//! only (never the older `[upstream]`), holds no secret, and never
//! overwrites a file: the file is created exclusively, so an existing file
//! or link at the path is left as it was.

use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

/// The starter config. `tests/it/init_check.rs` and the tests below keep it
/// valid.
pub const STARTER_CONFIG: &str = include_str!("starter.toml");

/// Why the starter config was not written.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("{} already exists: garmr init never overwrites a file", path.display())]
    Exists { path: PathBuf },
    #[error("cannot write {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Creates `path` holding [`STARTER_CONFIG`].
///
/// # Errors
/// Something is already at `path` ([`InitError::Exists`]), or it can't be
/// created or written. A file left half-written is removed.
pub fn write_starter(path: &Path) -> Result<(), InitError> {
    let io = |source| InitError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| match source.kind() {
            std::io::ErrorKind::AlreadyExists => InitError::Exists {
                path: path.to_path_buf(),
            },
            _ => io(source),
        })?;
    file.write_all(STARTER_CONFIG.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|source| {
            // Ours (just created): don't leave a truncated config behind.
            let _ = std::fs::remove_file(path);
            io(source)
        })
}

/// What to do once the file is written.
#[must_use]
pub fn next_steps(path: &Path) -> String {
    let path = path.display();
    format!(
        "wrote {path}\n\nNext, validate it and see the routing table. Export ANTHROPIC_API_KEY \
         first. Set DATABASE_URL for Postgres, or GARMR_ALLOW_EPHEMERAL=1 to keep everything in \
         memory, as here:\n  GARMR_ALLOW_EPHEMERAL=1 garmr check --config {path}\nThen run with \
         it:\n  GARMR_ALLOW_EPHEMERAL=1 GARMR_CONFIG={path} garmr\n"
    )
}

/// `garmr init`: writes the file and says what next (stdout), or why not
/// (stderr, exit 1).
pub fn run(path: &Path) -> ExitCode {
    match write_starter(path) {
        Ok(()) => crate::cli::print_stdout(&next_steps(path)),
        Err(error) => {
            eprintln!("garmr init: {:#}", anyhow::Error::new(error));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::{
        ALLOW_EPHEMERAL_ENV, ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, StoreConfig,
    };

    /// A fresh path in the temp directory that nothing else uses.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("garmr-init-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir.join(name)
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn writes_the_starter_config_to_a_new_file() {
        // Arrange
        let path = scratch("garmr.toml");

        // Act
        write_starter(&path).unwrap();

        // Assert
        assert_eq!(std::fs::read_to_string(&path).unwrap(), STARTER_CONFIG);
    }

    #[test]
    fn never_overwrites_an_existing_file() {
        // Arrange
        let path = scratch("garmr.toml");
        std::fs::write(&path, "mine").unwrap();

        // Act
        let error = write_starter(&path).unwrap_err();

        // Assert
        assert!(matches!(error, InitError::Exists { .. }), "{error:?}");
        assert!(error.to_string().contains("never overwrites"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
    }

    #[cfg(unix)]
    #[test]
    fn never_follows_a_link_at_the_path() {
        // Arrange
        let path = scratch("garmr.toml");
        let target = path.with_file_name("elsewhere.toml");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        // Act
        let error = write_starter(&path).unwrap_err();

        // Assert
        assert!(matches!(error, InitError::Exists { .. }), "{error:?}");
        assert!(!target.exists());
    }

    #[test]
    fn a_missing_directory_is_an_io_error_naming_the_path() {
        // Arrange
        let path = scratch("garmr.toml").with_file_name("no-such-dir/garmr.toml");

        // Act
        let error = write_starter(&path).unwrap_err();

        // Assert
        assert!(matches!(error, InitError::Io { .. }), "{error:?}");
        assert!(error.to_string().contains("no-such-dir"), "{error}");
    }

    #[test]
    fn the_starter_runs_durable_with_a_database_url() {
        // Act
        let config = Config::parse(
            STARTER_CONFIG,
            env(&[
                (ANTHROPIC_API_KEY_ENV, "sk-ant-test"),
                (DATABASE_URL_ENV, "postgres://garmr@localhost/garmr"),
            ]),
        )
        .unwrap();

        // Assert
        assert!(matches!(config.store, StoreConfig::Durable(_)));
        assert!(config.upstream.is_some(), "the anthropic entry");
        assert!(config.providers.is_empty());
        assert!(config.admin.is_none() && config.metrics.is_none());
        assert_eq!(config.listen_addr.to_string(), "127.0.0.1:8080");
    }

    #[test]
    fn the_starter_runs_in_memory_only_when_allowed() {
        // Arrange
        let key = (ANTHROPIC_API_KEY_ENV, "sk-ant-test");

        // Act
        let refused = Config::parse(STARTER_CONFIG, env(&[key]));
        let allowed = Config::parse(STARTER_CONFIG, env(&[key, (ALLOW_EPHEMERAL_ENV, "1")]));

        // Assert
        assert!(refused.is_err());
        assert!(matches!(allowed.unwrap().store, StoreConfig::Ephemeral));
    }

    #[test]
    fn the_starter_names_its_key_and_holds_no_secret_or_older_table() {
        // Assert
        assert!(STARTER_CONFIG.contains("api_key_env = \"ANTHROPIC_API_KEY\""));
        assert!(!STARTER_CONFIG.contains("[upstream]"));
        for word in ["sk-", "postgres://", "password"] {
            assert!(!STARTER_CONFIG.contains(word), "{word}");
        }
    }

    #[test]
    fn the_starter_uses_no_renamed_name() {
        // Assert: a new config must not start out with a deprecation notice.
        for old in [
            "per_developer",
            "on_unknown_model",
            "charge_reservation",
            "developer",
        ] {
            assert!(!STARTER_CONFIG.contains(old), "{old}");
        }
    }

    #[test]
    fn the_starter_parses_with_no_deprecation_notice() {
        // Act
        let config = Config::parse(
            STARTER_CONFIG,
            env(&[
                (ANTHROPIC_API_KEY_ENV, "sk-ant-test"),
                (DATABASE_URL_ENV, "postgres://garmr@localhost/garmr"),
            ]),
        )
        .unwrap();

        // Assert
        assert!(config.deprecations.is_empty(), "{:?}", config.deprecations);
    }

    #[test]
    fn next_steps_name_the_path_written() {
        // Act
        let text = next_steps(Path::new("conf/garmr.toml"));

        // Assert
        assert!(
            text.contains("garmr check --config conf/garmr.toml"),
            "{text}"
        );
        assert!(
            text.contains("GARMR_CONFIG=conf/garmr.toml garmr"),
            "{text}"
        );
    }

    #[test]
    fn next_steps_check_line_runs_without_a_database() {
        // Act
        let text = next_steps(Path::new("garmr.toml"));

        // Assert: a config file with no DATABASE_URL needs the opt-in,
        // on the check line as well as the run line.
        assert!(
            text.contains("\n  GARMR_ALLOW_EPHEMERAL=1 garmr check --config garmr.toml\n"),
            "{text}"
        );
        assert!(
            text.contains("\n  GARMR_ALLOW_EPHEMERAL=1 GARMR_CONFIG=garmr.toml garmr\n"),
            "{text}"
        );
        assert!(text.contains("DATABASE_URL"), "{text}");
        assert!(text.contains("ANTHROPIC_API_KEY"), "{text}");
    }
}
