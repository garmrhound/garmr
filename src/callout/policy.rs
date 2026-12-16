//! The `policy` slot's run over its entries (5c task 4): each entry in
//! config order, the first denial ending the run (`docs/callouts.md`).
//!
//! This module decides; the kernel acts. [`PolicyCallouts::run`] calls
//! the entries, counts each in the metrics, and returns a [`Verdict`]: the
//! refusal to send the client (if any), whether a skip must flag the ledger
//! entry, and one [`CallRecord`] per entry it reached, which the kernel
//! writes as `admit` decision records. It never touches money: it runs
//! before the budget gate, so a refusal holds and sends nothing.
//!
//! The rules it enforces, each tested in `policy_tests.rs`:
//!
//! - A denial ends the run, a malformed one included (shown as
//!   `invalid_reason`), whatever `on_failure` says.
//! - A projection over the cap is refused (`413`) before anything is sent,
//!   under either `on_failure`: the client sized it. So is message text
//!   that alone passes the cap ([`Prompt::TooLarge`]), at the first entry
//!   that would receive it.
//! - A failure refuses (`503`) under `deny` and is skipped, counted and
//!   flagged under `skip`.
//! - Calls made for the estimate routes count as `estimate`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    Grants, Messages, Projection, RequestView,
    answer::{INVALID_REASON, Reading},
    client::{CalloutClient, ClientInitError},
};
use crate::{
    config::{ExtensionConfig, ExtensionSlot, OnFailure},
    error::{GatewayError, ReasonCode},
    identity::Identity,
    metrics::{CalloutOutcome, Metrics},
};

/// One `policy` entry, ready to call.
#[derive(Debug, Clone)]
pub struct PolicyEntry {
    name: Arc<str>,
    on_failure: OnFailure,
    grants: Grants,
    client: CalloutClient,
}

impl PolicyEntry {
    /// An entry from its parts (the config's are validated before this).
    #[must_use]
    pub fn new(name: &str, on_failure: OnFailure, grants: Grants, client: CalloutClient) -> Self {
        Self {
            name: Arc::from(name),
            on_failure,
            grants,
            client,
        }
    }
}

/// Every `policy` entry, in config order.
#[derive(Debug, Clone, Default)]
pub struct PolicyCallouts {
    entries: Vec<PolicyEntry>,
}

/// How one entry's call ended, for its decision record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOutcome {
    /// It allowed the request.
    Allowed,
    /// It denied the request (a malformed denial included).
    Denied,
    /// It failed, and `on_failure = "deny"` refused the request.
    Failed,
    /// It failed, and `on_failure = "skip"` let the request on.
    Skipped,
    /// The projection was over the cap: refused, nothing sent.
    TooLarge,
}

/// One entry the run reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRecord {
    /// The entry's configured `name`.
    pub name: Arc<str>,
    pub outcome: CallOutcome,
    /// The callout's own code (or `invalid_reason`), on a denial only.
    pub callout_reason: Option<Arc<str>>,
}

impl CallRecord {
    /// The reason code a refusing record carries.
    #[must_use]
    pub const fn reason(&self) -> Option<ReasonCode> {
        match self.outcome {
            CallOutcome::Denied => Some(ReasonCode::CalloutDenied),
            CallOutcome::Failed => Some(ReasonCode::CalloutUnavailable),
            CallOutcome::TooLarge => Some(ReasonCode::CalloutRequestTooLarge),
            CallOutcome::Allowed | CallOutcome::Skipped => None,
        }
    }
}

/// The message text the run may send to `read_prompt` entries.
#[derive(Debug, Clone, Copy)]
pub enum Prompt<'a> {
    /// The text, read from the client's body (empty when no entry reads it).
    Text(&'a Messages),
    /// The text alone was over the projection's cap: the first entry
    /// granted `read_prompt` that the run reaches refuses with `413`, as an
    /// oversized projection does; entries before it are still called.
    TooLarge,
}

/// What the slot decided for one request.
#[derive(Debug, Default)]
pub struct Verdict {
    /// The error to send the client, when an entry refused.
    pub refusal: Option<GatewayError>,
    /// An entry was skipped: the ledger entry is flagged `callout_skipped`.
    pub skipped: bool,
    /// One per entry reached, in order.
    pub records: Vec<CallRecord>,
}

impl PolicyCallouts {
    /// The `policy` entries of `extensions`, each with its client.
    ///
    /// # Errors
    /// An entry's client can't be built (a TLS file it names).
    pub fn from_config(extensions: &[ExtensionConfig]) -> Result<Self, ClientInitError> {
        let entries = extensions
            .iter()
            .filter(|entry| entry.slot == ExtensionSlot::Policy)
            .map(|entry| {
                Ok(PolicyEntry::new(
                    &entry.name,
                    entry.on_failure,
                    Grants {
                        identity: entry.capabilities.read_identity,
                        prompt: entry.capabilities.read_prompt,
                    },
                    CalloutClient::from_config(entry)?,
                ))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { entries })
    }

    /// The entries, from parts.
    #[must_use]
    pub fn from_entries(entries: Vec<PolicyEntry>) -> Self {
        Self { entries }
    }

    /// No `policy` entry: the slot does nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Some entry reads the message text, so the caller must read it from
    /// the body first.
    #[must_use]
    pub fn needs_prompt(&self) -> bool {
        self.entries.iter().any(|entry| entry.grants.prompt)
    }

    /// Calls each entry in order until one refuses. `messages` is sent
    /// only to entries granted `read_prompt`.
    pub async fn run(
        &self,
        view: &RequestView<'_>,
        identity: &Identity,
        prompt: Prompt<'_>,
        metrics: &Metrics,
    ) -> Verdict {
        let none = Messages::default();
        let (messages, text_too_large) = match prompt {
            Prompt::Text(messages) => (messages, false),
            Prompt::TooLarge => (&none, true),
        };
        let mut verdict = Verdict::default();
        for entry in &self.entries {
            let body = if text_too_large && entry.grants.prompt {
                None
            } else {
                Projection::policy(view, identity, messages, entry.grants)
                    .to_bytes()
                    .ok()
            };
            let Some(body) = body else {
                let record = record(entry, CallOutcome::TooLarge, None);
                count(
                    metrics,
                    view.estimate,
                    &entry.name,
                    CallOutcome::TooLarge,
                    None,
                );
                verdict.records.push(record);
                verdict.refusal = Some(GatewayError::CalloutRequestTooLarge {
                    callout: Arc::clone(&entry.name),
                });
                return verdict;
            };
            let started = Instant::now();
            let reading = entry.client.call(body).await;
            let took = Some(started.elapsed());
            match reading {
                Reading::Allow => {
                    count(
                        metrics,
                        view.estimate,
                        &entry.name,
                        CallOutcome::Allowed,
                        took,
                    );
                    verdict
                        .records
                        .push(record(entry, CallOutcome::Allowed, None));
                }
                Reading::Deny { reason, valid } => {
                    if !valid {
                        tracing::warn!(
                            callout = &*entry.name,
                            "a callout's denial was malformed: refused as invalid_reason"
                        );
                    }
                    let reason: Arc<str> = if valid {
                        Arc::from(reason)
                    } else {
                        Arc::from(INVALID_REASON)
                    };
                    count(
                        metrics,
                        view.estimate,
                        &entry.name,
                        CallOutcome::Denied,
                        took,
                    );
                    verdict.records.push(record(
                        entry,
                        CallOutcome::Denied,
                        Some(Arc::clone(&reason)),
                    ));
                    verdict.refusal = Some(GatewayError::CalloutDenied {
                        callout: Arc::clone(&entry.name),
                        reason,
                    });
                    return verdict;
                }
                Reading::Failure(failure) => {
                    let outcome = match entry.on_failure {
                        OnFailure::Deny => CallOutcome::Failed,
                        OnFailure::Skip => CallOutcome::Skipped,
                    };
                    tracing::warn!(
                        callout = &*entry.name,
                        failure = ?failure,
                        skipped = outcome == CallOutcome::Skipped,
                        "a callout gave no usable answer"
                    );
                    count(metrics, view.estimate, &entry.name, outcome, took);
                    verdict.records.push(record(entry, outcome, None));
                    if outcome == CallOutcome::Failed {
                        verdict.refusal = Some(GatewayError::CalloutUnavailable {
                            callout: Arc::clone(&entry.name),
                        });
                        return verdict;
                    }
                    verdict.skipped = true;
                }
            }
        }
        verdict
    }
}

fn record(entry: &PolicyEntry, outcome: CallOutcome, reason: Option<Arc<str>>) -> CallRecord {
    CallRecord {
        name: Arc::clone(&entry.name),
        outcome,
        callout_reason: reason,
    }
}

/// Counts one call; a call made for an estimate counts as `estimate`.
fn count(
    metrics: &Metrics,
    estimate: bool,
    name: &str,
    outcome: CallOutcome,
    took: Option<Duration>,
) {
    let label = if estimate {
        CalloutOutcome::Estimate
    } else {
        match outcome {
            CallOutcome::Allowed => CalloutOutcome::Allowed,
            CallOutcome::Denied => CalloutOutcome::Denied,
            CallOutcome::Failed => CalloutOutcome::Failed,
            CallOutcome::Skipped => CalloutOutcome::Skipped,
            CallOutcome::TooLarge => CalloutOutcome::TooLarge,
        }
    };
    metrics.callout_called(name, label, took);
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
