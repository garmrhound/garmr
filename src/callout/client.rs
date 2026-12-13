//! One callout entry's HTTP client: a pooled, unary `POST` of the
//! projection, signed when the entry has a secret, with the whole call
//! (connect, send and read) bounded by the entry's `timeout_ms`, and the
//! answer read up to [`MAX_ANSWER_BYTES`] plus one byte, then judged by
//! [`answer::read`].
//!
//! Like a provider's client: no redirects (a `3xx` is a status failure),
//! no proxy, and no header sent but `content-type`, `user-agent`, the
//! signature and the transport's own (`host`, `content-length`,
//! `accept`). Errors never carry the URL or the secret. mTLS comes in a
//! later part.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Response, Url};

use super::{
    answer::{self, Failure, MAX_ANSWER_BYTES, Reading},
    signing::{SIGNATURE_HEADER, signature},
};
use crate::config::Secret;

const USER_AGENT: &str = concat!("garmr/", env!("CARGO_PKG_VERSION"));

/// The client could not be built. Static text.
#[derive(Debug, thiserror::Error)]
#[error("the callout client could not be built")]
pub struct ClientInitError;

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
    /// `url` and `timeout` are validated by config (task 2) before this.
    pub fn new(
        url: Url,
        timeout: Duration,
        secret: Option<Secret>,
    ) -> Result<Self, ClientInitError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(USER_AGENT)
            .build()
            .map_err(|_| ClientInitError)?;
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
