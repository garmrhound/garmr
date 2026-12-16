//! One callout entry's HTTP client: a pooled, unary `POST` of the
//! projection, signed when the entry has a secret, with the whole call
//! (connect, send and read) bounded by the entry's `timeout_ms`, and the
//! answer read up to [`MAX_ANSWER_BYTES`] plus one byte, then judged by
//! [`answer::read`].
//!
//! Like a provider's client: no redirects (a `3xx` is a status failure),
//! no proxy, and no header sent but `content-type`, `user-agent`, the
//! signature and the transport's own (`host`, `content-length`,
//! `accept`). Errors never carry the URL or the secret.
//!
//! With `tls_client_cert_file` and `tls_client_key_file`, the client
//! presents that certificate (mTLS); with `tls_ca_file`, it trusts only that
//! CA for the server, not the public roots. The files are read once, when
//! the client is built ([`CalloutClient::from_config`]), each up to
//! [`MAX_TLS_FILE_BYTES`]; an error names the field, never the path.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Response, Url};

use super::{
    answer::{self, Failure, MAX_ANSWER_BYTES, Reading},
    signing::{SIGNATURE_HEADER, signature},
};
use crate::config::{ExtensionConfig, Secret};

const USER_AGENT: &str = concat!("garmr/", env!("CARGO_PKG_VERSION"));

/// The longest certificate, key or CA file read: a PEM chain is a few
/// kilobytes, and a bigger file is a mistake (or `/dev/zero`).
pub const MAX_TLS_FILE_BYTES: u64 = 64 * 1024;

/// The client could not be built. Static text: never a path or a file's
/// contents.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ClientInitError {
    #[error(
        "tls_client_cert_file or tls_client_key_file can't be read as a PEM certificate and \
         private key"
    )]
    ClientCertificate,
    #[error("tls_ca_file can't be read as one or more PEM certificates")]
    CaCertificate,
    #[error("the callout client could not be built")]
    Build,
}

/// What the entry's TLS fields hold, read from their files.
#[derive(Default)]
struct TlsMaterial {
    identity: Option<reqwest::Identity>,
    /// The pinned CA bundle: one certificate or more.
    ca: Option<Vec<reqwest::Certificate>>,
}

impl TlsMaterial {
    fn read(config: &ExtensionConfig) -> Result<Self, ClientInitError> {
        let identity = config
            .client_tls
            .as_ref()
            .map(|tls| {
                let mut pem =
                    read_capped(&tls.cert_file).ok_or(ClientInitError::ClientCertificate)?;
                pem.push(b'\n');
                pem.extend(read_capped(&tls.key_file).ok_or(ClientInitError::ClientCertificate)?);
                reqwest::Identity::from_pem(&pem).map_err(|_| ClientInitError::ClientCertificate)
            })
            .transpose()?;
        let ca = config
            .tls_ca_file
            .as_deref()
            .map(|path| {
                let pem = read_capped(path).ok_or(ClientInitError::CaCertificate)?;
                // `from_pem` accepts text with no certificate in it, which
                // would pin nothing: a bundle with at least one is required.
                reqwest::Certificate::from_pem_bundle(&pem)
                    .ok()
                    .filter(|bundle| !bundle.is_empty())
                    .ok_or(ClientInitError::CaCertificate)
            })
            .transpose()?;
        let material = Self { identity, ca };
        material.check()?;
        Ok(material)
    }

    /// `from_pem` and `from_pem_bundle` don't parse the key or the
    /// certificates' DER, and a key that doesn't match its certificate
    /// fails only when a client is built. So each part is built alone
    /// first, and a failure names its own field rather than the generic
    /// [`ClientInitError::Build`].
    fn check(&self) -> Result<(), ClientInitError> {
        if let Some(identity) = &self.identity {
            reqwest::Client::builder()
                .identity(identity.clone())
                .build()
                .map_err(|_| ClientInitError::ClientCertificate)?;
        }
        if let Some(ca) = &self.ca {
            reqwest::Client::builder()
                .tls_certs_only(ca.iter().cloned())
                .build()
                .map_err(|_| ClientInitError::CaCertificate)?;
        }
        Ok(())
    }
}

/// Opens `path` for reading only if it is a regular file. On unix the
/// open is non-blocking, so a FIFO swapped in after the caller's metadata
/// check is refused here (by the check on the opened file) instead of
/// blocking startup until something writes to it; for a regular file the
/// flag changes nothing.
fn open_regular(path: &std::path::Path) -> Option<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// The file at `path`, if it is a regular file (a symbolic link to one is
/// followed), can be read, and is at most [`MAX_TLS_FILE_BYTES`]. A FIFO or
/// a device is refused before it is opened, since opening or reading one
/// can block `garmr check` and startup for ever.
fn read_capped(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = open_regular(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_TLS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_TLS_FILE_BYTES).then_some(bytes)
}

/// One entry's client, built once at load. Its `Debug` shows only the
/// URL's host: a path or query can carry a token.
#[derive(Clone)]
pub struct CalloutClient {
    client: reqwest::Client,
    url: Url,
    timeout: Duration,
    secret: Option<Secret>,
}

impl std::fmt::Debug for CalloutClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CalloutClient")
            .field("host", &self.url.host_str())
            .field("timeout", &self.timeout)
            .field("signed", &self.secret.is_some())
            .finish_non_exhaustive()
    }
}

impl CalloutClient {
    /// One entry's client, from its validated config: its URL, timeout and
    /// secret, and its TLS files, read now.
    ///
    /// # Errors
    /// A TLS file can't be read or parsed, or the client can't be built.
    pub fn from_config(config: &ExtensionConfig) -> Result<Self, ClientInitError> {
        Self::build(
            config.url.clone(),
            config.timeout,
            config.signing_secret.clone(),
            TlsMaterial::read(config)?,
        )
    }

    /// `url` and `timeout` are validated by config (task 2) before this.
    ///
    /// # Errors
    /// The client can't be built.
    pub fn new(
        url: Url,
        timeout: Duration,
        secret: Option<Secret>,
    ) -> Result<Self, ClientInitError> {
        Self::build(url, timeout, secret, TlsMaterial::default())
    }

    fn build(
        url: Url,
        timeout: Duration,
        secret: Option<Secret>,
        tls: TlsMaterial,
    ) -> Result<Self, ClientInitError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(USER_AGENT);
        if let Some(identity) = tls.identity {
            builder = builder.identity(identity);
        }
        if let Some(ca) = tls.ca {
            // Only this CA: a pinned callout must not accept a certificate
            // any public CA issued for its name.
            builder = builder.tls_certs_only(ca);
        }
        let client = builder.build().map_err(|_| ClientInitError::Build)?;
        Ok(Self {
            client,
            url,
            timeout,
            secret,
        })
    }

    /// Sends `body` (a projection's bytes) and reads the answer. Never
    /// returns an error: every way a call can go wrong is a
    /// [`Reading::Failure`], which the entry's `on_failure` decides.
    pub async fn call(&self, body: Vec<u8>) -> Reading {
        match tokio::time::timeout(self.timeout, self.exchange(body)).await {
            Ok(reading) => reading,
            Err(_) => Reading::Failure(Failure::TimedOut),
        }
    }

    async fn exchange(&self, body: Vec<u8>) -> Reading {
        let mut request = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/json");
        if let Some(secret) = &self.secret {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            match signature(secret.expose().as_bytes(), now, &body) {
                Ok(value) => request = request.header(SIGNATURE_HEADER, value),
                Err(_) => return Reading::Failure(Failure::Signing),
            }
        }
        let response = match request.body(body).send().await {
            Ok(response) => response,
            Err(_) => return Reading::Failure(Failure::Unreachable),
        };
        let status = response.status().as_u16();
        if status != 200 {
            // Rule 1: the body is never read.
            return Reading::Failure(Failure::Status);
        }
        match read_bounded(response).await {
            Ok(bytes) => answer::read(status, &bytes),
            Err(failure) => Reading::Failure(failure),
        }
    }
}

/// The body, read until it ends, or [`Failure::TooLarge`] as soon as it
/// passes [`MAX_ANSWER_BYTES`] (by its declared length, or by the bytes
/// read), never buffering more than the cap plus one chunk's tail.
/// [`Failure::Unreachable`] when the connection fails mid-body.
async fn read_bounded(mut response: Response) -> Result<Vec<u8>, Failure> {
    let declared = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if declared.is_some_and(|length| length > MAX_ANSWER_BYTES) {
        return Err(Failure::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unreachable)? {
        if bytes.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err(Failure::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "client_tls_tests.rs"]
mod tls_tests;
