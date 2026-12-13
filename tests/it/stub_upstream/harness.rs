//! Spawns `scripts/stub-upstream.py` and the real `garmr` binary in front
//! of it, as the first-run check and the benchmark do.

use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const STUB_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/stub-upstream.py");
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
/// What the stub prints first, before the port.
const LISTENING_PREFIX: &str = "stub-upstream listening on 127.0.0.1:";
/// A key no real provider issues: the stub never checks it.
pub const STUB_PROVIDER_KEY: &str = "sk-ant-stub-not-a-real-key";

/// True if `python3` runs here; the tests skip, saying so, if not.
pub fn python3_available() -> bool {
    let found = Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !found {
        eprintln!("SKIPPED: python3 is not installed, so scripts/stub-upstream.py cannot run");
    }
    found
}

/// True if `python3` runs here and has `tomllib` (3.11 or later), which the
/// stub's `--scenario` needs; the tests skip, saying so, if not.
pub fn python3_reads_toml() -> bool {
    if !python3_available() {
        return false;
    }
    let found = Command::new("python3")
        .args(["-I", "-c", "import tomllib"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !found {
        eprintln!("SKIPPED: python3 has no tomllib (3.11 or later), which --scenario needs");
    }
    found
}

/// Runs the stub with `args`, which must make it refuse to start, and
/// returns its exit status and stderr. Fails the test if it starts.
pub fn stub_refusal(args: &[&str]) -> (ExitStatus, String) {
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(STUB_SCRIPT)
        .args(["--port", "0"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("stub starts");
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("wait") {
            let mut stderr = String::new();
            std::io::Read::read_to_string(
                child.stderr.as_mut().expect("stderr piped"),
                &mut stderr,
            )
            .expect("stderr");
            return (status, stderr);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the stub started with {args:?}; it should have refused");
        }
        std::thread::sleep(POLL);
    }
}

/// A child process killed on drop, so a failing test leaves nothing behind.
pub struct Running {
    child: Option<Child>,
}

impl Running {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    /// Sends SIGTERM and waits for the process to exit.
    pub fn terminate(mut self) -> ExitStatus {
        let mut child = self.child.take().expect("still running");
        let sent = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(sent.success(), "SIGTERM delivered");
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().expect("wait") {
                return status;
            }
            assert!(Instant::now() < deadline, "exited within {EXIT_TIMEOUT:?}");
            std::thread::sleep(POLL);
        }
    }

    pub fn stdout(&mut self) -> ChildStdout {
        self.child
            .as_mut()
            .and_then(|child| child.stdout.take())
            .expect("stdout piped")
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The stub on a port of its choosing, with its stdout and stderr in
/// `log` (so a test can check what it logged).
pub fn spawn_stub(log: &Path, extra_args: &[&str]) -> (Running, u16) {
    let stderr = std::fs::File::create(log).expect("stub log");
    let child = Command::new("python3")
        .arg("-I")
        .arg(STUB_SCRIPT)
        .args(["--port", "0"])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .expect("stub starts");
    let mut running = Running::new(child);
    let mut first = String::new();
    BufReader::new(running.stdout())
        .read_line(&mut first)
        .expect("stub prints its address");
    let port = first
        .trim()
        .strip_prefix(LISTENING_PREFIX)
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("unexpected first line from the stub: {first:?}"));
    (running, port)
}

/// A port nothing listens on right now, for a listener bound a moment
/// later: a tiny race. The gateway's own port is 0 instead (see
/// [`wait_ready`]), since that is the one requests go to.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port")
        .port()
}

/// The URL of `database` on the server `DATABASE_URL` names.
pub fn database_url(database: &str) -> String {
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set; see CLAUDE.md");
    let (without_query, query) = match base.split_once('?') {
        Some((url, query)) => (url, format!("?{query}")),
        None => (base.as_str(), String::new()),
    };
    let (server, _) = without_query.rsplit_once('/').expect("URL has a path");
    format!("{server}/{database}{query}")
}

/// A config with `anthropic` and `openai` (on its built-in catalog), both
/// pointing at the stub, and Postgres with `seed`.
/// The gateway listens on port 0: [`wait_ready`] reads the port it bound.
pub fn write_config(dir: &Path, stub_port: u16, seed: &str) -> PathBuf {
    let seed_path = dir.join("seed.toml");
    std::fs::write(&seed_path, seed).expect("seed written");
    let config = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "http://127.0.0.1:{stub_port}"
catalog = "anthropic"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "http://127.0.0.1:{stub_port}/v1"
catalog = "openai"

[database]
seed_file = "{seed}"
"#,
        seed = seed_path.display()
    );
    let config_path = dir.join("garmr.toml");
    std::fs::write(&config_path, config).expect("config written");
    config_path
}

/// The gateway binary, with only the variables it needs (never a real
/// provider key from the environment; under coverage, where to write its
/// profile), logging to `log`.
pub fn spawn_gateway(config: &Path, database_url: &str, log: &Path) -> Running {
    spawn_gateway_with(config, database_url, log, &[])
}

/// [`spawn_gateway`], plus the variables in `extra` (an admin token, say).
pub fn spawn_gateway_with(
    config: &Path,
    database_url: &str,
    log: &Path,
    extra: &[(&str, &str)],
) -> Running {
    let stdout = std::fs::File::create(log).expect("gateway log");
    let stderr = stdout.try_clone().expect("gateway log");
    let child = Command::new(env!("CARGO_BIN_EXE_garmr"))
        .env_clear()
        .envs(crate::common::coverage::llvm_profile_file())
        .env("GARMR_CONFIG", config)
        .env("DATABASE_URL", database_url)
        .env("ANTHROPIC_API_KEY", STUB_PROVIDER_KEY)
        .env("RUST_LOG", "info")
        .envs(extra.iter().copied())
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .expect("gateway starts");
    Running::new(child)
}

/// The port the gateway logging to `log` bound, read from its startup
/// banner (it prints the bound address only once it is ready), then
/// checked with `GET /healthz`. Configs give the gateway port 0, so the
/// system picks a port nobody else holds: a port chosen in advance could be
/// taken by another test's gateway in between, and this test's requests
/// would then reach that gateway (and fail its key check with a 401).
/// Panics with the log if the banner or the health check doesn't come.
pub async fn wait_ready(client: &reqwest::Client, log: &Path) -> u16 {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let port = loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if let Some(port) = banner_port(&text) {
            break port;
        }
        if Instant::now() >= deadline {
            panic!("the gateway printed no banner; its log:\n{text}");
        }
        tokio::time::sleep(POLL).await;
    };
    let url = format!("http://127.0.0.1:{port}/healthz");
    while Instant::now() < deadline {
        if let Ok(response) = client.get(&url).send().await
            && response.status().is_success()
        {
            return port;
        }
        tokio::time::sleep(POLL).await;
    }
    let log = std::fs::read_to_string(log).unwrap_or_default();
    panic!("the gateway did not become healthy; its log:\n{log}");
}

/// The port in the banner's first line, `garmr <version> listening on
/// http://127.0.0.1:<port>`.
fn banner_port(log: &str) -> Option<u16> {
    log.lines().find_map(|line| {
        let (_, address) = line.split_once(" listening on http://127.0.0.1:")?;
        address.trim().parse().ok()
    })
}

/// A fresh directory under the system temp dir.
pub fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("garmr-stub-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[cfg(test)]
mod tests {
    use super::banner_port;

    #[test]
    fn the_banner_port_is_read_from_its_first_line_among_log_lines() {
        let log = "{\"level\":\"INFO\",\"fields\":{\"message\":\"config file loaded\"}}\n\
                   garmr 0.1.0 listening on http://127.0.0.1:41234\n  store      durable\n";

        assert_eq!(banner_port(log), Some(41234));
        assert_eq!(banner_port("no banner yet\n"), None);
    }
}
