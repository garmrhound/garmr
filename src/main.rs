#![forbid(unsafe_code)]

use std::{
    ffi::OsString, io::Write, net::SocketAddr, num::NonZeroU32, path::Path, process::ExitCode,
    sync::Arc,
};

use anyhow::Context;
use garmr::{
    AppState, accept,
    admin::seed::{Seed, SeedOutcome},
    admin_api::{AdminState, build_admin_app},
    alias::warn_deprecated,
    banner::{Banner, KeySource},
    build_app,
    cli::{self, Command, USAGE, parse_args},
    config::{
        AdminConfig, CONFIG_PATH_ENV, Config, ConfigLocation, DATABASE_URL_ENV,
        DEFAULT_CONFIG_PATH, DEPRECATED_CONFIG_PATH_ENV, DatabaseConfig, DecisionStorage,
        MetricsConfig, StoreConfig, probe_default_file,
    },
    control::{
        ControlCache, ControlSnapshot,
        dev::{self, DevKey, DevSettings, EphemeralSource, dev_snapshot},
    },
    keygen::{GeneratedKey, keygen_output},
    logging::log_filter,
    metrics::{Metrics, MetricsSink, ModelLabels},
    metrics_api::{MetricsState, build_metrics_app},
    pricing::Catalogs,
    provider::{ANTHROPIC, Providers},
    readiness::Readiness,
    record::{
        UsageSink,
        outbox::{Consumer, Outbox},
    },
    shutdown::{self, ShutdownClock},
    single_port,
    store::{
        DECISION_QUEUE_ENTRIES, DecisionExpiry, HoldReaper, Outage, PgBudgetGate, PgStore,
        PoolSettings, Refresher, SpendResync, TwoZone, decision_store, ledger, memory_store,
    },
    store_mode::StoreMode,
};
#[cfg(feature = "mcp")]
use garmr::{mcp::McpServers, metrics::ToolLabels};
use time::UtcDateTime;
use tokio::{net::TcpListener, sync::watch};
use tracing_subscriber::{EnvFilter, fmt};

/// Exit status for bad command-line usage (BSD `EX_USAGE`).
const USAGE_ERROR: u8 = 64;

fn main() -> ExitCode {
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(OsString::into_string)
        .collect();
    let command = args
        .map_err(|_| "arguments must be valid UTF-8".to_string())
        .and_then(parse_args);
    match command {
        Ok(Command::Serve) => serve(),
        Ok(Command::Init { path }) => cli::init::run(&path),
        Ok(Command::Check { config }) => cli::check::run(config.as_deref()),
        Ok(Command::Version) => print_stdout(&cli::version::version_text()),
        Ok(Command::Keygen) => keygen(),
        Ok(Command::CalloutTest { url, secret_env }) => {
            cli::callout::run(&url, secret_env.as_deref())
        }
        Ok(Command::Help) => print_stdout(USAGE),
        Err(message) => {
            eprintln!("garmr: {message}\n\n{USAGE}");
            ExitCode::from(USAGE_ERROR)
        }
    }
}

/// Writes to stdout without panicking if the reader has gone (`| head`).
fn print_stdout(text: &str) -> ExitCode {
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn keygen() -> ExitCode {
    match GeneratedKey::generate() {
        Ok(key) => print_stdout(&keygen_output(&key)),
        Err(error) => {
            eprintln!("garmr: cannot read the system random source: {error}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve() -> ExitCode {
    let rust_log = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    let (filter, rust_log_invalid) = log_filter(rust_log.as_deref());
    fmt().json().with_env_filter(filter).init();
    if rust_log_invalid {
        tracing::warn!("RUST_LOG is invalid; using the default log level");
    }

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "gateway stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let location = ConfigLocation::from_env(|name| std::env::var(name).ok(), probe_default_file)
        .context("failed to find the configuration")?;
    if location.deprecated_variable {
        tracing::warn!(
            "{DEPRECATED_CONFIG_PATH_ENV} is deprecated: set {CONFIG_PATH_ENV} instead (the old \
             name is read until 1.0)"
        );
    }
    // Every module's section reads have an owner in an earlier phase.
    garmr::proxy::context::validate(garmr::proxy::context::BUILT_IN_MODULES)
        .context("the request kernel's modules don't fit together")?;
    let config = Config::load(location.file.as_deref()).context("failed to load configuration")?;
    warn_deprecated(&config.deprecations);
    match &location.file {
        Some(file) => tracing::info!(file = %file.display(), "config file loaded"),
        None => tracing::info!(
            "no config file ({CONFIG_PATH_ENV} unset, {DEFAULT_CONFIG_PATH} absent): every \
             setting has its default"
        ),
    }
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers)
            .and_then(|providers| providers.with_aliases(&config.aliases))
            .context("failed to set up the providers")?,
    );
    #[cfg(feature = "mcp")]
    let mcp_servers = Arc::new(
        McpServers::from_config(&config.mcp_servers).context("failed to set up the MCP servers")?,
    );
    #[cfg(feature = "mcp")]
    let has_mcp_servers = !mcp_servers.is_empty();
    #[cfg(not(feature = "mcp"))]
    let has_mcp_servers = false;
    log_providers(&providers, has_mcp_servers);
    #[cfg(feature = "mcp")]
    log_mcp_servers(&mcp_servers);
    log_prices(&providers);
    if let Some(warning) = garmr::accept::open_files_warning(
        cli::check::open_files_at_caps(&config),
        garmr::accept::soft_open_file_limit(),
    ) {
        tracing::warn!("{warning}");
    }
    match &config.store {
        StoreConfig::Durable(database) => {
            run_durable(
                &config,
                database,
                providers,
                #[cfg(feature = "mcp")]
                mcp_servers,
            )
            .await
        }
        StoreConfig::Ephemeral => {
            run_ephemeral(
                &config,
                providers,
                #[cfg(feature = "mcp")]
                mcp_servers,
            )
            .await
        }
    }
}

/// Durable mode: keys, budgets and spend in Postgres.
async fn run_durable(
    config: &Config,
    database: &DatabaseConfig,
    providers: Arc<Providers>,
    #[cfg(feature = "mcp")] mcp_servers: Arc<McpServers>,
) -> anyhow::Result<()> {
    dev::refuse_in_durable_mode(|name| std::env::var(name).ok())
        .context("invalid configuration")?;
    // Every provider's base prices: built-in catalogs and configured rates.
    let catalogs = providers.catalogs();

    // Any failure here exits non-zero: never serve with an unknown key set.
    let store = open_store(database).await?;
    let snapshot = store
        .load_snapshot(&catalogs)
        .await
        .context("failed to load gateway keys and budgets from the database")?;
    let keys = snapshot.key_count();
    if keys == 0 {
        tracing::warn!("no usable gateway keys in the database: every request will be rejected");
    }
    let cache = Arc::new(ControlCache::new(snapshot));
    // Kept until `run` returns, so revocations still land while draining.
    let _refresher = Refresher::spawn(
        store.clone(),
        Arc::clone(&cache),
        catalogs,
        database.refresh_interval,
    );
    // The spend counters in memory, used to admit while Postgres is down.
    let outage = Outage::load(&store, database.outage_buffer_entries)
        .await
        .context("failed to load the spend counters from the database")?;
    // Counted only when the metrics listener is configured.
    let metrics = config
        .metrics
        .as_ref()
        .map(|metrics| Arc::new(Metrics::new(metrics.per_developer)));
    // Settles, at their estimate, holds that outlived their lifetime with no
    // settlement (a crash, a lost settlement); stopped when `run` returns.
    let reaper = HoldReaper::new(&store, Arc::clone(&outage));
    let reaper = match &metrics {
        Some(metrics) => reaper.with_metrics(Arc::clone(metrics)),
        None => reaper,
    };
    let _reaper = reaper.spawn();
    // Deletes decision records past `decision_retention_days` once a
    // minute; stopped when `run` returns. Not at 0: a replica that stores
    // none must not delete the others' (the shortest retention among the
    // replicas that run it wins; see `store::decisions`).
    let _expiry = NonZeroU32::new(database.decision_retention_days).map(|days| {
        let expiry = DecisionExpiry::new(&store, Arc::clone(&outage), days);
        match &metrics {
            Some(metrics) => expiry.with_metrics(Arc::clone(metrics)),
            None => expiry,
        }
        .spawn()
    });
    // Rereads every gateway's spend into memory about once a second, so the
    // soft cap admits without asking Postgres; stopped when `run` returns.
    let resync = SpendResync::new(&store, Arc::clone(&outage), database.spend_resync_interval);
    // `[database] two_zone_strict`: the hard cap also admits from memory
    // within this gateway's budget claims, which the resync task keeps.
    let two_zone = database
        .two_zone_strict
        .then(|| TwoZone::new(database.spend_resync_interval));
    let resync = match &two_zone {
        Some(two_zone) => resync
            .with_two_zone(Arc::clone(two_zone), Arc::clone(&cache))
            .context("cannot wire the far zone to the spend resync")?,
        None => resync,
    };
    let _resync = resync.spawn();
    if two_zone.is_some() {
        tracing::info!(
            "two_zone_strict is on: hard-cap requests far from their caps are admitted from \
             memory within this gateway's budget claims; every gateway on this database must \
             run a version that counts claims"
        );
    }
    if let Some(metrics) = &metrics {
        outage.attach_metrics(Arc::clone(metrics));
        cache.attach_metrics(Arc::clone(metrics));
    }
    let budget = PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        config.budget.default_server_tool_uses,
        database.reserve_timeout,
        Arc::clone(&outage),
    );
    let budget = Arc::new(match &two_zone {
        Some(two_zone) => budget
            .with_two_zone(Arc::clone(two_zone))
            .context("cannot wire the far zone to the budget gate")?,
        None => budget,
    });

    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("failed to bind {}", config.listen_addr))?;
    let admin = match own_listener(config, config.admin.as_ref()) {
        Some(admin) => Some(admin_listener(admin).await?),
        None => None,
    };
    let metrics_bound = match own_listener(config, config.metrics.as_ref()) {
        Some(metrics) => Some(metrics_listener(metrics).await?),
        None => None,
    };
    tracing::info!(addr = %config.listen_addr, keys, "gateway listening");
    // What was bound (port 0 resolved), printed once the gateway is ready.
    let gateway_addr = local_addr(&listener, config.listen_addr);
    let banner = Banner {
        version: env!("CARGO_PKG_VERSION"),
        listen_addr: gateway_addr,
        store: StoreMode::Durable,
        providers: Banner::providers_of(&providers),
        keys: KeySource::Database { keys },
        admin_addr: served_addr(
            config,
            gateway_addr,
            admin.as_ref(),
            config.admin.as_ref().map(|a| a.listen_addr),
        ),
        metrics_addr: served_addr(
            config,
            gateway_addr,
            metrics_bound.as_ref(),
            config.metrics.as_ref().map(|m| m.listen_addr),
        ),
        two_zone_strict: Some(two_zone.is_some()),
        decisions: Some(DecisionStorage::of(database, config.admin.is_some())),
        limits: garmr::accept::describe(&config.listener_limits, config.body_deadline),
        callouts: garmr::config::extensions::describe(&config.extensions),
    };

    let (sink, writer) = ledger(
        store.clone(),
        database.settle_queue_entries,
        Arc::clone(&outage),
    );
    // Each request's decisions for the admin lookup: only with the admin
    // API to read them and a retention above 0; best-effort, on a queue,
    // task and connection of their own, never the ledger's.
    let decision_storage = DecisionStorage::of(database, config.admin.is_some());
    let decisions = decision_storage
        .is_on()
        .then(|| decision_store(&store, DECISION_QUEUE_ENTRIES, metrics.clone()));
    let (decision_sink, decision_writer) = match decisions {
        Some((sink, writer)) => (Some(Arc::new(sink) as Arc<dyn Consumer>), Some(writer)),
        None => (None, None),
    };
    let outbox = outbox(
        Arc::new(sink),
        metrics.as_ref(),
        &providers,
        #[cfg(feature = "mcp")]
        &mcp_servers,
        #[cfg(feature = "mcp")]
        &cache,
        decision_sink,
    );
    let metrics_app = metrics_app(
        config,
        metrics.as_ref(),
        Some(&outage),
        &cache,
        StoreMode::Durable,
        two_zone.as_ref(),
    );
    let admin_app = config.admin.as_ref().map(|admin| {
        let state = AdminState::new(
            store.admin_pool(),
            &admin.token,
            Arc::clone(&cache),
            providers.catalogs(),
        );
        #[cfg(feature = "mcp")]
        let state = state.with_mcp_servers(Arc::clone(&mcp_servers));
        build_admin_app(state)
    });
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn garmr::identity::KeyStore>,
        providers,
        budget,
    )
    .with_rules_cache(Arc::clone(&cache))
    .with_usage_sink(Arc::clone(&outbox) as Arc<dyn UsageSink>)
    .with_budget_reads(garmr::my_budget::budget_reads_for(database.max_connections));
    #[cfg(feature = "mcp")]
    let state = state
        .with_mcp_servers(mcp_servers)
        .with_mcp_grants(cache)
        .with_mcp_outbox(outbox);
    let state = match metrics {
        Some(metrics) => state.with_metrics(metrics),
        None => state,
    };
    let state = with_callouts(state, config)?;
    let readiness = Readiness::starting();
    let (gateway_app, admin_app, metrics_app) = place(
        config,
        build_app(
            state
                .with_readiness(readiness.clone())
                .with_body_deadline(config.body_deadline),
        ),
        admin_app,
        metrics_app,
    );
    // The snapshot is loaded and every listener is bound.
    readiness.mark_ready();
    announce(&banner);
    let served = serve_until_stopped(
        listener,
        gateway_app,
        admin.zip(admin_app),
        metrics_bound.zip(metrics_app),
        config.listener_limits,
        &readiness,
    )
    .await;
    // The writer stops taking settlements, then drains what is queued in
    // what is left of the shutdown deadline (after a server error before
    // any signal, a deadline that starts then). Connection tasks the drain cut short may
    // still hold a sink; anything they record from now on is refused and
    // logged for replay. The decision writer writes what it has queued in
    // the same time, beside it: its own queue, task and connection, never
    // the ledger's, though its inserts share the Postgres server (one
    // connection, `synchronous_commit = off`).
    let (clock, served) = served;
    let left = clock.remaining();
    let decisions_finished = async {
        if let Some(decision_writer) = decision_writer {
            decision_writer.finish(left).await;
        }
    };
    tokio::join!(writer.finish(left), decisions_finished);
    served
}

/// The `policy` callouts (5c), each with its client, called by every
/// proxied and estimated request; their metrics series registered on the
/// instance the gateway counts into, so each is written from the first
/// scrape. A client that can't be built (a TLS file it names) stops
/// startup, naming the field, never the path.
fn with_callouts(state: AppState, config: &Config) -> anyhow::Result<AppState> {
    let callouts = garmr::callout::policy::PolicyCallouts::from_config(&config.extensions)
        .context("a callout's client could not be built")?;
    state.metrics.register_callouts(
        config
            .extensions
            .iter()
            .map(|entry| (entry.name.as_str(), entry.slot.as_str())),
    );
    Ok(state.with_callouts(callouts))
}

/// Ephemeral mode: keys, budgets and spend in memory, lost on restart.
/// The dev identity, or a seed file loaded into memory.
async fn run_ephemeral(
    config: &Config,
    providers: Arc<Providers>,
    #[cfg(feature = "mcp")] mcp_servers: Arc<McpServers>,
) -> anyhow::Result<()> {
    let source = EphemeralSource::from_env(|name| std::env::var(name).ok())
        .context("invalid ephemeral settings")?;
    let catalogs = providers.catalogs();
    let (snapshot, key_source) = match source {
        EphemeralSource::Dev(settings) => dev_control(settings, &catalogs)?,
        EphemeralSource::Seed(path) => seed_control(&path, &catalogs)?,
    };
    tracing::warn!(
        "ephemeral mode: keys, budgets and spend are in memory and lost on restart; set \
         {DATABASE_URL_ENV} to keep them in Postgres"
    );
    let keys = snapshot.key_count();
    let cache = Arc::new(ControlCache::new(snapshot));
    let metrics = config
        .metrics
        .as_ref()
        .map(|metrics| Arc::new(Metrics::new(metrics.per_developer)));
    let (budget, sink) = memory_store(Arc::clone(&cache), config.budget.default_server_tool_uses);
    if let Some(metrics) = &metrics {
        budget.attach_metrics(Arc::clone(metrics));
        cache.attach_metrics(Arc::clone(metrics));
    }

    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("failed to bind {}", config.listen_addr))?;
    let metrics_bound = match own_listener(config, config.metrics.as_ref()) {
        Some(metrics) => Some(metrics_listener(metrics).await?),
        None => None,
    };
    tracing::info!(addr = %config.listen_addr, keys, store = "ephemeral", "gateway listening");
    // What was bound (port 0 resolved), printed once the gateway is ready.
    let gateway_addr = local_addr(&listener, config.listen_addr);
    let banner = Banner {
        version: env!("CARGO_PKG_VERSION"),
        listen_addr: gateway_addr,
        store: StoreMode::Ephemeral,
        providers: Banner::providers_of(&providers),
        keys: key_source,
        admin_addr: None,
        metrics_addr: served_addr(
            config,
            gateway_addr,
            metrics_bound.as_ref(),
            config.metrics.as_ref().map(|m| m.listen_addr),
        ),
        two_zone_strict: None,
        decisions: None,
        limits: garmr::accept::describe(&config.listener_limits, config.body_deadline),
        callouts: garmr::config::extensions::describe(&config.extensions),
    };

    let outbox = outbox(
        Arc::new(sink),
        metrics.as_ref(),
        &providers,
        #[cfg(feature = "mcp")]
        &mcp_servers,
        #[cfg(feature = "mcp")]
        &cache,
        None,
    );
    let metrics_app = metrics_app(
        config,
        metrics.as_ref(),
        None,
        &cache,
        StoreMode::Ephemeral,
        None,
    );
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn garmr::identity::KeyStore>,
        providers,
        Arc::new(budget),
    )
    .with_rules_cache(Arc::clone(&cache))
    .with_usage_sink(Arc::clone(&outbox) as Arc<dyn UsageSink>)
    .with_store_mode(StoreMode::Ephemeral);
    #[cfg(feature = "mcp")]
    let state = state
        .with_mcp_servers(mcp_servers)
        .with_mcp_grants(cache)
        .with_mcp_outbox(outbox);
    let state = match metrics {
        Some(metrics) => state.with_metrics(metrics),
        None => state,
    };
    let state = with_callouts(state, config)?;
    let readiness = Readiness::starting();
    let (gateway_app, _, metrics_app) = place(
        config,
        build_app(
            state
                .with_readiness(readiness.clone())
                .with_body_deadline(config.body_deadline),
        ),
        None,
        metrics_app,
    );
    // The snapshot is built and every listener is bound.
    readiness.mark_ready();
    announce(&banner);
    serve_until_stopped(
        listener,
        gateway_app,
        None,
        metrics_bound.zip(metrics_app),
        config.listener_limits,
        &readiness,
    )
    .await
    .1
}

/// `section`, when it has a listener of its own: never in single-port mode.
fn own_listener<'a, T>(config: &Config, section: Option<&'a T>) -> Option<&'a T> {
    section.filter(|_| !config.single_port)
}

/// The routers to serve. In single-port mode the admin API and metrics join
/// the gateway's router, each behind its own token, and get no listener.
fn place(
    config: &Config,
    gateway: axum::Router,
    admin: Option<axum::Router>,
    metrics: Option<axum::Router>,
) -> (axum::Router, Option<axum::Router>, Option<axum::Router>) {
    if !config.single_port {
        return (gateway, admin, metrics);
    }
    let addr = config.listen_addr;
    let beyond_loopback = !addr.ip().is_loopback();
    if admin.is_some() {
        if beyond_loopback {
            tracing::warn!(
                %addr,
                "single-port mode: the admin API is on the gateway's listener, beyond loopback: \
                 keep it off the public internet (block /admin/ at the proxy), behind TLS; \
                 anyone who reaches it can fill its request slots with made-up admin keys"
            );
        }
        tracing::info!(%addr, path = "/admin/v1", "admin API on the gateway listener");
    }
    if let Some(settings) = config.metrics.as_ref().filter(|_| metrics.is_some()) {
        if beyond_loopback && settings.token.is_none() {
            tracing::warn!(
                %addr,
                "single-port mode: metrics are on the gateway's listener with no token: anyone \
                 who reaches it can read spend by team and model; set GARMR_METRICS_TOKEN"
            );
        }
        tracing::info!(%addr, path = "/metrics", "metrics on the gateway listener");
    }
    (single_port::mount(gateway, admin, metrics), None, None)
}

/// Prints the startup banner to stderr, apart from the JSON log on stdout.
/// A closed stderr is no reason to stop serving.
fn announce(banner: &Banner) {
    let _ = std::io::stderr()
        .lock()
        .write_all(banner.render().as_bytes());
}

/// The address the listener really bound (port 0 resolved), else the
/// configured one.
fn local_addr(listener: &TcpListener, configured: SocketAddr) -> SocketAddr {
    listener.local_addr().unwrap_or(configured)
}

/// Where a section (admin API, metrics) is served, for the banner: the
/// gateway's bound address in single-port mode, else its own listener's.
fn served_addr(
    config: &Config,
    gateway: SocketAddr,
    listener: Option<&TcpListener>,
    configured: Option<SocketAddr>,
) -> Option<SocketAddr> {
    if config.single_port {
        return configured.map(|_| gateway);
    }
    bound_addr(listener, configured)
}

/// An optional listener's bound address, else its configured one.
fn bound_addr(
    listener: Option<&TcpListener>,
    configured: Option<SocketAddr>,
) -> Option<SocketAddr> {
    match (listener, configured) {
        (Some(listener), Some(configured)) => Some(local_addr(listener, configured)),
        (None, configured) => configured,
        (Some(listener), None) => listener.local_addr().ok(),
    }
}

/// The dev identity's snapshot. A generated key is shown once, on stderr:
/// never in the JSON log on stdout, never in a tracing event.
fn dev_control(
    settings: DevSettings,
    catalogs: &Catalogs,
) -> anyhow::Result<(ControlSnapshot, KeySource)> {
    let key = DevKey::resolve(settings.key).context("cannot read the system random source")?;
    let notice = key.notice(settings.daily_limit);
    let source = if notice.is_some() {
        KeySource::DevGenerated
    } else {
        KeySource::DevPinned
    };
    if let Some(notice) = notice {
        std::io::stderr()
            .lock()
            .write_all(notice.as_bytes())
            .context("cannot show the generated dev key on stderr: set GARMR_DEV_KEY instead")?;
        tracing::info!(
            daily_cap_usd = %settings.daily_limit,
            "dev key generated and printed to stderr, outside this log; set GARMR_DEV_KEY to pin it"
        );
    } else {
        tracing::info!(
            daily_cap_usd = %settings.daily_limit,
            "dev key read from GARMR_DEV_KEY"
        );
    }
    Ok((
        dev_snapshot(key.sha256(), settings.daily_limit, catalogs),
        source,
    ))
}

/// A seed file loaded into memory (`GARMR_SEED_FILE`).
fn seed_control(path: &Path, catalogs: &Catalogs) -> anyhow::Result<(ControlSnapshot, KeySource)> {
    let seed = Seed::load(path).context("failed to load the seed file")?;
    warn_deprecated(seed.deprecations());
    let snapshot = seed
        .snapshot(catalogs, UtcDateTime::now())
        .context("failed to load the seed file into memory")?;
    tracing::info!(
        orgs = snapshot.org_count(),
        keys = snapshot.key_count(),
        "seed file loaded into memory"
    );
    if snapshot.key_count() == 0 {
        tracing::warn!("the seed file has no keys: every request will be rejected");
    }
    let keys = snapshot.key_count();
    Ok((snapshot, KeySource::SeedFile { keys }))
}

/// The completed event's outbox (`Outbox::gateway`): metrics when the
/// metrics listener is configured, then the usage log line, then `money`,
/// then, in durable mode with the admin API, the decision store.
fn outbox(
    money: Arc<dyn Consumer>,
    metrics: Option<&Arc<Metrics>>,
    providers: &Providers,
    #[cfg(feature = "mcp")] mcp_servers: &McpServers,
    #[cfg(feature = "mcp")] cache: &Arc<ControlCache>,
    decisions: Option<Arc<dyn Consumer>>,
) -> Arc<Outbox> {
    let metrics = metrics.map(|metrics| {
        let sink = MetricsSink::new(
            Arc::clone(metrics),
            Arc::new(ModelLabels::from_providers(providers)),
        );
        #[cfg(feature = "mcp")]
        let sink = sink.with_tool_labels(Arc::new(
            ToolLabels::from_servers(mcp_servers).with_cache(Arc::clone(cache)),
        ));
        Arc::new(sink) as Arc<dyn Consumer>
    });
    let outbox = Outbox::gateway(metrics, money);
    Arc::new(match decisions {
        Some(decisions) => outbox.then(decisions),
        None => outbox,
    })
}

/// The metrics listener's router, when `[metrics]` is set. `outage` is
/// durable mode's (ephemeral mode has no store to lose).
fn metrics_app(
    config: &Config,
    metrics: Option<&Arc<Metrics>>,
    outage: Option<&Arc<Outage>>,
    cache: &Arc<ControlCache>,
    mode: StoreMode,
    two_zone: Option<&Arc<TwoZone>>,
) -> Option<axum::Router> {
    metrics
        .zip(config.metrics.as_ref())
        .map(|(metrics, settings)| {
            let state = MetricsState::new(
                Arc::clone(metrics),
                outage.map(Arc::clone),
                Arc::clone(cache),
                settings.token.as_ref(),
            )
            .with_store_mode(mode);
            build_metrics_app(match two_zone {
                Some(two_zone) => state.with_two_zone(Arc::clone(two_zone)),
                None => state,
            })
        })
}

/// One line per provider (never its URL, which may hold credentials), and a
/// warning for any that sends in the clear beyond loopback.
fn log_providers(providers: &Providers, has_mcp_servers: bool) {
    if providers.iter().next().is_none() {
        if has_mcp_servers {
            tracing::warn!(
                "no LLM provider is configured: /v1/* requests will be refused (404). Set \
                 ANTHROPIC_API_KEY or OPENAI_API_KEY, or add [[providers]] to the config"
            );
        } else {
            tracing::warn!(
                "no provider is configured: every request will be refused (404). Set \
                 ANTHROPIC_API_KEY or OPENAI_API_KEY, or add [[providers]] to the config"
            );
        }
    } else if providers.anthropic().is_none() {
        tracing::warn!(
            "no anthropic provider is configured (no ANTHROPIC_API_KEY or `anthropic` \
             [[providers]] entry): POST /v1/messages will be refused (404)"
        );
    }
    if let Some(forward) = providers.forward() {
        tracing::warn!(
            provider = forward.slug(),
            "unlisted_models = \"forward\": models no provider lists go to this provider; one \
             nothing prices is held like any request but settled at $0 (flagged unpriced), so \
             dollar budgets don't count it until back-priced (see docs/operations.md, \"Models \
             no provider lists\")"
        );
        if forward.default_undercuts_listed() {
            tracing::warn!(
                provider = forward.slug(),
                "default_model is cheaper on input or output than a model this provider lists: \
                 a misspelling of a listed model that the server still serves would be charged \
                 the default's rates and capped at its max_output_tokens"
            );
        }
    }
    for provider in providers.iter() {
        tracing::info!(
            provider = provider.slug(),
            format = provider.format().as_str(),
            "provider ready"
        );
        if !provider.is_cleartext_remote() {
            continue;
        }
        if provider.slug() == ANTHROPIC {
            tracing::warn!(
                "the anthropic provider's base URL uses plain http to a non-local host: the Anthropic key is sent unencrypted"
            );
        } else {
            tracing::warn!(
                provider = provider.slug(),
                "base_url uses plain http to a non-local host (allow_cleartext): prompts and any key are sent unencrypted"
            );
        }
    }
}

/// One line per declared MCP server (never its URL or credential), and a
/// warning for any that sends in the clear beyond loopback.
#[cfg(feature = "mcp")]
fn log_mcp_servers(servers: &McpServers) {
    for server in servers.iter() {
        tracing::info!(
            server = server.slug(),
            trusted = server.is_trusted(),
            "MCP server ready"
        );
        if server.is_cleartext_remote() {
            tracing::warn!(
                server = server.slug(),
                "base_url uses plain http to a non-local host (allow_cleartext): MCP traffic and \
                 any credential are sent unencrypted"
            );
        }
    }
}

/// Logs each provider's prices: their version, or a warning when it has
/// none (every request to it is refused).
fn log_prices(providers: &Providers) {
    for provider in providers.iter() {
        match provider.prices() {
            Some(prices) => tracing::info!(
                provider = provider.slug(),
                catalog = prices.version(),
                "price catalog loaded"
            ),
            None => tracing::warn!(
                provider = provider.slug(),
                "provider has no prices (no catalog, models or default_model): its requests will \
                 be refused"
            ),
        }
    }
}

/// Serves the gateway, and the admin API if configured, until a shutdown
/// signal; then both drain for up to [`shutdown::DRAIN_LIMIT`]. Returns
/// once both servers (with their routers and every sink) are dropped, with
/// the shutdown's clock (started at the signal, even when the drain then
/// fails), so the caller can flush the settlement queue in
/// what is left of [`shutdown::DEADLINE`].
async fn serve_until_stopped(
    listener: TcpListener,
    gateway: axum::Router,
    admin: Option<(TcpListener, axum::Router)>,
    metrics: Option<(TcpListener, axum::Router)>,
    limits: accept::Limits,
    readiness: &Readiness,
) -> (ShutdownClock, anyhow::Result<()>) {
    let (stop, stopping) = watch::channel(false);
    let stopped = |mut stopping: watch::Receiver<bool>| async move {
        let _ = stopping.wait_for(|stop| *stop).await;
    };
    let served = |listener: TcpListener, app: axum::Router, stopping: watch::Receiver<bool>| {
        accept::serve(listener, app, limits, stopped(stopping))
    };
    let gateway = served(listener, gateway, stopping.clone());
    let admin = admin.map(|(listener, app)| served(listener, app, stopping.clone()));
    let metrics = metrics.map(|(listener, app)| served(listener, app, stopping));
    // The accept loops never fail (an accept error is logged and retried);
    // each returns once the signal has drained its connections.
    let mut servers = Box::pin(async move {
        let admin = async {
            if let Some(admin) = admin {
                admin.await;
            }
        };
        let metrics = async {
            if let Some(metrics) = metrics {
                metrics.await;
            }
        };
        tokio::join!(gateway, admin, metrics);
        anyhow::Ok(())
    });

    tokio::select! {
        result = &mut servers => (ShutdownClock::start(), result),
        () = shutdown_signal() => {
            let clock = ShutdownClock::start();
            tracing::info!(
                drain = ?shutdown::DRAIN_LIMIT,
                deadline = ?shutdown::DEADLINE,
                "shutdown signal received, draining"
            );
            readiness.mark_draining();
            let _ = stop.send(true);
            // Each accept loop aborts what is still open at its own drain
            // limit, a moment after `drain_ends`; wait for that, so the
            // aborted requests' records are written before the flush.
            let result = match tokio::time::timeout_at(clock.servers_end(), &mut servers).await {
                Ok(result) => result.context("error during shutdown"),
                Err(_) => {
                    tracing::warn!("drain timed out, closing remaining connections");
                    Ok(())
                }
            };
            (clock, result)
        }
    }
}

/// Binds the admin API's listener. Anything but loopback is reachable from
/// the network, so it gets a warning: put it behind a private network or a
/// proxy with TLS.
async fn admin_listener(admin: &AdminConfig) -> anyhow::Result<TcpListener> {
    let listener = TcpListener::bind(admin.listen_addr)
        .await
        .with_context(|| format!("failed to bind the admin API to {}", admin.listen_addr))?;
    if !admin.listen_addr.ip().is_loopback() {
        tracing::warn!(
            addr = %admin.listen_addr,
            "the admin API listens beyond loopback: keep it on a private network, behind TLS"
        );
    }
    tracing::info!(addr = %admin.listen_addr, "admin API listening");
    Ok(listener)
}

/// Binds the metrics listener. Without a token, anyone who can reach it can
/// read spend by team and model, so beyond loopback it gets a warning.
async fn metrics_listener(metrics: &MetricsConfig) -> anyhow::Result<TcpListener> {
    let listener = TcpListener::bind(metrics.listen_addr)
        .await
        .with_context(|| {
            format!(
                "failed to bind the metrics listener to {}",
                metrics.listen_addr
            )
        })?;
    if !metrics.listen_addr.ip().is_loopback() {
        tracing::warn!(
            addr = %metrics.listen_addr,
            token = metrics.token.is_some(),
            "metrics listen beyond loopback: keep the port private, or set GARMR_METRICS_TOKEN"
        );
    }
    tracing::info!(addr = %metrics.listen_addr, "metrics listening");
    Ok(listener)
}

/// Connects, migrates (unless turned off) and applies the seed file, if any.
async fn open_store(database: &DatabaseConfig) -> anyhow::Result<PgStore> {
    let url = database.url.expose();
    // Config load refused this unless [database] allow_insecure_tls is set.
    if database.is_cleartext_remote() {
        tracing::warn!(
            "DATABASE_URL reaches a non-local server without verified TLS (allow_insecure_tls is \
             set): the password and all data cross the network unprotected; use \
             sslmode=verify-full"
        );
    }
    let settings = PoolSettings {
        max_connections: database.max_connections,
        acquire_timeout: database.connect_timeout,
    };
    let store = PgStore::connect(url, settings)
        .await
        .context("failed to connect to the database")?;
    if database.migrate_on_start {
        store
            .migrate()
            .await
            .context("failed to migrate the database")?;
    }
    if let Some(path) = &database.seed_file {
        apply_seed(&store, path).await?;
    }
    Ok(store)
}

async fn apply_seed(store: &PgStore, path: &Path) -> anyhow::Result<()> {
    // Every start loads and checks the file, so every start warns, even when
    // the seed is then skipped.
    let seed = Seed::load(path).context("failed to load the seed file")?;
    warn_deprecated(seed.deprecations());
    match seed
        .apply(store.pool())
        .await
        .context("failed to apply the seed file")?
    {
        SeedOutcome::Applied(summary) => tracing::info!(
            orgs = summary.orgs,
            teams = summary.teams,
            members = summary.developers,
            memberships = summary.memberships,
            keys = summary.keys,
            budgets = summary.budgets,
            policies = summary.policies,
            price_overrides = summary.price_overrides,
            "seed file applied"
        ),
        SeedOutcome::Skipped => {
            tracing::info!("seed file skipped: the database already has orgs");
        }
    }
    Ok(())
}

/// Resolves on Ctrl-C (local runs) or SIGTERM (Cloud Run, Kubernetes, Docker).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

#[cfg(all(test, feature = "mcp"))]
mod tests {
    use std::time::Duration;

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use garmr::{
        config::ALLOW_EPHEMERAL_ENV,
        control::{GrantPrincipal, McpGrants},
        identity::Identity,
        mcp::grants::{McpTarget, Target},
        record::{
            UsageRecord,
            outbox::{Completed, Consumer},
        },
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    struct Discard;

    impl Consumer for Discard {
        fn name(&self) -> &'static str {
            "discard"
        }

        fn consume(&self, _event: &Completed) {}
    }

    #[tokio::test]
    async fn startup_outbox_wires_tool_labels_for_configured_mcp_servers_onto_metrics() {
        // Arrange: parse a real config with [[mcp_servers]] and [metrics],
        // build McpServers and the real startup outbox + metrics_app.
        let config = Config::parse(
            r#"
[metrics]

[[mcp_servers]]
slug = "search"
base_url = "https://search.internal/mcp"
"#,
            |name| (name == ALLOW_EPHEMERAL_ENV).then(|| "1".to_owned()),
        )
        .expect("valid config");
        let providers =
            Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers");
        let mcp_servers = McpServers::from_config(&config.mcp_servers).expect("mcp servers");
        let org_id = Uuid::from_u128(1);
        let team_id = Uuid::from_u128(2);
        let developer_id = Uuid::from_u128(3);
        let key_id = Uuid::from_u128(4);
        let identity = Arc::new(Identity {
            org_id,
            org: "acme".into(),
            team_id,
            team: "payments".into(),
            developer_id,
            developer: "alice".into(),
            membership_id: Uuid::from_u128(5),
            key_id,
            key_label: "dev".into(),
        });
        let mut grants = McpGrants::new();
        grants.push(
            GrantPrincipal::Org { org_id },
            Some("g1".into()),
            Target::Mcp(McpTarget::tool("search", "web")),
        );
        let cache = Arc::new(ControlCache::new(
            ControlSnapshot::default().with_mcp_grants(grants),
        ));
        let metrics = Arc::new(Metrics::new(false));
        let sink = outbox(
            Arc::new(Discard),
            Some(&metrics),
            &providers,
            &mcp_servers,
            &cache,
            None,
        );
        let app = metrics_app(
            &config,
            Some(&metrics),
            None,
            &cache,
            StoreMode::Ephemeral,
            None,
        )
        .expect("metrics router");

        // Act: deliver a forwarded tool call and scrape /metrics through the
        // real startup metrics router.
        sink.deliver(&Completed::tool_call(UsageRecord {
            request_id: "req_mcp_1".into(),
            identity,
            provider: Some("search".into()),
            model: Some("web".into()),
            alias: None,
            response_model: None,
            status: Some(StatusCode::OK),
            upstream_status: Some(StatusCode::OK),
            stream: false,
            usage: None,
            outcome: None,
            body_end: None,
            usage_uncertain: false,
            latency: Duration::from_millis(12),
            admission: None,
            upstream_request_id: None,
            decisions: Vec::new(),
        }));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let text = String::from_utf8_lossy(&bytes);

        // Assert
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(
            text.contains(
                "garmr_tool_calls_total{server=\"search\",status=\"200\",team=\"payments\",tool=\"web\"} 1\n"
            ),
            "{text}"
        );
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
        type Writer = LogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            LogWriter(Arc::clone(&self.0))
        }
    }

    #[test]
    fn startup_mcp_logging_warns_on_cleartext_remote_server_without_echoing_url_or_secret() {
        // Arrange
        const MCP_SECRET: &str = "mcp-startup-secret-value-99";
        let config = Config::parse(
            r#"
[[mcp_servers]]
slug = "secure"
base_url = "https://mcp-secure.internal/v1"
credential_env = "SECURE_MCP_TOKEN"

[[mcp_servers]]
slug = "loopback"
base_url = "http://127.0.0.1:9001/mcp"

[[mcp_servers]]
slug = "remote-plain"
base_url = "http://mcp-plain.internal:8080/mcp"
credential_env = "PLAIN_MCP_TOKEN"
allow_cleartext = true
"#,
            |name| match name {
                ALLOW_EPHEMERAL_ENV => Some("1".to_owned()),
                "SECURE_MCP_TOKEN" | "PLAIN_MCP_TOKEN" => Some(MCP_SECRET.to_owned()),
                _ => None,
            },
        )
        .expect("valid config");
        let mcp_servers = McpServers::from_config(&config.mcp_servers).expect("mcp servers");
        let buffer = LogBuffer::default();
        let subscriber = fmt()
            .json()
            .with_max_level(tracing::Level::INFO)
            .with_writer(buffer.clone())
            .finish();

        // Act
        tracing::subscriber::with_default(subscriber, || {
            log_mcp_servers(&mcp_servers);
        });
        let logs = String::from_utf8(buffer.0.lock().expect("lock").clone()).expect("utf8 logs");

        // Assert: remote cleartext server gets a WARN naming only its slug.
        let warn_lines: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("\"level\":\"WARN\""))
            .collect();
        assert_eq!(warn_lines.len(), 1, "expected 1 WARN line, got:\n{logs}");
        assert!(
            warn_lines[0].contains("remote-plain")
                && warn_lines[0].contains("plain http")
                && warn_lines[0].contains("allow_cleartext"),
            "unexpected warning line: {}",
            warn_lines[0]
        );
        // Assert: HTTPS and loopback HTTP servers do not warn.
        assert!(
            !warn_lines[0].contains("secure") && !warn_lines[0].contains("loopback"),
            "{}",
            warn_lines[0]
        );
        // Assert: no log line ever prints a URL or secret.
        for forbidden in [
            MCP_SECRET,
            "https://mcp-secure.internal/v1",
            "mcp-secure.internal",
            "http://127.0.0.1:9001/mcp",
            "127.0.0.1:9001",
            "http://mcp-plain.internal:8080/mcp",
            "mcp-plain.internal",
        ] {
            assert!(!logs.contains(forbidden), "logged {forbidden}:\n{logs}");
        }
    }
}
