//! The startup banner: a few lines for the person who just started Garmr,
//! on stderr, apart from the JSON log on stdout. It says the store mode,
//! where the gateway listens, which providers it routes to, where the keys
//! came from (and where a generated dev key went), the listeners' limits,
//! and, in ephemeral mode, that spend is lost on restart.
//!
//! It never holds a key, a provider's URL (which may carry credentials) or
//! a database URL.

use std::{fmt::Write as _, net::SocketAddr};

use crate::{
    config::{DATABASE_URL_ENV, DecisionStorage},
    control::dev::DEV_KEY_ENV,
    provider::Providers,
    store_mode::StoreMode,
};

/// Where the gateway's keys came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// Durable mode: the keys in Postgres.
    Database { keys: usize },
    /// Ephemeral: the dev key, generated and printed once to stderr.
    DevGenerated,
    /// Ephemeral: the dev key from `GARMR_DEV_KEY`.
    DevPinned,
    /// Ephemeral: a seed file loaded into memory (`GARMR_SEED_FILE`).
    SeedFile { keys: usize },
}

/// One provider as the banner shows it: slug and wire format, never its URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLine {
    pub slug: String,
    pub format: &'static str,
}

/// Everything the banner shows.
#[derive(Debug, Clone)]
pub struct Banner {
    pub version: &'static str,
    pub listen_addr: SocketAddr,
    pub store: StoreMode,
    pub providers: Vec<ProviderLine>,
    pub keys: KeySource,
    pub admin_addr: Option<SocketAddr>,
    pub metrics_addr: Option<SocketAddr>,
    /// Durable mode: whether `[database] two_zone_strict` is on. `None` in
    /// ephemeral mode, where there is no Postgres path to compare with.
    pub two_zone_strict: Option<bool>,
    /// Durable mode: whether each request's decision records are stored
    /// for `GET /admin/v1/requests/{id}`. `None` in ephemeral mode, which
    /// has no admin API.
    pub decisions: Option<DecisionStorage>,
    /// Every listener's limits ([`crate::accept::describe`]).
    pub limits: String,
    /// Each callout's summary ([`crate::config::extensions::describe`]), in
    /// the order it runs; no line when there are none.
    pub callouts: Vec<String>,
}

impl Banner {
    /// The configured providers, in the registry's order.
    #[must_use]
    pub fn providers_of(providers: &Providers) -> Vec<ProviderLine> {
        providers
            .iter()
            .map(|provider| ProviderLine {
                slug: provider.slug().to_owned(),
                format: provider.format().as_str(),
            })
            .collect()
    }

    /// The banner's text, ending in a blank line.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!(
            "garmr {} listening on http://{}\n",
            self.version, self.listen_addr
        );
        let mut line = |label: &str, value: &str| {
            let _ = writeln!(out, "  {label:<10} {value}");
        };
        line("store", &self.store_line());
        if let Some(on) = self.two_zone_strict {
            line("hard cap", hard_cap_line(on));
        }
        if let Some(decisions) = self.decisions {
            line("decisions", &decisions.describe());
        }
        line("limits", &self.limits);
        if !self.callouts.is_empty() {
            line("callouts", &self.callouts.join("; "));
        }
        line("providers", &self.providers_line());
        line(self.keys_label(), &self.keys_line());
        if let Some(admin) = self.admin_addr {
            line("admin", &format!("http://{admin}/admin/v1"));
        }
        if let Some(metrics) = self.metrics_addr {
            line("metrics", &format!("http://{metrics}/metrics"));
        }
        line("probes", "/healthz (alive), /readyz (ready for traffic)");
        out.push('\n');
        out
    }

    fn store_line(&self) -> String {
        match self.store {
            StoreMode::Durable => "durable: keys, budgets and spend in Postgres".to_owned(),
            StoreMode::Ephemeral => format!(
                "ephemeral: keys, budgets and spend are in memory and lost on restart (set \
                 {DATABASE_URL_ENV} to keep them)"
            ),
        }
    }

    fn providers_line(&self) -> String {
        if self.providers.is_empty() {
            return "none: every model request is refused (404); set ANTHROPIC_API_KEY or \
                    OPENAI_API_KEY, or add [[providers]]"
                .to_owned();
        }
        self.providers
            .iter()
            .map(|provider| format!("{} ({})", provider.slug, provider.format))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn keys_label(&self) -> &'static str {
        match self.keys {
            KeySource::DevGenerated | KeySource::DevPinned => "dev key",
            KeySource::Database { .. } | KeySource::SeedFile { .. } => "keys",
        }
    }

    fn keys_line(&self) -> String {
        match self.keys {
            KeySource::Database { keys } => format!("{keys} usable, from Postgres"),
            KeySource::SeedFile { keys } => format!("{keys} usable, from the seed file"),
            KeySource::DevGenerated => format!(
                "printed above, on stderr, once (set {DEV_KEY_ENV} to pin one across restarts)"
            ),
            KeySource::DevPinned => format!("from {DEV_KEY_ENV} (never printed)"),
        }
    }
}

/// The banner's `hard cap` line: whether strict's far zone is on.
fn hard_cap_line(two_zone_strict: bool) -> &'static str {
    if two_zone_strict {
        "two_zone_strict on: requests far from a cap are admitted from memory within budget \
         claims (every gateway on this database must run this version or later)"
    } else {
        "two_zone_strict off: every request is reserved in Postgres"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn banner(store: StoreMode, keys: KeySource) -> Banner {
        Banner {
            version: "0.1.0",
            listen_addr: "127.0.0.1:8080".parse().unwrap(),
            store,
            providers: vec![
                ProviderLine {
                    slug: "anthropic".to_owned(),
                    format: "anthropic_messages",
                },
                ProviderLine {
                    slug: "openai".to_owned(),
                    format: "openai_chat",
                },
            ],
            keys,
            admin_addr: None,
            metrics_addr: None,
            two_zone_strict: None,
            decisions: None,
            limits: "HTTP/1.1 only; headers within 10 s".to_owned(),
            callouts: Vec::new(),
        }
    }

    #[test]
    fn a_banner_lists_the_callouts_only_when_there_are_some() {
        // Arrange
        let none = banner(StoreMode::Durable, KeySource::Database { keys: 1 });
        let mut two = none.clone();
        two.callouts = vec!["a (policy)".to_owned(), "b (policy)".to_owned()];

        // Act
        let none = none.render();
        let two = two.render();

        // Assert
        assert!(!none.contains("callouts"), "{none}");
        assert!(
            two.contains("  callouts   a (policy); b (policy)\n"),
            "{two}"
        );
    }

    #[test]
    fn every_banner_states_the_listener_limits() {
        // Act
        let ephemeral = banner(StoreMode::Ephemeral, KeySource::DevGenerated).render();
        let durable = banner(StoreMode::Durable, KeySource::Database { keys: 1 }).render();

        // Assert
        for text in [ephemeral, durable] {
            assert!(
                text.contains("limits     HTTP/1.1 only; headers within 10 s\n"),
                "{text}"
            );
        }
    }

    #[test]
    fn an_ephemeral_banner_says_spend_is_lost_and_where_the_dev_key_went() {
        // Act
        let text = banner(StoreMode::Ephemeral, KeySource::DevGenerated).render();

        // Assert
        assert!(text.starts_with("garmr 0.1.0 listening on http://127.0.0.1:8080\n"));
        assert!(text.contains("ephemeral"), "{text}");
        assert!(text.contains("lost on restart"), "{text}");
        assert!(text.contains("DATABASE_URL"), "{text}");
        assert!(
            text.contains("anthropic (anthropic_messages), openai (openai_chat)"),
            "{text}"
        );
        assert!(text.contains("dev key"), "{text}");
        assert!(text.contains("printed above, on stderr"), "{text}");
        assert!(text.contains("GARMR_DEV_KEY"), "{text}");
        assert!(text.contains("/readyz"), "{text}");
        assert!(text.ends_with("\n\n"));
    }

    #[test]
    fn a_pinned_dev_key_is_named_by_its_variable() {
        // Act
        let text = banner(StoreMode::Ephemeral, KeySource::DevPinned).render();

        // Assert
        assert!(
            text.contains("from GARMR_DEV_KEY (never printed)"),
            "{text}"
        );
        assert!(!text.contains("printed above"), "{text}");
    }

    #[test]
    fn a_seed_in_memory_shows_its_key_count() {
        // Act
        let text = banner(StoreMode::Ephemeral, KeySource::SeedFile { keys: 3 }).render();

        // Assert
        assert!(
            text.contains("keys       3 usable, from the seed file"),
            "{text}"
        );
        assert!(!text.contains("dev key"), "{text}");
    }

    #[test]
    fn a_durable_banner_shows_postgres_and_the_other_listeners() {
        // Arrange
        let mut durable = banner(StoreMode::Durable, KeySource::Database { keys: 12 });
        durable.admin_addr = Some("127.0.0.1:8081".parse().unwrap());
        durable.metrics_addr = Some("[::1]:9464".parse().unwrap());

        // Act
        let text = durable.render();

        // Assert
        assert!(text.contains("store      durable"), "{text}");
        assert!(!text.contains("lost on restart"), "{text}");
        assert!(text.contains("12 usable, from Postgres"), "{text}");
        assert!(
            text.contains("admin      http://127.0.0.1:8081/admin/v1"),
            "{text}"
        );
        assert!(
            text.contains("metrics    http://[::1]:9464/metrics"),
            "{text}"
        );
    }

    #[test]
    fn a_durable_banner_says_whether_two_zone_strict_is_on() {
        // Arrange
        let mut off = banner(StoreMode::Durable, KeySource::Database { keys: 1 });
        off.two_zone_strict = Some(false);
        let mut on = off.clone();
        on.two_zone_strict = Some(true);

        // Act
        let text_off = off.render();
        let text_on = on.render();

        // Assert
        assert!(
            text_off
                .contains("hard cap   two_zone_strict off: every request is reserved in Postgres"),
            "{text_off}"
        );
        assert!(
            text_on.contains("hard cap   two_zone_strict on: requests far from a cap"),
            "{text_on}"
        );
        assert!(
            text_on.contains("must run this version or later"),
            "{text_on}"
        );
    }

    #[test]
    fn a_durable_banner_says_whether_decision_storage_is_on() {
        // Arrange
        let mut off = banner(StoreMode::Durable, KeySource::Database { keys: 1 });
        off.decisions = Some(DecisionStorage::Off);
        let mut on = off.clone();
        on.decisions = Some(DecisionStorage::On { days: 7 });
        let mut no_admin = off.clone();
        no_admin.decisions = Some(DecisionStorage::NoAdmin);

        // Act
        let text_off = off.render();
        let text_on = on.render();
        let text_no_admin = no_admin.render();

        // Assert
        assert!(
            text_off.contains(
                "decisions  decision storage off (decision_retention_days = 0, the default)"
            ),
            "{text_off}"
        );
        assert!(
            text_on
                .contains("decisions  decision storage on: each request's decisions kept 7 days"),
            "{text_on}"
        );
        assert!(
            text_no_admin.contains("decision storage off: decision_retention_days is set"),
            "{text_no_admin}"
        );
    }

    #[test]
    fn an_ephemeral_banner_has_no_hard_cap_or_decisions_line() {
        // Act
        let text = banner(StoreMode::Ephemeral, KeySource::DevGenerated).render();

        // Assert
        assert!(!text.contains("hard cap"), "{text}");
        assert!(!text.contains("two_zone_strict"), "{text}");
        assert!(!text.contains("decision"), "{text}");
    }

    #[test]
    fn no_provider_says_every_request_is_refused() {
        // Arrange
        let mut bare = banner(StoreMode::Ephemeral, KeySource::DevGenerated);
        bare.providers.clear();

        // Act
        let text = bare.render();

        // Assert
        assert!(text.contains("providers  none"), "{text}");
        assert!(text.contains("ANTHROPIC_API_KEY"), "{text}");
    }
}
