//! Real-binary startup wiring for MCP (milestone 17, issue #165):
//! `main.rs` must wire `McpServers::from_config(&config.mcp_servers)` into
//! `AdminState` and `ToolLabels` into `MetricsSink`.

use std::{
    io::Read,
    net::TcpListener as StdListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::PgPool;

use crate::common;

const ADMIN_TOKEN: &str = "test-admin-token-0123456789abcdef-0123";
const METRICS_TOKEN: &str = "metrics-token-0123456789abcdef-0123456789";

struct Gateway {
    child: Child,
    port: u16,
    stdout: Option<JoinHandle<String>>,
    stderr: Option<JoinHandle<String>>,
}

impl Gateway {
    fn start(config: &str, vars: &[(&str, &str)]) -> Self {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("garmr-mcp-startup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file: PathBuf = dir.join("garmr.toml");
        std::fs::write(&file, config).expect("config file");
        let mut command = Command::new(env!("CARGO_BIN_EXE_garmr"));
        command
            .current_dir(&dir)
            .env_clear()
            .envs(common::coverage::llvm_profile_file())
            .env("GARMR_CONFIG", &file)
            .env("GARMR_LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .env("GARMR_METRICS_TOKEN", METRICS_TOKEN)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in vars {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("garmr starts");
        let stdout = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
        });
        let stderr = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
        });
        Self {
            child,
            port,
            stdout,
            stderr,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn ready(&mut self) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("wait") {
                let stdout = self
                    .stdout
                    .take()
                    .map(|h| h.join().unwrap_or_default())
                    .unwrap_or_default();
                let stderr = self
                    .stderr
                    .take()
                    .map(|h| h.join().unwrap_or_default())
                    .unwrap_or_default();
                panic!("garmr exited early: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}");
            }
            if client.get(self.url("/healthz")).send().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("garmr never became ready");
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn url_of(pool: &PgPool) -> String {
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .expect("current_database");
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set; see CLAUDE.md");
    let (without_query, query) = match base.split_once('?') {
        Some((url, query)) => (url, format!("?{query}")),
        None => (base.as_str(), String::new()),
    };
    let (server, _) = without_query.rsplit_once('/').expect("URL has a path");
    format!("{server}/{database}{query}")
}

fn free_port() -> u16 {
    StdListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("a free port")
}

#[sqlx::test]
async fn the_binary_lists_configured_mcp_servers_from_admin_api(pool: PgPool) {
    // Arrange: real durable binary with a declared [[mcp_servers]] entry.
    let url = url_of(&pool).await;
    let config = r#"
[server]
single_port = true

[admin]

[metrics]

[database]

[[mcp_servers]]
slug = "search"
base_url = "https://search.internal/mcp"
"#;
    let mut gateway = Gateway::start(
        config,
        &[("DATABASE_URL", &url), ("GARMR_ADMIN_TOKEN", ADMIN_TOKEN)],
    );
    gateway.ready().await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");

    // Act
    let response = client
        .get(gateway.url("/admin/v1/mcp/servers"))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .expect("admin servers call");
    let status = response.status();
    let body: Value = response.json().await.expect("json body");

    // Assert
    assert_eq!(status, StatusCode::OK, "{body}");
    let servers = body["data"].as_array().expect("data array");
    assert_eq!(servers.len(), 1, "{body}");
    assert_eq!(servers[0]["slug"], "search", "{body}");
    assert_eq!(servers[0]["path"], "/mcp/search", "{body}");
    assert_eq!(servers[0]["trusted"], false, "{body}");
}
