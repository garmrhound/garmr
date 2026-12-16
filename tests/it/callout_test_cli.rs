//! Integration tests for `garmr callout test <url> [--secret-env VAR]`
//! (milestone 5c task 5).

use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode},
    routing::{any, post},
};
use garmr::{
    callout::{MAX_PROJECTION_BYTES, signing::SIGNATURE_HEADER},
    cli::callout::{parse_url, run_test},
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tokio::net::TcpListener;

const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef_secret_never_print";

fn garmr_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_garmr"))
}

fn verify_signature(headers: &HeaderMap, body: &[u8], secret: &[u8]) -> bool {
    let Some(raw) = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mut ts: Option<u64> = None;
    let mut sig_hex: Option<&str> = None;
    for part in raw.split(',') {
        if let Some(v) = part.strip_prefix("t=") {
            ts = v.parse().ok();
        } else if let Some(v) = part.strip_prefix("v1=") {
            sig_hex = Some(v);
        }
    }
    let (Some(ts), Some(sig_hex)) = (ts, sig_hex) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    if now.abs_diff(ts) > 300 {
        return false;
    }
    let Ok(provided) = hex::decode(sig_hex) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
    mac.update(ts.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&provided).is_ok()
}

async fn spawn_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1/check")
}

#[tokio::test]
async fn signed_callout_service_passes_all_cases_and_never_prints_secret() {
    // Arrange: a compliant signed callout that allows metadata/content/etc.,
    // denies estimate requests with a valid code, refuses bad/stale signatures
    // with 401, and refuses >1 MiB bodies with 413.
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let app = Router::new()
        .route(
            "/v1/check",
            post(move |headers: HeaderMap, body: Bytes| {
                let hits = Arc::clone(&hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if !verify_signature(&headers, &body, TEST_SECRET.as_bytes()) {
                        return (StatusCode::UNAUTHORIZED, r#"{"error":"bad_sig"}"#);
                    }
                    if body.len() > MAX_PROJECTION_BYTES {
                        return (StatusCode::PAYLOAD_TOO_LARGE, r#"{"error":"too_large"}"#);
                    }
                    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    if parsed["estimate"].as_bool() == Some(true) {
                        (
                            StatusCode::OK,
                            r#"{"decision":"deny","reason":"outside_office_hours"}"#,
                        )
                    } else {
                        (StatusCode::OK, r#"{"decision":"allow"}"#)
                    }
                }
            }),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024));
    let url = spawn_server(app).await;

    // Act: run the real binary with --secret-env.
    let output = tokio::task::spawn_blocking(move || {
        garmr_bin()
            .args(["callout", "test", &url, "--secret-env", "TEST_CALLOUT_SEC"])
            .env("TEST_CALLOUT_SEC", TEST_SECRET)
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("PASS metadata (allow)"), "{stdout}");
    assert!(
        stdout.contains("PASS estimate (deny: outside_office_hours)"),
        "{stdout}"
    );
    assert!(stdout.contains("PASS unknown_field (allow)"), "{stdout}");
    assert!(
        stdout.contains("PASS bad_signature (refused with HTTP 401)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("PASS stale_signature (refused with HTTP 401)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("PASS oversized_body (refused with HTTP 413)"),
        "{stdout}"
    );
    assert!(!stdout.contains(TEST_SECRET));
    assert!(!stderr.contains(TEST_SECRET));
    assert_eq!(hits.load(Ordering::SeqCst), 9, "exactly 9 POST calls");
}

#[tokio::test]
async fn malformed_schema_answer_fails_and_exits_one() {
    // Arrange: service returns an allow with an extra field (invalid schema).
    let app = Router::new()
        .route(
            "/v1/check",
            post(|| async { (StatusCode::OK, r#"{"decision":"allow","extra":1}"#) }),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024));
    let url = spawn_server(app).await;

    // Act
    let output = tokio::task::spawn_blocking(move || {
        garmr_bin()
            .args(["callout", "test", &url])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(stdout.contains("FAIL metadata"), "{stdout}");
}

#[tokio::test]
async fn accepting_a_bad_signature_fails_the_bad_signature_case() {
    // Arrange: service ignores garmr-signature and always returns 200 allow.
    let app = Router::new()
        .route(
            "/v1/check",
            post(|| async { (StatusCode::OK, r#"{"decision":"allow"}"#) }),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024));
    let url = spawn_server(app).await;

    // Act
    let secret = garmr::cli::callout::load_secret(
        &|name| (name == "S").then(|| TEST_SECRET.to_owned()),
        "S",
    )
    .unwrap();
    let report = run_test(&parse_url(&url).unwrap(), Some(&secret))
        .await
        .unwrap();

    // Assert
    assert!(!report.all_passed());
    let text = report.format();
    assert!(text.contains("FAIL bad_signature"), "{text}");
    assert!(text.contains("FAIL stale_signature"), "{text}");
}

#[tokio::test]
async fn redirect_is_never_followed_and_fails() {
    // Arrange: /v1/check returns 307 Temporary Redirect (preserving POST) to
    // /target (mounted with `any` so both GET and POST would hit it if
    // redirects were followed). Removing `Policy::none()` causes /target to
    // be hit and fails this test.
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_clone = Arc::clone(&target_hits);
    let app = Router::new()
        .route(
            "/v1/check",
            post(|| async {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/target")],
                )
            }),
        )
        .route(
            "/target",
            any(move || {
                let target_hits = Arc::clone(&target_hits_clone);
                async move {
                    target_hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, r#"{"decision":"allow"}"#)
                }
            }),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024));
    let url = spawn_server(app).await;

    // Act
    let report = run_test(&parse_url(&url).unwrap(), None).await.unwrap();

    // Assert
    assert!(!report.all_passed());
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn chunked_answer_over_16_kib_fails() {
    // Arrange: streaming chunked response with no Content-Length exceeding the
    // 16 KiB answer cap.
    let app = Router::new()
        .route(
            "/v1/check",
            post(|| async {
                let stream = futures_util::stream::iter([
                    Ok::<_, std::io::Error>(Bytes::from(vec![b' '; 10 * 1024])),
                    Ok::<_, std::io::Error>(Bytes::from(vec![b' '; 10 * 1024])),
                ]);
                (StatusCode::OK, Body::from_stream(stream))
            }),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024));
    let url = spawn_server(app).await;

    // Act
    let report = run_test(&parse_url(&url).unwrap(), None).await.unwrap();

    // Assert
    assert!(!report.all_passed());
    let text = report.format();
    assert!(
        text.contains("FAIL metadata (answer exceeded 16 KiB)"),
        "{text}"
    );
}

#[test]
fn help_lists_callout_test_and_userinfo_url_is_refused_without_echo() {
    let help = garmr_bin().arg("help").output().unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("garmr callout test"), "{stdout}");

    let bad = garmr_bin()
        .args(["callout", "test", "http://user:topsecret@127.0.0.1:9/check"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(!stderr.contains("topsecret"), "{stderr}");
    assert!(stderr.contains("userinfo"), "{stderr}");
}

#[test]
fn embedded_cli_fixtures_equal_published_callout_fixtures() {
    use garmr::cli::callout::{
        FIXTURE_CONTENT, FIXTURE_ESTIMATE, FIXTURE_FUTURE_FIELD, FIXTURE_IDENTITY,
        FIXTURE_METADATA, FIXTURE_UNPRICED,
    };
    let pairs: [(&str, &[u8]); 6] = [
        ("request-metadata.json", FIXTURE_METADATA),
        ("request-identity.json", FIXTURE_IDENTITY),
        ("request-content.json", FIXTURE_CONTENT),
        ("request-estimate.json", FIXTURE_ESTIMATE),
        ("request-unpriced.json", FIXTURE_UNPRICED),
        ("request-future-field.json", FIXTURE_FUTURE_FIELD),
    ];
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callouts");
    for (file, embedded) in pairs {
        let published = std::fs::read(dir.join(file)).unwrap();
        assert_eq!(embedded, published.as_slice(), "fixture {file} drifted");
    }
}
