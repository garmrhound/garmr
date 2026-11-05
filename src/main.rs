use std::{
    ffi::OsString,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use garmr::{
    AppState,
    admin::seed::{Seed, SeedOutcome},
    build_app,
    cli::{Command, USAGE, parse_args},
    config::{Config, DatabaseConfig},
    control::ControlCache,
    keygen::{GeneratedKey, keygen_output},
    logging::log_filter,
    pricing::Catalog,
    proxy::{Upstream, is_cleartext_remote},
    store::{self, Outage, PgBudgetGate, PgStore, PoolSettings, Refresher, ledger},
};
use tokio::sync::Notify;
use tracing_subscriber::{EnvFilter, fmt};

const CONFIG_PATH_ENV: &str = "GATEWAY_CONFIG";
const DEFAULT_CONFIG_PATH: &str = "config/gateway.toml";
/// Exit status for bad command-line usage (BSD `EX_USAGE`).
const USAGE_ERROR: u8 = 64;
/// How long open requests (including streams) may finish after a shutdown
/// signal, then how long queued settlements may take to write. Together
/// under the 10s grace period that `docker stop` (and most orchestrators)
/// allow before force-killing the container.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(7);
const SETTLE_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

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
        Ok(Command::Keygen) => keygen(),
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

    let config_path = std::env::var(CONFIG_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_CONFIG_PATH));

    match run(&config_path).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "gateway stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run(config_path: &Path) -> anyhow::Result<()> {
    let config = Config::load(config_path).context("failed to load configuration")?;
    if is_cleartext_remote(&config.upstream.base_url) {
        tracing::warn!(
            "upstream.base_url uses plain http to a non-local host: the Anthropic key is sent unencrypted"
        );
    }

    let catalog = Arc::new(Catalog::built_in().context("the built-in price catalog is invalid")?);
    tracing::info!(
        provider = catalog.provider(),
        catalog = catalog.version(),
        "price catalog loaded"
    );

    // Any failure here exits non-zero: never serve with an unknown key set.
    let store = open_store(&config.database).await?;
    let snapshot = store
        .load_snapshot(&catalog)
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
        Arc::clone(&catalog),
        config.database.refresh_interval,
    );
    // The spend counters in memory, used to admit while Postgres is down.
    let outage = Outage::load(&store, config.database.outage_buffer_entries)
        .await
        .context("failed to load the spend counters from the database")?;
    let budget = Arc::new(PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        config.budget.default_server_tool_uses,
        config.database.reserve_timeout,
        Arc::clone(&outage),
    ));

    let listener = tokio::net::TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("failed to bind {}", config.listen_addr))?;
    tracing::info!(addr = %config.listen_addr, keys, "gateway listening");

    let upstream = Arc::new(Upstream::new(&config.upstream).context("failed to set up upstream")?);
    let (sink, writer) = ledger(store.clone(), config.database.settle_queue_entries, outage);
    let state = AppState::new(cache, upstream, budget).with_usage_sink(Arc::new(sink));
    let stop_accepting = Arc::new(Notify::new());
    let app = build_app(state).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, app).with_graceful_shutdown({
        let stop_accepting = Arc::clone(&stop_accepting);
        async move { stop_accepting.notified().await }
    });
    // Boxed, so it can be dropped (with the router and every sink) before
    // the settlement queue is flushed.
    let mut server = Box::pin(server.into_future());

    let served = tokio::select! {
        result = &mut server => result.context("server error"),
        () = shutdown_signal() => {
            tracing::info!(timeout = ?SHUTDOWN_DRAIN_TIMEOUT, "shutdown signal received, draining");
            stop_accepting.notify_one();
            match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut server).await {
                Ok(result) => result.context("server error during shutdown"),
                Err(_) => {
                    tracing::warn!("drain timed out, closing remaining connections");
                    Ok(())
                }
            }
        }
    };
    // The writer stops taking settlements, then drains what is queued.
    // Connection tasks the drain cut short may still hold a sink; anything
    // they record from now on is refused and logged for replay.
    drop(server);
    writer.finish(SETTLE_FLUSH_TIMEOUT).await;
    served
}

/// Connects, migrates (unless turned off) and applies the seed file, if any.
async fn open_store(database: &DatabaseConfig) -> anyhow::Result<PgStore> {
    let url = database.url.expose();
    if store::is_cleartext_remote(url) {
        tracing::warn!(
            "DATABASE_URL reaches a non-local server without requiring TLS: add sslmode=verify-full"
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
    let seed = Seed::load(path).context("failed to load the seed file")?;
    match seed
        .apply(store.pool())
        .await
        .context("failed to apply the seed file")?
    {
        SeedOutcome::Applied(summary) => tracing::info!(
            orgs = summary.orgs,
            teams = summary.teams,
            developers = summary.developers,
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
