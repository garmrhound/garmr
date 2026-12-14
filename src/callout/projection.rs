//! The `garmr-callout/v1` request body: an allowlisted projection of the
//! request, never its headers or raw body.
//!
//! Every field is set from a typed value Garmr already holds ([`RequestView`],
//! [`Identity`], [`MessageText`]); there is no path that copies a header or
//! a client field through. `identity` is present only with
//! [`Grants::identity`], `messages` only with [`Grants::prompt`]. The size
//! cap ([`MAX_PROJECTION_BYTES`]) is checked on the serialised bytes, and
//! an oversized projection is never sent: the client made it that big, so
//! the caller refuses the request whatever `on_failure` says
//! (`docs/callouts.md`, "Limits").

use std::fmt;

use serde::Serialize;

use crate::{identity::Identity, money::Micros};

/// The format's version string, sent on every call.
pub const VERSION: &str = "garmr-callout/v1";

/// The largest request body Garmr sends a callout.
pub const MAX_PROJECTION_BYTES: usize = 1024 * 1024;

/// The route the client called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    /// `POST /v1/messages`.
    Messages,
    /// `POST /v1/chat/completions`.
    ChatCompletions,
}

/// What an entry may receive beyond the `metadata` fields. Config (task 2)
/// grants these only within the entry's data class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grants {
    /// `read_identity`: the `identity` object.
    pub identity: bool,
    /// `read_prompt`: the `messages` array.
    pub prompt: bool,
}

/// One alias target: a provider slug and the model it lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Target<'a> {
    pub provider: &'a str,
    pub model: &'a str,
}

/// The request's facts that every callout may receive.
#[derive(Debug, Clone)]
pub struct RequestView<'a> {
    /// Garmr's request ID (`req_garmr_…`).
    pub request_id: &'a str,
    /// The call comes from the estimate route.
    pub estimate: bool,
    pub endpoint: Endpoint,
    /// The routed provider's slug.
    pub provider: &'a str,
    /// The routed model; for an alias, its first target.
    pub model: &'a str,
    /// The `[aliases]` name the client sent, with every target in order.
    pub alias: Option<(&'a str, Vec<Target<'a>>)>,
    /// The admission estimate; `None` when nothing prices the model.
    pub cost_estimate: Option<Micros>,
}

/// Who wrote a message part. Tool results are never sent, so there is no
/// tool role; a request with an unknown role is refused before the callout
/// is called ([`super::messages`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
}

/// The message text a `read_prompt` entry receives, and how many parts
/// and messages were left out of it (`messages_omitted`). Its `Debug`
/// shows lengths, never the text (see [`MessageText`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Messages {
    pub parts: Vec<MessageText>,
    pub omitted: u64,
}

/// One text part of the request's messages. Its `Debug` prints the role
/// and the text's length only, so a `?value` in a tracing call can never
/// log a prompt.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct MessageText {
    pub role: Role,
    pub text: String,
}

impl fmt::Debug for MessageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageText")
            .field("role", &self.role)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

#[derive(Serialize)]
struct IdentityView<'a> {
    org: &'a str,
    team: &'a str,
    member: &'a str,
    key: &'a str,
}

/// The request body for one callout, ready to send. Its `Debug` names the
/// request and counts what it carries, never the identity or the text.
#[derive(Serialize)]
pub struct Projection<'a> {
    version: &'static str,
    slot: &'static str,
    request_id: &'a str,
    estimate: bool,
    kind: &'static str,
    endpoint: Endpoint,
    provider: &'a str,
    model: &'a str,
    alias: Option<&'a str>,
    alias_targets: Option<&'a [Target<'a>]>,
    cost_estimate_usd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<IdentityView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<&'a [MessageText]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    messages_omitted: Option<u64>,
}

impl fmt::Debug for Projection<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Projection")
            .field("slot", &self.slot)
            .field("request_id", &self.request_id)
            .field("estimate", &self.estimate)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("identity", &self.identity.is_some())
            .field("messages", &self.messages.map(<[MessageText]>::len))
            .field("messages_omitted", &self.messages_omitted)
            .finish_non_exhaustive()
    }
}

/// The projection would be over [`MAX_PROJECTION_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the callout request would be larger than its limit")]
pub struct ProjectionTooLarge;

/// Dollars with exactly six decimal places, never negative.
fn six_places(micros: Micros) -> String {
    let micros = micros.get().max(0);
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

impl<'a> Projection<'a> {
    /// The `policy` slot's projection of one request. `messages` is read
    /// only when `grants.prompt` is set; without the grant it is never
    /// sent, whatever the caller passes.
    pub fn policy(
        view: &'a RequestView<'a>,
        identity: &'a Identity,
        messages: &'a Messages,
        grants: Grants,
    ) -> Self {
        Self {
            version: VERSION,
            slot: "policy",
            request_id: view.request_id,
            estimate: view.estimate,
            kind: "model_call",
            endpoint: view.endpoint,
            provider: view.provider,
            model: view.model,
            alias: view.alias.as_ref().map(|(name, _)| *name),
            alias_targets: view.alias.as_ref().map(|(_, targets)| targets.as_slice()),
            cost_estimate_usd: view.cost_estimate.map(six_places),
            identity: grants.identity.then(|| IdentityView {
                org: &identity.org,
                team: &identity.team,
                member: &identity.developer,
                key: &identity.key_label,
            }),
            messages: grants.prompt.then_some(messages.parts.as_slice()),
            messages_omitted: grants.prompt.then_some(messages.omitted),
        }
    }

    /// The JSON body, or [`ProjectionTooLarge`] past the cap.
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProjectionTooLarge> {
        let mut bytes = Vec::new();
        let mut writer = Capped {
            bytes: &mut bytes,
            limit: MAX_PROJECTION_BYTES,
        };
        // Every field serialises infallibly, so the only error is the cap.
        serde_json::to_writer(&mut writer, self).map_err(|_| ProjectionTooLarge)?;
        Ok(bytes)
    }
}

/// A writer that fails once `limit` bytes would be passed, so an oversized
/// projection stops serialising there instead of being built whole.
struct Capped<'b> {
    bytes: &'b mut Vec<u8>,
    limit: usize,
}

impl std::io::Write for Capped<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + buf.len() > self.limit {
            return Err(std::io::Error::other("over the callout request limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "projection_tests.rs"]
mod tests;
