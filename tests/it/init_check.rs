//! `garmr init`, `check` and `version`, through the real binary: exit
//! codes, what goes to stdout and stderr, and that `init`'s file passes
//! `check`. Also that the starter's commented providers parse once
//! uncommented, as `example_config` does for the example.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use garmr::{
    cli::init::STARTER_CONFIG,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    provider::WireFormat,
};

use crate::common::coverage;

const ANTHROPIC_KEY: &str = "sk-ant-integration-secret";
const DATABASE_URL: &str =
    "postgres://garmr:integration-secret@db.internal/garmr?sslmode=verify-full";

/// A fresh, empty directory for one test.
fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("garmr-cli-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    dir
}

/// Runs the binary in `dir` with only `env` set (and, under coverage, where
/// to write its profile).
fn garmr(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_garmr"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[test]
fn init_writes_garmr_toml_and_its_output_passes_check() {
    // Arrange
    let dir = scratch();
    let env = [
        (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
        (DATABASE_URL_ENV, DATABASE_URL),
    ];

    // Act
    let init = garmr(&dir, &["init"], &[]);
    let check = garmr(&dir, &["check", "--config", "garmr.toml"], &env);

    // Assert
    assert!(init.status.success(), "{}", text(&init.stderr));
    assert!(text(&init.stdout).contains("garmr check --config garmr.toml"));
    assert_eq!(
        std::fs::read_to_string(dir.join("garmr.toml")).unwrap(),
        STARTER_CONFIG
    );
    let report = text(&check.stdout);
    assert!(check.status.success(), "{}", text(&check.stderr));
    assert!(report.starts_with("configuration is valid\n"), "{report}");
    assert!(report.contains("claude-fable-5-1"), "{report}");
    for secret in [ANTHROPIC_KEY, DATABASE_URL, "integration-secret"] {
        assert!(!report.contains(secret), "{report}");
    }
}

#[test]
fn the_check_line_init_prints_passes_as_printed() {
    // Arrange: run init, then take the check line it suggests, with only
    // the provider key exported (no DATABASE_URL), as a newcomer would.
    let dir = scratch();
    let init = garmr(&dir, &["init"], &[]);
    assert!(init.status.success(), "{}", text(&init.stderr));
    let stdout = text(&init.stdout);
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|line| line.contains("garmr check"))
        .unwrap_or_else(|| panic!("no check line in: {stdout}"));
    let mut env = vec![(ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY)];
    let mut words = line.split_whitespace().peekable();
    while let Some((name, value)) = words.peek().and_then(|word| word.split_once('=')) {
        env.push((name, value));
        words.next();
    }
    let args: Vec<&str> = words.collect();
    assert_eq!(args.first(), Some(&"garmr"), "{line}");

    // Act
    let check = garmr(&dir, &args[1..], &env);

    // Assert
    assert!(check.status.success(), "{line}: {}", text(&check.stderr));
    assert!(text(&check.stdout).starts_with("configuration is valid\n"));
}

#[test]
fn init_refuses_to_overwrite_and_exits_1() {
    // Arrange
    let dir = scratch();
    std::fs::write(dir.join("mine.toml"), "kept").unwrap();

    // Act
    let output = garmr(&dir, &["init", "--path", "mine.toml"], &[]);

    // Assert
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("never overwrites"),
        "{}",
        text(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.join("mine.toml")).unwrap(),
        "kept"
    );
}

#[test]
fn check_exits_1_on_an_invalid_config_without_echoing_it() {
    // Arrange
    let dir = scratch();
    std::fs::write(
        dir.join("bad.toml"),
        "[server]\nlisten_addr = \"sk-ant-oops\"\n",
    )
    .unwrap();

    // Act
    let output = garmr(&dir, &["check", "--config", "bad.toml"], &[]);

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.starts_with("garmr check: invalid configuration"),
        "{stderr}"
    );
    assert!(!stderr.contains("sk-ant-oops"), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn check_exits_1_when_a_named_key_is_missing() {
    // Arrange
    let dir = scratch();
    assert!(garmr(&dir, &["init"], &[]).status.success());

    // Act
    let output = garmr(
        &dir,
        &["check", "--config", "garmr.toml"],
        &[(DATABASE_URL_ENV, DATABASE_URL)],
    );

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains(ANTHROPIC_API_KEY_ENV), "{stderr}");
    assert!(!stderr.contains("integration-secret"), "{stderr}");
}

#[test]
fn check_exits_1_for_a_remote_database_without_verified_tls_and_echoes_no_part_of_it() {
    // Arrange: DATABASE_URL alone (no file) reaches a remote server in plain text.
    let dir = scratch();
    let url = "postgres://garmr:integration-secret@pg.recognisable-host.example/garmr";

    // Act
    let output = garmr(&dir, &["check"], &[(DATABASE_URL_ENV, url)]);

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.starts_with("garmr check: invalid configuration"),
        "{stderr}"
    );
    assert!(stderr.contains("verified TLS"), "{stderr}");
    assert!(stderr.contains("allow_insecure_tls"), "{stderr}");
    for part in ["integration-secret", "recognisable-host"] {
        assert!(!stderr.contains(part), "{stderr}");
    }
    assert!(output.stdout.is_empty());
}

#[test]
fn check_exits_1_for_a_database_url_it_cannot_read() {
    // Arrange: not a URL at all; `serve` would only fail later, at connect.
    let dir = scratch();

    // Act
    let output = garmr(&dir, &["check"], &[(DATABASE_URL_ENV, "not a url")]);

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.contains("not a valid Postgres connection URL"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn check_passes_with_the_opt_out_in_the_file_and_warns() {
    // Arrange
    let dir = scratch();
    std::fs::write(
        dir.join("garmr.toml"),
        "[database]\nallow_insecure_tls = true\n",
    )
    .unwrap();
    let url = "postgres://garmr:integration-secret@pg.recognisable-host.example/garmr";

    // Act
    let output = garmr(
        &dir,
        &["check", "--config", "garmr.toml"],
        &[(DATABASE_URL_ENV, url)],
    );

    // Assert
    let report = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(report.contains("verified TLS"), "{report}");
    for part in ["integration-secret", "recognisable-host"] {
        assert!(!report.contains(part), "{report}");
    }
}

#[test]
fn a_file_holding_only_the_opt_out_drops_the_openai_provider_the_environment_alone_adds() {
    // Arrange: the migration the CHANGELOG describes. A durable setup with no
    // file gets `openai` from OPENAI_API_KEY; adding a file for the opt-out
    // means listing the provider in it. (A loopback URL, so no opt-out is
    // needed here and the two runs differ only in the file.)
    let dir = scratch();
    std::fs::write(
        dir.join("garmr.toml"),
        "[database]\nallow_insecure_tls = true\n",
    )
    .unwrap();
    let env = [
        ("OPENAI_API_KEY", "sk-openai-integration"),
        (DATABASE_URL_ENV, "postgres://garmr@127.0.0.1/garmr"),
    ];

    // Act
    let without_file = garmr(&dir, &["check"], &env);
    let with_file = garmr(&dir, &["check", "--config", "garmr.toml"], &env);

    // Assert
    let routed = text(&without_file.stdout);
    let dropped = text(&with_file.stdout);
    assert!(
        without_file.status.success(),
        "{}",
        text(&without_file.stderr)
    );
    assert!(with_file.status.success(), "{}", text(&with_file.stderr));
    assert!(routed.contains("/v1/chat/completions"), "{routed}");
    assert!(!dropped.contains("/v1/chat/completions"), "{dropped}");
    assert!(dropped.contains("no provider is configured"), "{dropped}");
}

#[test]
fn check_without_a_flag_reads_the_file_serve_would() {
    // Arrange: no GARMR_CONFIG and no config/gateway.toml in the directory.
    let dir = scratch();

    // Act
    let output = garmr(&dir, &["check"], &[]);

    // Assert
    let report = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        report.contains("none (every setting defaulted)"),
        "{report}"
    );
    assert!(report.contains("ephemeral"), "{report}");
}

#[test]
fn version_prints_the_crate_version_and_catalogs() {
    // Act
    let output = garmr(&scratch(), &["version"], &[]);

    // Assert
    let stdout = text(&output.stdout);
    assert!(output.status.success());
    assert!(
        stdout.starts_with(&format!("garmr {}\n", env!("CARGO_PKG_VERSION"))),
        "{stdout}"
    );
    assert!(stdout.contains("commit"), "{stdout}");
    assert!(stdout.contains("anthropic"), "{stdout}");
    assert!(stdout.contains("openai"), "{stdout}");
}

#[test]
fn a_bad_option_is_a_usage_error() {
    // Act
    let output = garmr(&scratch(), &["init", "--force"], &[]);

    // Assert
    assert_eq!(output.status.code(), Some(64));
    assert!(text(&output.stderr).contains("--force"));
}

fn env(name: &str) -> Option<String> {
    match name {
        ANTHROPIC_API_KEY_ENV => Some(ANTHROPIC_KEY.to_owned()),
        "OPENAI_API_KEY" => Some("sk-openai-integration".to_owned()),
        DATABASE_URL_ENV => Some(DATABASE_URL.to_owned()),
        _ => None,
    }
}

#[test]
fn the_starters_commented_providers_parse_once_uncommented() {
    // Arrange
    let source = STARTER_CONFIG;
    for slug in ["openai", "ollama"] {
        let marker = format!("# [[providers]]\n# slug = \"{slug}\"");
        assert!(source.contains(&marker), "no commented {slug} entry");
    }
    let source = with_block_uncommented_in(source);

    // Act
    let config = Config::parse(&source, env).unwrap();

    // Assert
    let slugs: Vec<_> = config.providers.iter().map(|p| p.slug.as_str()).collect();
    assert_eq!(slugs, ["openai", "ollama"]);
    assert!(
        config
            .providers
            .iter()
            .all(|provider| provider.upstream.format == WireFormat::OpenAiChat)
    );
    let ollama = &config.providers[1];
    assert!(ollama.quirks.ollama_names);
    assert!(ollama.models.contains_key("llama3.1:latest"));
}

/// Every commented `[[providers]]` block in `source`, uncommented.
fn with_block_uncommented_in(source: &str) -> String {
    let first = "# [[providers]]";
    let mut in_block = false;
    source
        .lines()
        .map(|line| {
            in_block = line == first || (in_block && line.starts_with("# "));
            if in_block {
                line.trim_start_matches("# ")
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Two callouts: one signed and remote, one unsigned beyond loopback with
/// the opt-out. The URLs and the secret are recognisable, so the tests can
/// show none of them is printed.
const CALLOUTS: &str = r#"
[[extensions]]
name = "office-hours"
slot = "policy"
url = "https://policy.recognisable-host.example/tenant-token/check"
timeout_ms = 50
data_classification = "identity"
capabilities = ["read_identity"]
signing_secret_env = "OFFICE_HOURS_SIGNING_SECRET"

[[extensions]]
name = "model-ban"
slot = "policy"
url = "https://ban.recognisable-host.example/check"
timeout_ms = 20
on_failure = "skip"
allow_unauthenticated = true
"#;
const SIGNING_SECRET: &str = "callout-signing-secret-0123456789abcdef";

fn callout_env() -> [(&'static str, &'static str); 3] {
    [
        (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
        ("OFFICE_HOURS_SIGNING_SECRET", SIGNING_SECRET),
        ("GARMR_ALLOW_EPHEMERAL", "1"),
    ]
}

#[test]
fn check_lists_each_callout_and_warns_about_an_unauthenticated_one() {
    // Arrange
    let dir = scratch();
    std::fs::write(dir.join("garmr.toml"), CALLOUTS).unwrap();

    // Act
    let output = garmr(&dir, &["check", "--config", "garmr.toml"], &callout_env());

    // Assert
    let report = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(report.contains("\ncallouts\n"), "{report}");
    let office = report
        .lines()
        .find(|line| line.trim_start().starts_with("office-hours"))
        .unwrap_or_else(|| panic!("{report}"));
    for column in [
        "policy",
        "identity",
        "read_identity",
        "deny",
        "50 ms",
        "signed",
    ] {
        assert!(office.contains(column), "{column}: {office}");
    }
    assert!(
        report.contains(
            "callout model-ban is beyond loopback and neither signs its calls nor presents a \
             client certificate (allow_unauthenticated is set): anyone who can reach it can make \
             calls that look like Garmr's"
        ),
        "{report}"
    );
    assert!(!report.contains("serve will not start"), "{report}");
    for part in ["recognisable-host", "tenant-token", SIGNING_SECRET] {
        assert!(!report.contains(part), "{part}: {report}");
    }
}

#[test]
fn serve_starts_with_callouts_and_lists_them_in_its_banner() {
    // Arrange
    let dir = scratch();
    std::fs::write(dir.join("garmr.toml"), CALLOUTS).unwrap();
    let mut env = callout_env().to_vec();
    env.push(("GARMR_CONFIG", "garmr.toml"));
    env.push(("GARMR_LISTEN_ADDR", "127.0.0.1:0"));

    // Act: read stderr until the banner's callouts line, then stop it.
    let mut child = Command::new(env!("CARGO_BIN_EXE_garmr"))
        .arg("serve")
        .current_dir(&dir)
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .envs(env.iter().copied())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (lines, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut logs = String::new();
    let mut banner = None;
    while std::time::Instant::now() < deadline {
        match seen.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(line) => {
                logs.push_str(&line);
                logs.push('\n');
                if line.trim_start().starts_with("callouts") {
                    banner = Some(line);
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();

    // Assert
    let banner = banner.unwrap_or_else(|| panic!("no callouts line in the banner: {logs}"));
    assert!(banner.contains("office-hours (policy"), "{banner}");
    assert!(banner.contains("model-ban (policy"), "{banner}");
    assert!(!logs.contains("not called yet"), "{logs}");
    for part in ["recognisable-host", "tenant-token", SIGNING_SECRET] {
        assert!(!logs.contains(part), "{part}: {logs}");
    }
}

#[cfg(feature = "mcp")]
#[test]
fn check_lists_declared_mcp_servers_without_echoing_urls_or_secrets() {
    // Arrange
    const MCP_SECRET: &str = "mcp-cli-secret-value-42";
    let dir = scratch();
    std::fs::write(
        dir.join("garmr.toml"),
        "[[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n\
         trusted = true\n\n\
         [[mcp_servers]]\n\
         slug = \"files\"\n\
         base_url = \"http://127.0.0.1:9091/mcp\"\n",
    )
    .unwrap();
    let env = [
        (DATABASE_URL_ENV, DATABASE_URL),
        ("SEARCH_MCP_TOKEN", MCP_SECRET),
    ];

    // Act
    let output = garmr(&dir, &["check", "--config", "garmr.toml"], &env);

    // Assert
    let stdout = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(stdout.contains("\nmcp servers\n"), "{stdout}");
    assert!(stdout.contains("SLUG"), "{stdout}");
    assert!(stdout.contains("TRUSTED"), "{stdout}");
    assert!(stdout.contains("CREDENTIAL"), "{stdout}");
    assert!(stdout.contains("search"), "{stdout}");
    assert!(stdout.contains("true"), "{stdout}");
    assert!(stdout.contains("configured"), "{stdout}");
    assert!(stdout.contains("files"), "{stdout}");
    assert!(stdout.contains("false"), "{stdout}");
    assert!(stdout.contains("none"), "{stdout}");
    for forbidden in [
        MCP_SECRET,
        DATABASE_URL,
        "mcp-search.internal",
        "https://mcp-search.internal/v1",
        "127.0.0.1:9091",
    ] {
        assert!(!stdout.contains(forbidden), "echoed {forbidden}:\n{stdout}");
    }
}

#[cfg(feature = "mcp")]
#[test]
fn check_exits_1_when_seed_mcp_grant_references_undeclared_server() {
    // Arrange
    const MCP_SECRET: &str = "mcp-cli-secret-value-99";
    const RESOURCE_URI: &str = "https://docs.internal/private/secret-doc";
    let dir = scratch();
    let seed_path = dir.join("seed.toml");
    std::fs::write(
        &seed_path,
        format!(
            "[[orgs]]\n\
             slug = \"acme\"\n\
             name = \"Acme\"\n\n\
             [[mcp_grants]]\n\
             org = \"acme\"\n\
             scope = \"org\"\n\
             server = \"undeclared-srv\"\n\
             kind = \"resource\"\n\
             name = \"{RESOURCE_URI}\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("garmr.toml"),
        format!(
            "[database]\n\
             seed_file = {:?}\n\n\
             [[mcp_servers]]\n\
             slug = \"search\"\n\
             base_url = \"https://mcp-search.internal/v1\"\n\
             credential_env = \"SEARCH_MCP_TOKEN\"\n",
            seed_path.to_str().unwrap()
        ),
    )
    .unwrap();
    let env = [
        (DATABASE_URL_ENV, DATABASE_URL),
        ("SEARCH_MCP_TOKEN", MCP_SECRET),
    ];

    // Act
    let output = garmr(&dir, &["check", "--config", "garmr.toml"], &env);

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "{}", text(&output.stdout));
    assert!(stderr.contains("undeclared-srv"), "{stderr}");
    assert!(stderr.contains("[[mcp_servers]]"), "{stderr}");
    for forbidden in [
        MCP_SECRET,
        DATABASE_URL,
        "mcp-search.internal",
        RESOURCE_URI,
        "secret-doc",
    ] {
        assert!(!stderr.contains(forbidden), "echoed {forbidden}:\n{stderr}");
    }
}

#[cfg(feature = "mcp")]
#[test]
fn check_passes_when_seed_mcp_grant_references_declared_server() {
    // Arrange
    let dir = scratch();
    let seed_path = dir.join("seed.toml");
    std::fs::write(
        &seed_path,
        "[[orgs]]\n\
         slug = \"acme\"\n\
         name = \"Acme\"\n\n\
         [[mcp_grants]]\n\
         org = \"acme\"\n\
         scope = \"org\"\n\
         server = \"search\"\n\
         kind = \"tool\"\n\
         name = \"query\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("garmr.toml"),
        format!(
            "[database]\n\
             seed_file = {:?}\n\n\
             [[mcp_servers]]\n\
             slug = \"search\"\n\
             base_url = \"https://mcp-search.internal/v1\"\n",
            seed_path.to_str().unwrap()
        ),
    )
    .unwrap();
    let env = [(DATABASE_URL_ENV, DATABASE_URL)];

    // Act
    let output = garmr(&dir, &["check", "--config", "garmr.toml"], &env);

    // Assert
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).starts_with("configuration is valid\n"),
        "{}",
        text(&output.stdout)
    );
}

#[cfg(not(feature = "mcp"))]
#[test]
fn check_refuses_mcp_servers_when_built_without_mcp_feature() {
    // Arrange
    let dir = scratch();
    std::fs::write(
        dir.join("garmr.toml"),
        "[[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n",
    )
    .unwrap();

    // Act
    let output = garmr(
        &dir,
        &["check", "--config", "garmr.toml"],
        &[(DATABASE_URL_ENV, DATABASE_URL)],
    );

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(stderr.contains("--features mcp"), "{stderr}");
    assert!(!stderr.contains("mcp-search.internal"), "{stderr}");
}

#[test]
fn check_exits_1_when_a_callouts_client_certificate_cannot_be_read_and_names_no_path() {
    // Arrange
    let dir = scratch();
    std::fs::write(
        dir.join("garmr.toml"),
        "[[extensions]]\nname = \"mtls\"\nslot = \"policy\"\n\
         url = \"https://policy.example/check\"\ntimeout_ms = 50\n\
         tls_client_cert_file = \"/nonexistent/recognisable-cert.pem\"\n\
         tls_client_key_file = \"/nonexistent/recognisable-key.pem\"\n",
    )
    .unwrap();

    // Act
    let output = garmr(&dir, &["check", "--config", "garmr.toml"], &callout_env());

    // Assert
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cannot set up callout mtls"), "{stderr}");
    assert!(stderr.contains("tls_client_cert_file"), "{stderr}");
    assert!(!stderr.contains("recognisable"), "{stderr}");
}

/// Two budgets for one org, target, period and start: the later replaces
/// every limit of the earlier, so the dollar cap would vanish.
const REPEATED_BUDGETS: &str = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\n\
     [[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\nlimit_usd = \"100.00\"\n\n\
     [[budgets]]\norg = \"acme\"\nscope = \"org\"\nperiod = \"daily\"\nlimit_tokens = 500\n";

fn assert_repeated_budgets_refused(output: &Output) {
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("budgets[1] (acme org daily)"), "{stderr}");
    assert!(
        stderr.contains("as budgets[0] (acme org daily)"),
        "{stderr}"
    );
    assert!(stderr.contains("put both limits in one entry"), "{stderr}");
}

#[test]
fn check_refuses_a_durable_seed_with_two_budgets_for_one_target_and_period() {
    // Arrange
    let dir = scratch();
    std::fs::write(dir.join("seed.toml"), REPEATED_BUDGETS).unwrap();
    std::fs::write(
        dir.join("garmr.toml"),
        "[database]\nseed_file = \"seed.toml\"\n",
    )
    .unwrap();

    // Act
    let output = garmr(
        &dir,
        &["check", "--config", "garmr.toml"],
        &[(DATABASE_URL_ENV, DATABASE_URL)],
    );

    // Assert
    assert_repeated_budgets_refused(&output);
}

#[test]
fn check_refuses_an_ephemeral_seed_with_two_budgets_for_one_target_and_period() {
    // Arrange
    let dir = scratch();
    std::fs::write(dir.join("seed.toml"), REPEATED_BUDGETS).unwrap();

    // Act
    let output = garmr(
        &dir,
        &["check"],
        &[
            (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
            ("GARMR_SEED_FILE", "seed.toml"),
            ("GARMR_ALLOW_EPHEMERAL", "1"),
        ],
    );

    // Assert
    assert_repeated_budgets_refused(&output);
}
