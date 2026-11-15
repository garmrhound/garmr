//! Command-line arguments. Small enough not to need a parsing crate.

/// What the `garmr` binary was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Run the gateway (no arguments).
    Serve,
    /// Print a new gateway key and its config entry.
    Keygen,
    /// Print usage.
    Help,
}

pub const USAGE: &str = "\
garmr: lean LLM gateway with per-developer and per-team budgets

Usage:
  garmr            Run the gateway
  garmr keygen     Print a new gateway key and the config entry for it
  garmr help       Show this help

Environment:
  GARMR_CONFIG       Config file path (default: config/gateway.toml if present;
                     GATEWAY_CONFIG is the deprecated name)
  GARMR_LISTEN_ADDR  Listen address, replacing server.listen_addr
  PORT               Listen port, replacing only the address's port
  ANTHROPIC_API_KEY  The Anthropic API key; configures the anthropic provider
  OPENAI_API_KEY     With no config file, configures the openai provider
  DATABASE_URL       Postgres for keys, budgets and spend (durable mode). Unset:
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
    match args.as_slice() {
        [] => Ok(Command::Serve),
        [command] => match command.as_str() {
            "keygen" => Ok(Command::Keygen),
            "help" | "--help" | "-h" => Ok(Command::Help),
            other => Err(format!("unknown command `{other}`")),
        },
        [_, extra, ..] => Err(format!("unexpected argument `{extra}`")),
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
    fn unknown_and_extra_arguments_are_errors() {
        assert!(parse(&["serve-all"]).unwrap_err().contains("serve-all"));
        assert!(parse(&["keygen", "extra"]).is_err());
    }

    #[test]
    fn usage_mentions_every_command_and_the_config_variable() {
        for word in [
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
