//! `garmr check`: loads the config and secrets as `serve` would, then
//! prints what would run: the store mode, the listeners and their limits,
//! where keys come from, each provider, and the routing table (model →
//! provider → price source). It opens no network connection: no database,
//! no provider.
//!
//! Secret values are never printed, and neither are base URLs (one may hold
//! credentials). Errors are the config's own, which never echo a value.

use std::{
    fmt::{self, Write as _},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::Context;
use time::UtcDateTime;

use crate::{
    admin::seed::Seed,
    alias::Deprecation,
    config::{
        CONFIG_PATH_ENV, Config, ConfigError, ConfigLocation, DATABASE_URL_ENV,
        DEPRECATED_CONFIG_PATH_ENV, DatabaseConfig, DecisionStorage, ExtensionConfig, StoreConfig,
        extensions::NOT_CALLED_YET, probe_default_file,
    },
    control::dev::{self, EphemeralSource},
    provider::{Provider, Providers, WireFormat},
};

/// The model column of the row for models no provider lists.
pub const UNLISTED_MODELS: &str = "(any unlisted model)";

/// What `garmr check` found: everything it prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// `None`: no file, every setting defaulted.
    pub config_file: Option<PathBuf>,
    pub store: String,
    /// Where gateway keys come from.
    pub keys: String,
    pub listen_addr: SocketAddr,
    pub admin_addr: Option<SocketAddr>,
    pub metrics_addr: Option<SocketAddr>,
    /// Every listener's limits, from `[server]` ([`crate::accept::describe`]).
    pub limits: String,
    pub providers: Vec<ProviderRow>,
    pub routes: Vec<RouteRow>,
    /// Each `[[extensions]]` entry, in the order it runs.
    pub callouts: Vec<CalloutRow>,
    #[cfg(feature = "mcp")]
    pub mcp_servers: Vec<McpServerRow>,
    pub warnings: Vec<String>,
    /// About how many open files the caps could need
    /// ([`open_files_at_caps`]); [`run`] compares it with this process's
    /// soft limit, which `check` itself never reads, so its report doesn't
    /// depend on the shell it runs in. Not printed.
    pub open_files_at_caps: u64,
}

/// About how many open files `config`'s listeners, provider connections and
/// Postgres pools could need at their caps ([`crate::accept::open_files_at_caps`]):
/// what `garmr check` and startup compare with the soft `RLIMIT_NOFILE`.
#[must_use]
pub fn open_files_at_caps(config: &Config) -> u64 {
    let other_listeners = if config.single_port {
        0
    } else {
        u64::from(config.admin.is_some()) + u64::from(config.metrics.is_some())
    };
    let database = config.database().map_or(0, |database| {
        crate::store::connections_at_most(database.max_connections, config.admin.is_some())
    });
    crate::accept::open_files_at_caps(&config.listener_limits, other_listeners, database)
}

/// One callout: never its URL, paths or secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalloutRow {
    pub name: String,
    pub slot: &'static str,
    /// The `data_classification`: the most it may receive.
    pub class: &'static str,
    /// The granted capabilities, space-separated, or `none`.
    pub capabilities: String,
    pub on_failure: &'static str,
    pub timeout_ms: u128,
    /// `signed`, `mtls`, both, or `none`.
    pub auth: &'static str,
}

impl CalloutRow {
    fn of(callout: &ExtensionConfig) -> Self {
        let capabilities = callout.capabilities.names();
        Self {
            name: callout.name.clone(),
            slot: callout.slot.as_str(),
            class: callout.data_classification.as_str(),
            capabilities: if capabilities.is_empty() {
                "none".to_owned()
            } else {
                capabilities.join(" ")
            },
            on_failure: callout.on_failure.as_str(),
            timeout_ms: callout.timeout.as_millis(),
            auth: callout.authentication(),
        }
    }
}

/// One declared MCP server: never its URL or credential.
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRow {
    pub slug: String,
    pub trusted: bool,
    /// Whether an upstream credential is configured (`configured` or `none`).
    pub credential: &'static str,
}

/// One provider: never its URL or key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    pub slug: String,
    pub format: &'static str,
    /// How it authenticates: the header its key goes in, or `none`.
    pub key: String,
    pub prices: String,
}

/// One routed name: `model` on `endpoint` goes to `provider`, priced by
/// `prices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRow {
    pub endpoint: &'static str,
    pub model: String,
    pub provider: String,
    pub prices: String,
}

/// Loads and validates everything `serve` would read before it connects
/// anywhere. `config` replaces the file `serve` would find; `env` and
/// `exists` are injected so tests don't touch the process.
///
/// # Errors
/// The config, a secret, the ephemeral settings or a seed file is invalid.
pub fn check(
    config: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> Result<bool, ConfigError>,
) -> anyhow::Result<CheckReport> {
    let location = match config {
        Some(file) => ConfigLocation {
            file: Some(file.to_path_buf()),
            deprecated_variable: false,
        },
        None => ConfigLocation::from_env(&env, exists).context("cannot find the configuration")?,
    };
    let loaded =
        Config::load_from(location.file.as_deref(), &env).context("invalid configuration")?;
    let providers = Providers::from_config(loaded.upstream.as_ref(), &loaded.providers)
        .and_then(|providers| providers.with_aliases(&loaded.aliases))
        .context("cannot set up the providers")?;
    #[cfg(feature = "mcp")]
    let mcp_servers = crate::mcp::McpServers::from_config(&loaded.mcp_servers)
        .context("cannot set up the MCP servers")?;
    // Each callout's TLS files are read as `serve` will read them, so a
    // wrong path fails here rather than at startup.
    for callout in &loaded.extensions {
        crate::callout::client::CalloutClient::from_config(callout)
            .with_context(|| format!("cannot set up callout {}", callout.name))?;
    }
    let StoreSummary {
        mode: store,
        keys,
        notices: seed_notices,
    } = store_and_keys(
        &loaded,
        &providers,
        #[cfg(feature = "mcp")]
        &mcp_servers,
        &env,
    )?;
    let mut warnings = provider_warnings(&providers);
    #[cfg(feature = "mcp")]
    for server in mcp_servers.iter() {
        if server.is_cleartext_remote() {
            warnings.push(format!(
                "{} uses plain http to a non-local host: MCP traffic and any credential are \
                 sent unencrypted",
                server.slug()
            ));
        }
    }
    warnings.extend(callout_warnings(&loaded.extensions));
    if location.deprecated_variable {
        warnings.push(format!(
            "{DEPRECATED_CONFIG_PATH_ENV} is deprecated: set {CONFIG_PATH_ENV} instead"
        ));
    }
    warnings.extend(loaded.deprecations.iter().map(ToString::to_string));
    warnings.extend(seed_notices.iter().map(ToString::to_string));
    if matches!(loaded.store, StoreConfig::Ephemeral) {
        warnings.push(format!(
            "ephemeral: keys, budgets and spend are in memory and lost on restart; set \
             {DATABASE_URL_ENV} to keep them in Postgres"
        ));
    }
    if loaded
        .database()
        .is_some_and(DatabaseConfig::is_cleartext_remote)
    {
        warnings.push(format!(
            "{DATABASE_URL_ENV} reaches a non-local server without verified TLS \
             (allow_insecure_tls is set): the password and all data cross the network \
             unprotected; use sslmode=verify-full"
        ));
    }
    if loaded
        .database()
        .is_some_and(|database| database.two_zone_strict)
    {
        warnings.push(
            "two_zone_strict is on: every gateway on this database must run this version or \
             later, since an older one admits near a cap without counting budget claims"
                .to_owned(),
        );
    }
    Ok(CheckReport {
        config_file: location.file,
        store,
        keys,
        listen_addr: loaded.listen_addr,
        admin_addr: loaded.admin.as_ref().map(|admin| admin.listen_addr),
        metrics_addr: loaded.metrics.as_ref().map(|metrics| metrics.listen_addr),
        limits: crate::accept::describe(&loaded.listener_limits, loaded.body_deadline),
        providers: providers.iter().map(provider_row).collect(),
        routes: routes(&providers),
        callouts: loaded.extensions.iter().map(CalloutRow::of).collect(),
        #[cfg(feature = "mcp")]
        mcp_servers: mcp_servers.iter().map(mcp_server_row).collect(),
        warnings,
        open_files_at_caps: open_files_at_caps(&loaded),
    })
}

/// Each callout accepted without authentication beyond loopback, then,
/// while the `policy` slot isn't wired, that `serve` refuses them.
fn callout_warnings(callouts: &[ExtensionConfig]) -> Vec<String> {
    let mut warnings: Vec<String> = callouts
        .iter()
        .filter(|callout| callout.is_unauthenticated_remote())
        .map(|callout| {
            format!(
                "callout {} is beyond loopback and neither signs its calls nor presents a client \
                 certificate (allow_unauthenticated is set): anyone who can reach it can make \
                 calls that look like Garmr's",
                callout.name
            )
        })
        .collect();
    if !callouts.is_empty() {
        warnings.push(format!(
            "this check passes, but serve will not start with these callouts: {NOT_CALLED_YET}"
        ));
    }
    warnings
}

/// What `check` reports of the store: its mode, where keys come from, and the
/// notices of the seed file behind them, if there is one.
struct StoreSummary {
    mode: String,
    keys: String,
    notices: Vec<Deprecation>,
}

/// The store, checking what `serve` checks: the ephemeral settings (refused
/// in durable mode) and any seed file.
fn store_and_keys(
    config: &Config,
    providers: &Providers,
    #[cfg(feature = "mcp")] mcp_servers: &crate::mcp::McpServers,
    env: &impl Fn(&str) -> Option<String>,
) -> anyhow::Result<StoreSummary> {
    match &config.store {
        StoreConfig::Durable(database) => durable_store(
            database,
            config.admin.is_some(),
            #[cfg(feature = "mcp")]
            mcp_servers,
            env,
        ),
        StoreConfig::Ephemeral => ephemeral_store(
            providers,
            #[cfg(feature = "mcp")]
            mcp_servers,
            env,
        ),
    }
}

fn durable_store(
    database: &DatabaseConfig,
    admin: bool,
    #[cfg(feature = "mcp")] mcp_servers: &crate::mcp::McpServers,
    env: &impl Fn(&str) -> Option<String>,
) -> anyhow::Result<StoreSummary> {
    dev::refuse_in_durable_mode(env).context("invalid configuration")?;
    let mut mode = format!("durable: Postgres from {DATABASE_URL_ENV} (not contacted)");
    mode.push_str(if database.two_zone_strict {
        "; two_zone_strict on: the hard cap admits from memory within budget claims far from a cap"
    } else {
        "; two_zone_strict off: the hard cap reserves every request in Postgres"
    });
    mode.push_str("; ");
    mode.push_str(&DecisionStorage::of(database, admin).describe());
    let Some(path) = &database.seed_file else {
        return Ok(StoreSummary {
            mode,
            keys: "the database".to_owned(),
            notices: Vec::new(),
        });
    };
    let seed = Seed::load(path).context("invalid seed file")?;
    #[cfg(feature = "mcp")]
    check_seed_mcp_grants(&seed, mcp_servers)?;
    Ok(StoreSummary {
        mode,
        keys: format!(
            "the database; seed file {} is valid (applied once, while the database has no orgs)",
            path.display()
        ),
        notices: seed.deprecations().to_vec(),
    })
}

fn ephemeral_store(
    providers: &Providers,
    #[cfg(feature = "mcp")] mcp_servers: &crate::mcp::McpServers,
    env: &impl Fn(&str) -> Option<String>,
) -> anyhow::Result<StoreSummary> {
    let mode = "ephemeral: in memory, lost on restart".to_owned();
    match EphemeralSource::from_env(env).context("invalid ephemeral settings")? {
        EphemeralSource::Dev(settings) => Ok(StoreSummary {
            mode,
            keys: match settings.key {
                Some(_) => format!(
                    "the dev key from GARMR_DEV_KEY, daily cap ${}",
                    settings.daily_limit
                ),
                None => format!(
                    "a dev key generated at startup and printed once to stderr, daily cap ${}",
                    settings.daily_limit
                ),
            },
            notices: Vec::new(),
        }),
        EphemeralSource::Seed(path) => {
            let seed = Seed::load(&path).context("invalid seed file")?;
            #[cfg(feature = "mcp")]
            check_seed_mcp_grants(&seed, mcp_servers)?;
            let snapshot = seed
                .snapshot(&providers.catalogs(), UtcDateTime::now())
                .context("invalid seed file")?;
            Ok(StoreSummary {
                mode,
                keys: format!(
                    "seed file {} loaded into memory: {} orgs, {} keys",
                    path.display(),
                    snapshot.org_count(),
                    snapshot.key_count()
                ),
                notices: seed.deprecations().to_vec(),
            })
        }
    }
}

#[cfg(feature = "mcp")]
fn check_seed_mcp_grants(seed: &Seed, mcp_servers: &crate::mcp::McpServers) -> anyhow::Result<()> {
    for (entry, server) in seed.mcp_grant_servers() {
        if mcp_servers.get(server).is_none() {
            anyhow::bail!(
                "invalid seed file: {entry}: MCP server \"{server}\" is not declared in \
                 [[mcp_servers]]"
            );
        }
    }
    Ok(())
}

fn provider_row(provider: &Provider) -> ProviderRow {
    let key = provider
        .upstream()
        .auth_header()
        .map_or_else(|| "none".to_owned(), |(name, _)| name.as_str().to_owned());
    let prices = match provider.prices() {
        None => "none: every request refused".to_owned(),
        Some(_) if provider.is_config_priced() => "config".to_owned(),
        Some(catalog) => format!("catalog {}", catalog.version()),
    };
    ProviderRow {
        slug: provider.slug().to_owned(),
        format: provider.format().as_str(),
        key,
        prices,
    }
}

#[cfg(feature = "mcp")]
fn mcp_server_row(server: &crate::mcp::McpServer) -> McpServerRow {
    McpServerRow {
        slug: server.slug().to_owned(),
        trusted: server.is_trusted(),
        credential: if server.has_credential() {
            "configured"
        } else {
            "none"
        },
    }
}

/// Every listed model and alias, by endpoint then name, then the
/// forwarding row. An alias's row names its first target's provider and
/// every target in the order tried. Listed names only, as `GET /v1/models`
/// shows them: dated snapshots and Ollama spellings that also route are
/// left out.
fn routes(providers: &Providers) -> Vec<RouteRow> {
    let mut rows: Vec<RouteRow> = providers
        .iter()
        .flat_map(|provider| {
            let prices = price_source(provider);
            provider.model_names().map(move |model| RouteRow {
                endpoint: endpoint(provider.format()),
                model: model.to_owned(),
                provider: provider.slug().to_owned(),
                prices: prices.clone(),
            })
        })
        .collect();
    rows.extend(providers.alias_names().filter_map(|name| {
        let targets = providers.alias(name)?;
        let first = targets.first()?;
        let order: Vec<String> = targets
            .iter()
            .map(|target| format!("{}:{}", target.provider.slug(), target.model))
            .collect();
        Some(RouteRow {
            endpoint: endpoint(first.provider.format()),
            model: name.to_owned(),
            provider: first.provider.slug().to_owned(),
            prices: format!("alias: {}", order.join(", then ")),
        })
    }));
    rows.sort_by(|a, b| (a.endpoint, &a.model).cmp(&(b.endpoint, &b.model)));
    rows.dedup();
    rows.extend(providers.forward().map(|provider| RouteRow {
        endpoint: endpoint(provider.format()),
        model: UNLISTED_MODELS.to_owned(),
        provider: provider.slug().to_owned(),
        prices: if provider.is_config_priced() {
            "forward: config (default_model)".to_owned()
        } else {
            "forward: unpriced ($0, flagged) unless the catalog prices it".to_owned()
        },
    }));
    rows
}

fn price_source(provider: &Provider) -> String {
    match provider.prices() {
        Some(_) if provider.is_config_priced() => "config".to_owned(),
        Some(catalog) => format!("catalog {}", catalog.version()),
        None => "none".to_owned(),
    }
}

const fn endpoint(format: WireFormat) -> &'static str {
    match format {
        WireFormat::AnthropicMessages => "/v1/messages",
        WireFormat::OpenAiChat => "/v1/chat/completions",
    }
}

/// What `serve` would warn about the providers, in short.
fn provider_warnings(providers: &Providers) -> Vec<String> {
    let mut warnings = Vec::new();
    if providers.iter().next().is_none() {
        warnings.push("no provider is configured: every request will be refused (404)".to_owned());
    } else if providers.anthropic().is_none() {
        warnings.push("no anthropic provider: POST /v1/messages will be refused (404)".to_owned());
    }
    for provider in providers.iter() {
        let slug = provider.slug();
        if provider.prices().is_none() {
            warnings.push(format!(
                "{slug} has no prices (no catalog, models or default_model): its requests will \
                 be refused"
            ));
        }
        if provider.is_cleartext_remote() {
            warnings.push(format!(
                "{slug} uses plain http to a non-local host: prompts and any key are sent \
                 unencrypted"
            ));
        }
        if provider.default_undercuts_listed() {
            warnings.push(format!(
                "{slug}: default_model is cheaper than a model it lists, so a misspelt listed \
                 model would be charged the default's rates"
            ));
        }
    }
    warnings
}

impl fmt::Display for CheckReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let off =
            |addr: Option<SocketAddr>| addr.map_or_else(|| "off".to_owned(), |a| a.to_string());
        let file = self.config_file.as_ref().map_or_else(
            || "none (every setting defaulted)".to_owned(),
            |path| path.display().to_string(),
        );
        writeln!(f, "configuration is valid\n")?;
        let summary = [
            ["config file", file.as_str()],
            ["store", &self.store],
            ["keys", &self.keys],
            ["listen", &self.listen_addr.to_string()],
            ["limits", &self.limits],
            ["admin API", &off(self.admin_addr)],
            ["metrics", &off(self.metrics_addr)],
        ];
        f.write_str(&table(&summary.map(|row| row.map(str::to_owned))))?;
        writeln!(f, "\nproviders")?;
        if self.providers.is_empty() {
            writeln!(f, "  none")?;
        } else {
            let rows = self.providers.iter().map(|row| {
                [
                    row.slug.clone(),
                    row.format.to_owned(),
                    row.key.clone(),
                    row.prices.clone(),
                ]
            });
            let header = ["SLUG", "FORMAT", "KEY", "PRICES"].map(str::to_owned);
            f.write_str(&indent(&table(&with_header(header, rows))))?;
        }
        writeln!(f, "\nroutes")?;
        if self.routes.is_empty() {
            writeln!(f, "  none")?;
        } else {
            let rows = self.routes.iter().map(|row| {
                [
                    row.endpoint.to_owned(),
                    row.model.clone(),
                    row.provider.clone(),
                    row.prices.clone(),
                ]
            });
            let header = ["ENDPOINT", "MODEL", "PROVIDER", "PRICES"].map(str::to_owned);
            f.write_str(&indent(&table(&with_header(header, rows))))?;
        }
        if !self.callouts.is_empty() {
            writeln!(f, "\ncallouts")?;
            let rows = self.callouts.iter().map(|row| {
                [
                    row.name.clone(),
                    row.slot.to_owned(),
                    row.class.to_owned(),
                    row.capabilities.clone(),
                    row.on_failure.to_owned(),
                    format!("{} ms", row.timeout_ms),
                    row.auth.to_owned(),
                ]
            });
            let header = [
                "NAME",
                "SLOT",
                "CLASS",
                "CAPABILITIES",
                "ON_FAILURE",
                "TIMEOUT",
                "AUTH",
            ]
            .map(str::to_owned);
            f.write_str(&indent(&table(&with_header(header, rows))))?;
        }
        #[cfg(feature = "mcp")]
        if !self.mcp_servers.is_empty() {
            writeln!(f, "\nmcp servers")?;
            let rows = self.mcp_servers.iter().map(|row| {
                [
                    row.slug.clone(),
                    row.trusted.to_string(),
                    row.credential.to_owned(),
                ]
            });
            let header = ["SLUG", "TRUSTED", "CREDENTIAL"].map(str::to_owned);
            f.write_str(&indent(&table(&with_header(header, rows))))?;
        }
        if !self.warnings.is_empty() {
            writeln!(f, "\nwarnings")?;
            for warning in &self.warnings {
                writeln!(f, "  - {warning}")?;
            }
        }
        Ok(())
    }
}

fn with_header<const N: usize>(
    header: [String; N],
    rows: impl Iterator<Item = [String; N]>,
) -> Vec<[String; N]> {
    std::iter::once(header).chain(rows).collect()
}

/// Rows as aligned columns, two spaces apart; the last column unpadded.
fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let widths: Vec<usize> = (0..N)
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (column, cell) in row.iter().enumerate() {
            if column + 1 == N {
                line.push_str(cell);
            } else {
                let _ = write!(line, "{cell:<width$}  ", width = widths[column]);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn indent(text: &str) -> String {
    text.lines().map(|line| format!("  {line}\n")).collect()
}

/// `garmr check`: the report on stdout and exit 0, or the error on stderr
/// and exit 1.
pub fn run(config: Option<&Path>) -> ExitCode {
    match check(config, |name| std::env::var(name).ok(), probe_default_file) {
        Ok(mut report) => {
            report.warnings.extend(crate::accept::open_files_warning(
                report.open_files_at_caps,
                crate::accept::soft_open_file_limit(),
            ));
            crate::cli::print_stdout(&report.to_string())
        }
        Err(error) => {
            eprintln!("garmr check: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "check_tests.rs"]
mod tests;
