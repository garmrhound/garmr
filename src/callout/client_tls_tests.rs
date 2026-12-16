//! The callout client's mTLS and CA pinning (5c task 3), against a TLS
//! server that asks for a client certificate signed by the test CA. The
//! certificates are throwaway fixtures (`tests/fixtures/callouts/tls/`).

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use rustls::{
    RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::WebPkiClientVerifier,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;
use crate::config::{
    Capabilities, ClientTls, DataClassification, ExtensionConfig, ExtensionSlot, OnFailure,
};

const ALLOW: &str = r#"{"decision": "allow"}"#;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/callouts/tls")
        .join(name)
}

/// A TLS server on loopback that requires a client certificate signed by
/// the test CA, and answers every request with an allow.
async fn mtls_server() -> u16 {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .unwrap();
    let certs = CertificateDer::pem_file_iter(fixture("server.crt"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(fixture("server.key")).unwrap();
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                // Read the request's head and body, then answer.
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let Ok(read) = tls.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if complete(&request) {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n{ALLOW}",
                    ALLOW.len()
                );
                let _ = tls.write_all(response.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

/// Whether `request` holds its whole head and the body its
/// `content-length` names.
fn complete(request: &[u8]) -> bool {
    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    request.len() >= end + 4 + length
}

fn entry(port: u16, client_tls: Option<ClientTls>, ca: Option<PathBuf>) -> ExtensionConfig {
    ExtensionConfig {
        name: "mtls".to_owned(),
        slot: ExtensionSlot::Policy,
        url: Url::parse(&format!("https://127.0.0.1:{port}/check")).unwrap(),
        timeout: Duration::from_secs(5),
        on_failure: OnFailure::Deny,
        data_classification: DataClassification::Metadata,
        capabilities: Capabilities::default(),
        signing_secret: None,
        client_tls,
        tls_ca_file: ca,
        allow_unauthenticated: false,
    }
}

fn test_client_cert() -> Option<ClientTls> {
    Some(ClientTls {
        cert_file: fixture("client.crt"),
        key_file: fixture("client.key"),
    })
}

#[tokio::test]
async fn a_client_certificate_and_the_pinned_ca_complete_the_handshake() {
    // Arrange
    let port = mtls_server().await;
    let client =
        CalloutClient::from_config(&entry(port, test_client_cert(), Some(fixture("ca.crt"))))
            .unwrap();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Allow);
}

#[tokio::test]
async fn without_a_client_certificate_the_server_refuses_and_the_call_fails() {
    // Arrange
    let port = mtls_server().await;
    let client = CalloutClient::from_config(&entry(port, None, Some(fixture("ca.crt")))).unwrap();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::Unreachable));
}

#[tokio::test]
async fn without_the_pinned_ca_the_public_roots_refuse_the_test_server() {
    // Arrange
    let port = mtls_server().await;
    let client = CalloutClient::from_config(&entry(port, test_client_cert(), None)).unwrap();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::Unreachable));
}

#[tokio::test]
async fn pinning_another_ca_refuses_the_server_even_though_a_valid_ca_signed_it() {
    // Arrange
    let port = mtls_server().await;
    let client = CalloutClient::from_config(&entry(
        port,
        test_client_cert(),
        Some(fixture("other-ca.crt")),
    ))
    .unwrap();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::Unreachable));
}

/// A file in the system temp dir holding `bytes`, with a recognisable name.
fn temp_file(bytes: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "garmr-recognisable-path-{}.pem",
        uuid::Uuid::new_v4()
    ));
    std::fs::File::create(&path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
    path
}

#[test]
fn unreadable_or_malformed_tls_files_are_refused_naming_the_field_never_the_path() {
    // Arrange
    let missing = std::env::temp_dir().join("garmr-recognisable-path-missing.pem");
    let garbage = temp_file(b"not a certificate");
    // A valid CA bundle padded past the cap outside its armour: only the
    // cap refuses it.
    let cap = usize::try_from(MAX_TLS_FILE_BYTES).unwrap();
    let mut padded = std::fs::read(fixture("ca.crt")).unwrap();
    padded.resize(cap + 1, b'\n');
    let oversized = temp_file(&padded);
    let mut at_cap = std::fs::read(fixture("ca.crt")).unwrap();
    at_cap.resize(cap, b'\n');
    let within = temp_file(&at_cap);
    let key_as_cert = ClientTls {
        cert_file: fixture("client.key"),
        key_file: fixture("client.key"),
    };
    let cases = [
        (
            entry(
                1,
                Some(ClientTls {
                    cert_file: missing.clone(),
                    key_file: fixture("client.key"),
                }),
                None,
            ),
            ClientInitError::ClientCertificate,
        ),
        (
            entry(1, Some(key_as_cert), None),
            ClientInitError::ClientCertificate,
        ),
        (
            entry(
                1,
                Some(ClientTls {
                    cert_file: fixture("client.crt"),
                    key_file: garbage.clone(),
                }),
                None,
            ),
            ClientInitError::ClientCertificate,
        ),
        (
            entry(1, None, Some(garbage.clone())),
            ClientInitError::CaCertificate,
        ),
        (
            entry(1, None, Some(oversized.clone())),
            ClientInitError::CaCertificate,
        ),
        (
            entry(1, None, Some(missing)),
            ClientInitError::CaCertificate,
        ),
        (
            entry(
                1,
                Some(ClientTls {
                    cert_file: fixture("client.crt"),
                    key_file: fixture("server.key"),
                }),
                None,
            ),
            ClientInitError::ClientCertificate,
        ),
        (
            entry(1, None, Some(std::env::temp_dir())),
            ClientInitError::CaCertificate,
        ),
    ];

    for (index, (config, expected)) in cases.into_iter().enumerate() {
        // Act
        let error = CalloutClient::from_config(&config)
            .err()
            .unwrap_or_else(|| panic!("case {index} built a client"));

        // Assert
        assert_eq!(error, expected);
        assert!(!error.to_string().contains("recognisable"), "{error}");
    }
    assert!(
        CalloutClient::from_config(&entry(1, None, Some(within.clone()))).is_ok(),
        "a padded bundle at the cap is read"
    );
    let _ = std::fs::remove_file(within);
    let _ = std::fs::remove_file(garbage);
    let _ = std::fs::remove_file(oversized);
}

#[cfg(unix)]
#[test]
fn a_fifo_in_place_of_a_tls_file_is_refused_without_blocking() {
    // Arrange: opening a FIFO with no writer blocks until one appears.
    let fifo = std::env::temp_dir().join(format!("garmr-fifo-{}", uuid::Uuid::new_v4()));
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let config = entry(1, None, Some(fifo.clone()));
    let (sender, receiver) = std::sync::mpsc::channel();

    // Act: on a thread, so a regression fails the test instead of hanging it.
    std::thread::spawn(move || {
        let _ = sender.send(CalloutClient::from_config(&config).err());
    });
    let error = receiver.recv_timeout(Duration::from_secs(5));
    let _ = std::fs::remove_file(&fifo);

    // Assert
    assert_eq!(
        error.expect("from_config blocked on a FIFO"),
        Some(ClientInitError::CaCertificate)
    );
}

#[tokio::test]
async fn the_pinned_ca_still_checks_the_servers_name() {
    // Arrange: the server's certificate names 127.0.0.1 and localhost only;
    // the client reaches it as wrong-name.test, pinned and with its
    // certificate, as `from_config` would build it.
    let port = mtls_server().await;
    let mut config = entry(port, test_client_cert(), Some(fixture("ca.crt")));
    config.url = Url::parse(&format!("https://wrong-name.test:{port}/check")).unwrap();
    let material = TlsMaterial::read(&config).unwrap();
    let mut builder = reqwest::Client::builder().no_proxy().resolve(
        "wrong-name.test",
        std::net::SocketAddr::from(([127, 0, 0, 1], port)),
    );
    if let Some(identity) = material.identity {
        builder = builder.identity(identity);
    }
    if let Some(ca) = material.ca {
        builder = builder.tls_certs_only(ca);
    }
    let mut client = CalloutClient::from_config(&config).unwrap();
    client.client = builder.build().unwrap();

    // Act
    let reading = client.call(b"{}".to_vec()).await;

    // Assert
    assert_eq!(reading, Reading::Failure(Failure::Unreachable));
}

/// The child half of [`a_pinned_ca_replaces_the_system_roots_rather_than_joining_them`]:
/// run only when the parent starts this binary with `GARMR_TLS_ROOTS_CHILD`
/// set (`pinned` or `unpinned`) and `SSL_CERT_FILE` naming the test server's
/// CA, so the system roots trust the server. A no-op in a normal run.
#[tokio::test]
async fn system_roots_child() {
    let Ok(mode) = std::env::var("GARMR_TLS_ROOTS_CHILD") else {
        return;
    };
    let port = mtls_server().await;
    let ca = (mode == "pinned").then(|| fixture("other-ca.crt"));
    let client = CalloutClient::from_config(&entry(port, test_client_cert(), ca)).unwrap();

    let reading = client.call(b"{}".to_vec()).await;

    let expected = if mode == "pinned" {
        Reading::Failure(Failure::Unreachable)
    } else {
        Reading::Allow
    };
    assert_eq!(reading, expected, "mode {mode}");
}

/// Rosa's MEDIUM 2 on #137: `tls_ca_file` must be trusted alone
/// (`tls_certs_only`), never added to the system roots (`tls_certs_merge`).
/// The test CA is no system root, so only a process whose system roots
/// trust it can tell the two apart: the child runs with `SSL_CERT_FILE`
/// naming the server's CA. Unpinned, the server is accepted, which proves
/// the variable is read; pinned to another CA, it is refused, which fails
/// if the pin merely joins the system roots.
#[test]
fn a_pinned_ca_replaces_the_system_roots_rather_than_joining_them() {
    // Arrange
    let me = std::env::current_exe().unwrap();
    let run = |mode: &str| {
        std::process::Command::new(&me)
            .args([
                "--exact",
                "callout::client::tls_tests::system_roots_child",
                "--nocapture",
            ])
            .env("GARMR_TLS_ROOTS_CHILD", mode)
            .env("SSL_CERT_FILE", fixture("ca.crt"))
            .env_remove("SSL_CERT_DIR")
            .output()
            .unwrap()
    };

    for mode in ["unpinned", "pinned"] {
        // Act
        let output = run(mode);

        // Assert: the child ran its one test and it passed.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{mode}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn a_fifo_swapped_in_after_the_metadata_check_is_refused_without_blocking() {
    // Arrange: Rosa's LOW 6 on #137. The open itself is given the FIFO, as
    // it would be if one replaced the file between the metadata check and
    // the open; opening one with no writer blocks unless it is non-blocking.
    let fifo = std::env::temp_dir().join(format!("garmr-fifo-{}", uuid::Uuid::new_v4()));
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let path = fifo.clone();
    let (sender, receiver) = std::sync::mpsc::channel();

    // Act: on a thread, so a regression fails the test instead of hanging it.
    std::thread::spawn(move || {
        let _ = sender.send(open_regular(&path).is_none());
    });
    let refused = receiver.recv_timeout(Duration::from_secs(5));
    let _ = std::fs::remove_file(&fifo);

    // Assert
    assert_eq!(refused, Ok(true), "the open blocked on a FIFO");
}
