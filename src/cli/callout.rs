//! `garmr callout test <url> [--secret-env VAR]`: tests a `garmr-callout/v1`
//! service against the published fixture cases (`docs/callouts.md`, milestone
//! 5c task 5).
//!
//! Sends only `POST <url>` for each case — no redirects, no proxy, no other
//! network calls. Never prints the URL or the signing secret in errors or
//! output.

use std::{
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::Url;

use crate::{
    callout::{
        MAX_PROJECTION_BYTES,
        answer::{self, MAX_ANSWER_BYTES, Reading},
        signing::{MIN_SECRET_BYTES, SIGNATURE_HEADER, signature},
    },
    config::{Secret, check_env_var_name, read_env_secret},
};

const USER_AGENT: &str = concat!("garmr/", env!("CARGO_PKG_VERSION"));

/// Per-case timeout for `garmr callout test`. Longer than the 1 s runtime cap
/// so a slow local dev server can still report schema failures cleanly, while
/// a hung server still fails promptly.
const CASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Age of the stale timestamp sent for the `stale_signature` case (10 minutes,
/// well past the documented 300 s window).
const STALE_SIGNATURE_AGE_SECS: u64 = 600;

pub const FIXTURE_METADATA: &[u8] = include_bytes!("callout_fixtures/request-metadata.json");
pub const FIXTURE_IDENTITY: &[u8] = include_bytes!("callout_fixtures/request-identity.json");
pub const FIXTURE_CONTENT: &[u8] = include_bytes!("callout_fixtures/request-content.json");
pub const FIXTURE_ESTIMATE: &[u8] = include_bytes!("callout_fixtures/request-estimate.json");
pub const FIXTURE_UNPRICED: &[u8] = include_bytes!("callout_fixtures/request-unpriced.json");
pub const FIXTURE_FUTURE_FIELD: &[u8] =
    include_bytes!("callout_fixtures/request-future-field.json");

/// Outcome of one fixture case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseResult {
    pub name: &'static str,
    pub passed: bool,
    pub detail: String,
}

/// All cases run by one `garmr callout test` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestReport {
    pub cases: Vec<CaseResult>,
}

impl TestReport {
    #[must_use]
    pub fn all_passed(&self) -> bool {
        self.cases.iter().all(|case| case.passed)
    }

    #[must_use]
    pub fn format(&self) -> String {
        let mut out = String::new();
        for case in &self.cases {
            let status = if case.passed { "PASS" } else { "FAIL" };
            out.push_str(&format!("{status} {} ({})\n", case.name, case.detail));
        }
        out
    }
}

/// Validates `<url>` for `garmr callout test`. Never echoes the URL in errors.
pub fn parse_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "callout URL is not a valid http or https URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("callout URL must use http or https".to_owned());
    }
    if url.host_str().is_none() {
        return Err("callout URL must include a host".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("callout URL must not contain userinfo".to_owned());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("callout URL must not contain a query string or fragment".to_owned());
    }
    Ok(url)
}

/// Reads and validates `--secret-env VAR` (honouring `VAR_FILE`). Never echoes
/// the secret value in errors.
pub fn load_secret(
    env: &impl Fn(&str) -> Option<String>,
    var_name: &str,
) -> Result<Secret, String> {
    check_env_var_name("callout test", "--secret-env", var_name, None)
        .map_err(|error| error.to_string())?;
    let secret = read_env_secret(env, var_name).map_err(|error| error.to_string())?;
    if secret.expose().len() < MIN_SECRET_BYTES {
        return Err(format!(
            "{var_name} must be at least {MIN_SECRET_BYTES} bytes"
        ));
    }
    Ok(secret)
}

/// Builds a valid `garmr-callout/v1` JSON body strictly larger than
/// [`MAX_PROJECTION_BYTES`] (1 MiB).
#[must_use]
pub fn oversized_request_body() -> Vec<u8> {
    let prefix = concat!(
        r#"{"version":"garmr-callout/v1","slot":"policy","#,
        r#""request_id":"req_garmr_0123456789abcdef0123456789abcdef","#,
        r#""estimate":false,"kind":"model_call","endpoint":"chat_completions","#,
        r#""provider":"openai","model":"gpt-4.1-mini","alias":null,"#,
        r#""alias_targets":null,"cost_estimate_usd":"0.012000","#,
        r#""messages":[{"role":"user","text":""#
    );
    let suffix = r#""}],"messages_omitted":0}"#;
    let filler_len = MAX_PROJECTION_BYTES + 1024;
    let mut body = Vec::with_capacity(prefix.len() + filler_len + suffix.len());
    body.extend_from_slice(prefix.as_bytes());
    body.resize(prefix.len() + filler_len, b'a');
    body.extend_from_slice(suffix.as_bytes());
    body
}

enum SendOutcome {
    Response { status: u16, body: Vec<u8> },
    TooLarge,
    TimedOut,
    Transport(&'static str),
}

async fn post_once(
    client: &reqwest::Client,
    url: &Url,
    body: Vec<u8>,
    sig_header: Option<axum::http::HeaderValue>,
) -> SendOutcome {
    let mut request = client
        .post(url.clone())
        .header(CONTENT_TYPE, "application/json")
        .body(body);
    if let Some(value) = sig_header {
        request = request.header(SIGNATURE_HEADER, value);
    }
    let response = match tokio::time::timeout(CASE_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.is_timeout() => return SendOutcome::TimedOut,
        Ok(Err(_)) => return SendOutcome::Transport("request failed"),
        Err(_) => return SendOutcome::TimedOut,
    };
    let status = response.status().as_u16();
    if let Some(declared) = declared_length(&response)
        && declared > MAX_ANSWER_BYTES as u64
    {
        return SendOutcome::TooLarge;
    }
    match tokio::time::timeout(CASE_TIMEOUT, read_bounded(response)).await {
        Ok(Ok(Some(bytes))) => SendOutcome::Response {
            status,
            body: bytes,
        },
        Ok(Ok(None)) => SendOutcome::TooLarge,
        Ok(Err(_)) => SendOutcome::Transport("reading answer failed"),
        Err(_) => SendOutcome::TimedOut,
    }
}

fn declared_length(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

async fn read_bounded(mut response: reqwest::Response) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_ANSWER_BYTES {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

fn unix_now() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "system clock is before the Unix epoch".to_owned())
}

fn wrong_secret(secret: &[u8]) -> Vec<u8> {
    let mut wrong = secret.to_vec();
    if let Some(first) = wrong.first_mut() {
        *first ^= 0xff;
    }
    wrong
}

fn judge_valid_answer(name: &'static str, outcome: SendOutcome) -> CaseResult {
    match outcome {
        SendOutcome::Response { status, body } => match answer::read(status, &body) {
            Reading::Allow => CaseResult {
                name,
                passed: true,
                detail: "allow".to_owned(),
            },
            Reading::Deny {
                reason,
                valid: true,
            } => CaseResult {
                name,
                passed: true,
                detail: format!("deny: {reason}"),
            },
            Reading::Deny { valid: false, .. } => CaseResult {
                name,
                passed: false,
                detail: "malformed denial (invalid_reason)".to_owned(),
            },
            Reading::Failure(failure) => CaseResult {
                name,
                passed: false,
                detail: format!("HTTP {status}: {failure:?}"),
            },
        },
        SendOutcome::TooLarge => CaseResult {
            name,
            passed: false,
            detail: "answer exceeded 16 KiB".to_owned(),
        },
        SendOutcome::TimedOut => CaseResult {
            name,
            passed: false,
            detail: "timed out".to_owned(),
        },
        SendOutcome::Transport(why) => CaseResult {
            name,
            passed: false,
            detail: why.to_owned(),
        },
    }
}

fn judge_must_refuse(name: &'static str, outcome: SendOutcome) -> CaseResult {
    match outcome {
        SendOutcome::Response { status, .. } if (400..500).contains(&status) => CaseResult {
            name,
            passed: true,
            detail: format!("refused with HTTP {status}"),
        },
        SendOutcome::Response { status, .. } => CaseResult {
            name,
            passed: false,
            detail: format!("expected 4xx refusal, got HTTP {status}"),
        },
        SendOutcome::TooLarge => CaseResult {
            name,
            passed: false,
            detail: "answer exceeded 16 KiB".to_owned(),
        },
        SendOutcome::TimedOut => CaseResult {
            name,
            passed: false,
            detail: "timed out".to_owned(),
        },
        SendOutcome::Transport(why) => CaseResult {
            name,
            passed: false,
            detail: why.to_owned(),
        },
    }
}

fn judge_oversized(name: &'static str, outcome: SendOutcome) -> CaseResult {
    match outcome {
        SendOutcome::Response { status, .. } if (400..500).contains(&status) => CaseResult {
            name,
            passed: true,
            detail: format!("refused with HTTP {status}"),
        },
        other => judge_valid_answer(name, other),
    }
}

/// Runs the fixture suite against `url`, signing every valid request when
/// `secret` is `Some`. Makes no network call other than `POST <url>`.
pub async fn run_test(url: &Url, secret: Option<&Secret>) -> Result<TestReport, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| "could not build HTTP client".to_owned())?;

    let mut cases = Vec::new();
    let standard: [(&'static str, &[u8]); 6] = [
        ("metadata", FIXTURE_METADATA),
        ("identity", FIXTURE_IDENTITY),
        ("content", FIXTURE_CONTENT),
        ("estimate", FIXTURE_ESTIMATE),
        ("unpriced", FIXTURE_UNPRICED),
        ("unknown_field", FIXTURE_FUTURE_FIELD),
    ];

    for (name, body) in standard {
        let sig = match secret {
            Some(secret) => Some(
                signature(secret.expose().as_bytes(), unix_now()?, body)
                    .map_err(|error| error.to_string())?,
            ),
            None => None,
        };
        let outcome = post_once(&client, url, body.to_vec(), sig).await;
        cases.push(judge_valid_answer(name, outcome));
    }

    if let Some(secret) = secret {
        let wrong = wrong_secret(secret.expose().as_bytes());
        let bad_sig =
            signature(&wrong, unix_now()?, FIXTURE_METADATA).map_err(|error| error.to_string())?;
        let outcome = post_once(&client, url, FIXTURE_METADATA.to_vec(), Some(bad_sig)).await;
        cases.push(judge_must_refuse("bad_signature", outcome));

        let stale_ts = unix_now()?.saturating_sub(STALE_SIGNATURE_AGE_SECS);
        let stale_sig = signature(secret.expose().as_bytes(), stale_ts, FIXTURE_METADATA)
            .map_err(|error| error.to_string())?;
        let outcome = post_once(&client, url, FIXTURE_METADATA.to_vec(), Some(stale_sig)).await;
        cases.push(judge_must_refuse("stale_signature", outcome));
    }

    let oversized = oversized_request_body();
    let sig = match secret {
        Some(secret) => Some(
            signature(secret.expose().as_bytes(), unix_now()?, &oversized)
                .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    let outcome = post_once(&client, url, oversized, sig).await;
    cases.push(judge_oversized("oversized_body", outcome));

    Ok(TestReport { cases })
}

/// Runs `garmr callout test <url> [--secret-env VAR]` from the CLI.
pub fn run(url: &str, secret_env: Option<&str>) -> ExitCode {
    let url = match parse_url(url) {
        Ok(url) => url,
        Err(message) => {
            eprintln!("garmr callout test: {message}");
            return ExitCode::FAILURE;
        }
    };
    let secret = match secret_env {
        Some(var) => match load_secret(&|name| std::env::var(name).ok(), var) {
            Ok(secret) => Some(secret),
            Err(message) => {
                eprintln!("garmr callout test: {message}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            eprintln!("garmr callout test: could not start async runtime");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run_test(&url, secret.as_ref())) {
        Ok(report) => {
            let printed = crate::cli::print_stdout(&report.format());
            if report.all_passed() {
                printed
            } else {
                ExitCode::FAILURE
            }
        }
        Err(message) => {
            eprintln!("garmr callout test: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url_refuses_userinfo_and_non_http_without_echoing_the_url() {
        let with_userinfo = "http://alice:super-secret-pass@127.0.0.1:8080/check";
        let err = parse_url(with_userinfo).unwrap_err();
        assert!(!err.contains("super-secret-pass"), "{err}");
        assert!(!err.contains("alice"), "{err}");

        let ftp = "ftp://example.com/check";
        assert!(parse_url(ftp).is_err());

        let with_query = "http://127.0.0.1:8080/v1/check?token=secret-query";
        let qerr = parse_url(with_query).unwrap_err();
        assert!(!qerr.contains("secret-query"), "{qerr}");

        let with_fragment = "http://127.0.0.1:8080/v1/check#secret-frag";
        let ferr = parse_url(with_fragment).unwrap_err();
        assert!(!ferr.contains("secret-frag"), "{ferr}");

        assert!(parse_url("http://127.0.0.1:8080/v1/check").is_ok());
        assert!(parse_url("https://callout.internal/v1/check").is_ok());
    }

    #[test]
    fn load_secret_enforces_min_length_and_never_echoes_secret() {
        let short = "too-short-secret-value";
        let err = load_secret(
            &|name| (name == "MY_SECRET").then(|| short.to_owned()),
            "MY_SECRET",
        )
        .unwrap_err();
        assert!(!err.contains(short), "{err}");
        assert!(err.contains("32"), "{err}");

        let long = "a".repeat(MIN_SECRET_BYTES);
        let ok = load_secret(
            &|name| (name == "MY_SECRET").then(|| long.clone()),
            "MY_SECRET",
        )
        .unwrap();
        assert_eq!(ok.expose(), long);
    }

    #[test]
    fn oversized_request_body_is_valid_json_over_one_mib() {
        let body = oversized_request_body();
        assert!(body.len() > MAX_PROJECTION_BYTES);
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["version"], "garmr-callout/v1");
        assert_eq!(parsed["slot"], "policy");
    }
}
