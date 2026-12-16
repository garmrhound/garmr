//! Command-line arguments. Small enough not to need a parsing crate. The
//! commands other than `serve` and `keygen` live in the submodules; `main`
//! only dispatches.

use std::{io::Write, path::PathBuf, process::ExitCode};

pub mod callout;
pub mod check;
pub mod init;
pub mod version;

/// Where `garmr init` writes without `--path`.
pub const DEFAULT_INIT_PATH: &str = "garmr.toml";

/// What the `garmr` binary was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Run the gateway (no arguments, or `serve`).
    Serve,
    /// Write a commented starter config file, never overwriting one.
    Init { path: PathBuf },
    /// Validate the config and secrets, and print the routing table.
    /// `None`: the file `serve` would read.
    Check { config: Option<PathBuf> },
    /// Print the version, build commit, built-in catalogs and MSRV.
    Version,
    /// Print a new gateway key and its config entry.
    Keygen,
    /// Test a callout service against the `garmr-callout/v1` fixture cases.
    CalloutTest {
        url: String,
        secret_env: Option<String>,
    },
    /// Print usage.
    Help,
}

pub const USAGE: &str = "\
garmr: lean LLM gateway with per-member and per-team budgets

Usage:
  garmr, garmr serve         Run the gateway
  garmr init [--path P]      Write a commented starter config to P (default:
                             garmr.toml); never overwrites a file
  garmr check [--config P]   Validate the config and secrets (values never
                             printed) and print the routing table; opens no
                             network connection; exit 1 if invalid. Without
                             --config, reads the file `serve` would
  garmr version              Print the version, build commit, built-in price
                             catalogs and minimum Rust version
  garmr keygen               Print a new gateway key and the config entry for it
  garmr callout test <url> [--secret-env VAR]
                             Test a callout service against the garmr-callout/v1
                             fixture cases (allow/deny schema, unknown fields,
                             oversized body, and with --secret-env signature
                             verification); exit 1 on any failure
  garmr help                 Show this help

Environment:
  GARMR_CONFIG       Config file path (default: config/gateway.toml if present;
                     GATEWAY_CONFIG is the deprecated name)
  GARMR_LISTEN_ADDR  Listen address, replacing server.listen_addr
  PORT               Listen port, replacing only the address's port
  ANTHROPIC_API_KEY  The Anthropic API key; configures the anthropic provider
  OPENAI_API_KEY     With no config file, configures the openai provider
  DATABASE_URL       Postgres for keys, budgets and spend (durable mode); a
                     non-local server needs ?sslmode=verify-full. Unset:
                     ephemeral mode, everything in memory and lost on restart
  GARMR_ADMIN_TOKEN  Bearer token for the admin API (required when [admin] is set)
  RUST_LOG           Log filter (default: info); usage records are always logged

Ephemeral mode (no DATABASE_URL):
  GARMR_ALLOW_EPHEMERAL  1 to run a config file, or a seed file, without a database
  GARMR_DEV_KEY          Pins the dev key (a key from `garmr keygen`); unset, one
                         is generated and printed once to stderr
  GARMR_DEV_DAILY_USD    The dev key's daily cap in dollars (default: 5)
  GARMR_SEED_FILE        A seed file to load into memory instead of the dev key
                         (needs GARMR_ALLOW_EPHEMERAL=1)

Each secret (and GARMR_DEV_KEY) may instead be read from the file that
<NAME>_FILE names.
";

/// Parses the arguments after the program name.
///
/// # Errors
/// Unknown or extra arguments; the message is meant for the user.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Command, String> {
    let args: Vec<String> = args.into_iter().collect();
    let Some((command, rest)) = args.split_first() else {
        return Ok(Command::Serve);
    };
    match command.as_str() {
        "serve" => no_more(rest).map(|()| Command::Serve),
        "init" => Ok(Command::Init {
            path: path_option(rest, "--path")?.unwrap_or_else(|| PathBuf::from(DEFAULT_INIT_PATH)),
        }),
        "check" => Ok(Command::Check {
            config: path_option(rest, "--config")?,
        }),
        "version" | "--version" | "-V" => no_more(rest).map(|()| Command::Version),
        "keygen" => no_more(rest).map(|()| Command::Keygen),
        "callout" => parse_callout(rest),
        "help" | "--help" | "-h" => no_more(rest).map(|()| Command::Help),
        other => Err(format!("unknown command `{other}`")),
    }
}

/// Writes to stdout without panicking if the reader has gone (`| head`).
pub fn print_stdout(text: &str) -> ExitCode {
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Parses `garmr callout test <url> [--secret-env VAR]`.
fn parse_callout(rest: &[String]) -> Result<Command, String> {
    let Some((sub, args)) = rest.split_first() else {
        return Err("`callout` needs a subcommand (expected `test`)".to_owned());
    };
    if sub != "test" {
        return Err(format!(
            "unknown callout subcommand `{sub}` (expected `test`)"
        ));
    }
    let mut url: Option<String> = None;
    let mut secret_env: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--secret-env" {
            if secret_env.is_some() {
                return Err("--secret-env may be given only once".to_owned());
            }
            let Some(var) = args.get(i + 1) else {
                return Err("--secret-env needs an environment variable name".to_owned());
            };
            if var.is_empty() {
                return Err(
                    "--secret-env needs an environment variable name, not an empty one".to_owned(),
                );
            }
            secret_env = Some(var.clone());
            i += 2;
        } else if arg.starts_with('-') {
            return Err("unknown option for `callout test` (expected --secret-env)".to_owned());
        } else if url.is_none() {
            if arg.is_empty() {
                return Err("`callout test` needs a URL, not an empty one".to_owned());
            }
            url = Some(arg.clone());
            i += 1;
        } else {
            return Err("unexpected extra argument for `callout test`".to_owned());
        }
    }
    let Some(url) = url else {
        return Err("`callout test` needs a URL".to_owned());
    };
    Ok(Command::CalloutTest { url, secret_env })
}

/// Refuses anything after a command that takes no options.
fn no_more(rest: &[String]) -> Result<(), String> {
    match rest.first() {
        None => Ok(()),
        Some(extra) => Err(format!("unexpected argument `{extra}`")),
    }
}

/// The value of the one option a command takes (`<name> <path>`), if given.
fn path_option(rest: &[String], name: &str) -> Result<Option<PathBuf>, String> {
    match rest {
        [] => Ok(None),
        [option] if option == name => Err(format!("{name} needs a file path")),
        [option, value] if option == name && value.is_empty() => {
            Err(format!("{name} needs a file path, not an empty one"))
        }
        [option, value] if option == name => Ok(Some(PathBuf::from(value))),
        [option, _, extra, ..] if option == name => Err(format!("unexpected argument `{extra}`")),
        [other, ..] => Err(format!("unknown option `{other}` (expected {name})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn no_arguments_serves() {
        assert_eq!(parse(&[]), Ok(Command::Serve));
    }

    #[test]
    fn keygen_and_help_are_recognised() {
        assert_eq!(parse(&["keygen"]), Ok(Command::Keygen));
        for help in ["help", "--help", "-h"] {
            assert_eq!(parse(&[help]), Ok(Command::Help));
        }
    }

    #[test]
    fn serve_is_an_explicit_alias_for_no_arguments() {
        assert_eq!(parse(&["serve"]), Ok(Command::Serve));
        assert!(parse(&["serve", "extra"]).is_err());
    }

    #[test]
    fn version_is_recognised_with_its_flags() {
        for version in ["version", "--version", "-V"] {
            assert_eq!(parse(&[version]), Ok(Command::Version));
        }
        assert!(parse(&["version", "extra"]).is_err());
    }

    #[test]
    fn init_writes_garmr_toml_unless_given_a_path() {
        assert_eq!(
            parse(&["init"]),
            Ok(Command::Init {
                path: PathBuf::from(DEFAULT_INIT_PATH)
            })
        );
        assert_eq!(
            parse(&["init", "--path", "conf/garmr.toml"]),
            Ok(Command::Init {
                path: PathBuf::from("conf/garmr.toml")
            })
        );
    }

    #[test]
    fn init_refuses_a_missing_empty_or_unknown_option() {
        assert!(parse(&["init", "--path"]).unwrap_err().contains("--path"));
        assert!(
            parse(&["init", "--path", ""])
                .unwrap_err()
                .contains("--path")
        );
        assert!(parse(&["init", "--force"]).unwrap_err().contains("--force"));
        assert!(parse(&["init", "--path", "a", "b"]).is_err());
    }

    #[test]
    fn check_reads_the_config_location_unless_given_one() {
        assert_eq!(parse(&["check"]), Ok(Command::Check { config: None }));
        assert_eq!(
            parse(&["check", "--config", "garmr.toml"]),
            Ok(Command::Check {
                config: Some(PathBuf::from("garmr.toml"))
            })
        );
    }

    #[test]
    fn callout_test_parses_url_and_optional_secret_env() {
        assert_eq!(
            parse(&["callout", "test", "http://127.0.0.1:8080/v1/check"]),
            Ok(Command::CalloutTest {
                url: "http://127.0.0.1:8080/v1/check".to_owned(),
                secret_env: None,
            })
        );
        assert_eq!(
            parse(&[
                "callout",
                "test",
                "http://127.0.0.1:8080/v1/check",
                "--secret-env",
                "CALLOUT_SECRET",
            ]),
            Ok(Command::CalloutTest {
                url: "http://127.0.0.1:8080/v1/check".to_owned(),
                secret_env: Some("CALLOUT_SECRET".to_owned()),
            })
        );
        assert_eq!(
            parse(&[
                "callout",
                "test",
                "--secret-env",
                "CALLOUT_SECRET",
                "http://127.0.0.1:8080/v1/check",
            ]),
            Ok(Command::CalloutTest {
                url: "http://127.0.0.1:8080/v1/check".to_owned(),
                secret_env: Some("CALLOUT_SECRET".to_owned()),
            })
        );
        assert!(parse(&["callout"]).is_err());
        assert!(parse(&["callout", "other"]).is_err());
        assert!(parse(&["callout", "test"]).is_err());
        assert!(parse(&["callout", "test", "http://127.0.0.1/x", "--secret-env"]).is_err());
        assert!(
            parse(&[
                "callout",
                "test",
                "http://127.0.0.1/x",
                "--secret-env",
                "A",
                "--secret-env",
                "B"
            ])
            .is_err()
        );
        assert!(parse(&["callout", "test", "http://127.0.0.1/x", "extra"]).is_err());
        let bad_flag = parse(&["callout", "test", "--token=super-secret-flag"]).unwrap_err();
        assert!(!bad_flag.contains("super-secret-flag"), "{bad_flag}");
        let bad_extra = parse(&[
            "callout",
            "test",
            "http://127.0.0.1/x",
            "super-secret-extra",
        ])
        .unwrap_err();
        assert!(!bad_extra.contains("super-secret-extra"), "{bad_extra}");
    }

    #[test]
    fn check_refuses_a_missing_empty_or_unknown_option() {
        assert!(
            parse(&["check", "--config"])
                .unwrap_err()
                .contains("--config")
        );
        assert!(
            parse(&["check", "--config", ""])
                .unwrap_err()
                .contains("--config")
        );
        assert!(
            parse(&["check", "--path", "x"])
                .unwrap_err()
                .contains("--path")
        );
        assert!(parse(&["check", "--config", "a", "b"]).is_err());
    }

    #[test]
    fn unknown_and_extra_arguments_are_errors() {
        assert!(parse(&["serve-all"]).unwrap_err().contains("serve-all"));
        assert!(parse(&["keygen", "extra"]).is_err());
    }

    #[test]
    fn usage_mentions_every_command_and_the_config_variable() {
        for word in [
            "serve",
            "init",
            "check",
            "version",
            "keygen",
            "help",
            "GARMR_CONFIG",
            "PORT",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(USAGE.contains(word), "usage should mention {word}");
        }
    }

    #[test]
    fn usage_says_member_budgets_not_developer_budgets() {
        assert!(USAGE.contains("per-member and per-team budgets"), "{USAGE}");
        assert!(!USAGE.contains("developer"), "{USAGE}");
    }

    #[test]
    fn usage_lists_the_ephemeral_settings_and_no_longer_requires_a_database() {
        for word in [
            "GARMR_DEV_KEY",
            "GARMR_DEV_DAILY_USD",
            "GARMR_SEED_FILE",
            "GARMR_ALLOW_EPHEMERAL",
            "ephemeral",
        ] {
            assert!(USAGE.contains(word), "usage should mention {word}");
        }
        assert!(!USAGE.contains("required to serve"), "{USAGE}");
    }
}
