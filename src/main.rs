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
    AppState, build_app,
    cli::{Command, USAGE, parse_args},
    config::Config,
    identity::ConfigKeyStore,
    keygen::{GeneratedKey, keygen_output},
    logging::log_filter,
    proxy::{Upstream, is_cleartext_remote},
};
use tokio::sync::Notify;
use tracing_subscriber::{EnvFilter, fmt};

const CONFIG_PATH_ENV: &str = "GATEWAY_CONFIG";
const DEFAULT_CONFIG_PATH: &str = "config/gateway.toml";
/// Exit status for bad command-line usage (BSD `EX_USAGE`).
const USAGE_ERROR: u8 = 64;
/// How long open requests (including streams) may finish after a shutdown
/// signal. Kept under the 10s grace period that `docker stop` (and most
/// orchestrators) allow before force-killing the container.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);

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
    if config.keys.is_empty() {
        tracing::warn!("no gateway keys configured: every request will be rejected");
    }

    if is_cleartext_remote(&config.upstream.base_url) {
        tracing::warn!(
            "upstream.base_url uses plain http to a non-local host: the Anthropic key is sent unencrypted"
        );
    }

    let listener = tokio::net::TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("failed to bind {}", config.listen_addr))?;
    tracing::info!(addr = %config.listen_addr, keys = config.keys.len(), "gateway listening");

    let upstream = Arc::new(Upstream::new(&config.upstream).context("failed to set up upstream")?);
    let state = AppState::new(Arc::new(ConfigKeyStore::new(&config.keys)), upstream);
    let stop_accepting = Arc::new(Notify::new());
    let app = build_app(state).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, app).with_graceful_shutdown({
        let stop_accepting = Arc::clone(&stop_accepting);
        async move { stop_accepting.notified().await }
    });
    let mut server = std::pin::pin!(server.into_future());

    tokio::select! {
        result = &mut server => return result.context("server error"),
        () = shutdown_signal() => {}
    }

    tracing::info!(timeout = ?SHUTDOWN_DRAIN_TIMEOUT, "shutdown signal received, draining");
    stop_accepting.notify_one();
    match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, server).await {
        Ok(result) => result.context("server error during shutdown"),
        Err(_) => {
            tracing::warn!("drain timed out, closing remaining connections");
            Ok(())
        }
    }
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
