//! The request kernel's phases (milestone 5a, slice 1): one fixed sequence
//! that both proxied routes run, so `/v1/messages` and
//! `/v1/chat/completions` differ only in what their [`Endpoint`] says.
//!
//! The phases, in order; each hands the request's [`UsageRecorder`] on or
//! ends the request with its record written. Admission and the send are
//! [`Exchange`]'s, the core both endpoints share; the rest are
//! [`Kernel`]'s methods:
//!
//! 1. **pin**: the provider the endpoint itself fixes, before the body is
//!    read (`/v1/messages` always goes to `anthropic`; none configured is a
//!    404). Chat Completions pins nothing.
//! 2. **read**: the body, then its facts in the endpoint's format (a bad
//!    body is a 400).
//! 3. **route**: the pinned provider, or the one the model name routes to
//!    (none is a 404, with no fallback).
//! 4. **prepare**: the body rewrite the provider needs (OpenAI Chat only),
//!    decided before admission, so a config gap holds nothing.
//! 5. **admit**: the budget gate, in its own task ([`super::AdmissionTask`]).
//! 6. **rewrite**: the prepared rewrite applied, after admission; a failure
//!    is a 500 whose record settles as never sent.
//! 7. **send**, then **observe** and **complete**: the provider's answer
//!    streamed back, metered, with the cost and budget headers
//!    ([`Exchange::send`]); the metered body writes the one record when it
//!    ends or is dropped.
//!
//! Authentication runs before the kernel, in the route's middleware
//! ([`crate::auth`]), which puts the identity and request ID in the
//! request's extensions.

use std::sync::Arc;

use axum::{body::Bytes, extract::rejection::BytesRejection, http::HeaderMap, response::Response};
use time::UtcDateTime;

use super::{
    Exchange, body_rejection, chat,
    context::{Decision, Outcome, Phase},
    read_facts,
};
use crate::{
    AppState,
    budget::{AdmitFacts, BudgetView, RequestFacts},
    error::{ErrorShape, GatewayError},
    identity::Identity,
    provider::{
        Provider, Routed, WireFormat,
        anthropic::headers::ANTHROPIC_BETA,
        openai::{ChatFacts, ChatRewrite},
    },
    record::UsageRecorder,
    request_id::RequestId,
};

/// The route a request came in on: its wire format, its error shape and
/// how its provider is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Endpoint {
    /// `POST /v1/messages`: Anthropic Messages, always the `anthropic`
    /// provider.
    Messages,
    /// `POST /v1/chat/completions`: OpenAI Chat, routed by model name.
    ChatCompletions,
}

impl Endpoint {
    /// The wire format the endpoint reads and the providers it reaches
    /// speak.
    pub(super) const fn format(self) -> WireFormat {
        match self {
            Self::Messages => WireFormat::AnthropicMessages,
            Self::ChatCompletions => WireFormat::OpenAiChat,
        }
    }

    /// The shape of the kernel's errors on this endpoint. Authentication's
    /// are chosen by the route's middleware (`crate::auth`), which agrees.
    pub(super) const fn shape(self) -> ErrorShape {
        match self.format() {
            WireFormat::AnthropicMessages => ErrorShape::Anthropic,
            WireFormat::OpenAiChat => ErrorShape::OpenAi,
        }
    }
}

/// A phase's outcome: the request goes on, or its response (record
/// written).
type Step<T> = Result<T, Box<Response>>;

/// One authenticated request on one endpoint, through the fixed phases.
pub(super) struct Kernel<'a> {
    state: &'a AppState,
    endpoint: Endpoint,
    request_id: RequestId,
    identity: Arc<Identity>,
    /// When the handler was entered: the request's budget period and
    /// prices are as of then.
    started_at: UtcDateTime,
}

impl<'a> Kernel<'a> {
    pub(super) fn new(
        state: &'a AppState,
        endpoint: Endpoint,
        request_id: RequestId,
        identity: Arc<Identity>,
    ) -> Self {
        Self {
            state,
            endpoint,
            request_id,
            identity,
            started_at: UtcDateTime::now(),
        }
    }

    /// Runs every phase in order. Exactly one usage record is written,
    /// whichever phase ends the request.
    pub(super) async fn run(
        self,
        headers: HeaderMap,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        self.phases(&headers, body)
            .await
            .unwrap_or_else(|ended| *ended)
    }

    async fn phases(
        &self,
        headers: &HeaderMap,
        body: Result<Bytes, BytesRejection>,
    ) -> Step<Response> {
        let recorder = self.recorder();
        let (recorder, pinned) = self.pin(recorder)?;
        let (recorder, body, facts) = self.read(recorder, pinned, body, headers).await?;
        let (recorder, routed) = self.route(recorder, pinned, &facts)?;
        let (recorder, rewrite) = self.prepare(recorder, &facts, routed)?;
        let exchange = Exchange::new(
            self.state,
            routed.provider,
            (
                self.request_id.clone(),
                Arc::clone(&self.identity),
                self.started_at,
            ),
            self.endpoint.shape(),
        );
        let (recorder, view) = exchange
            .admit(recorder, facts, body.len(), routed.forwarded)
            .await?;
        let (recorder, body) = self
            .rewrite(recorder, &view, rewrite, routed.provider, body)
            .await?;
        Ok(exchange.send(recorder, &view, body, headers).await)
    }

    /// The request's recorder, rendering errors in the endpoint's shape.
    fn recorder(&self) -> UsageRecorder {
        UsageRecorder::start(
            Arc::clone(&self.state.usage_sink),
            self.request_id.clone(),
            Arc::clone(&self.identity),
        )
        .with_error_shape(self.endpoint.shape())
    }

    /// Phase 1: the provider the endpoint fixes, labelled on the record
    /// before the body is read, so even a bad body counts against it.
    fn pin(&self, recorder: UsageRecorder) -> Step<(UsageRecorder, Option<&'a Provider>)> {
        match self.endpoint {
            Endpoint::Messages => {
                let Some(provider) = self.state.providers.anthropic() else {
                    // The usage record logs the refusal; startup warned
                    // once already.
                    tracing::debug!(
                        "no anthropic provider is configured: /v1/messages serves nothing"
                    );
                    return Err(ended(
                        Phase::Route,
                        None,
                        recorder,
                        GatewayError::ModelNotFound,
                    ));
                };
                Ok((recorder.with_provider(provider.slug()), Some(provider)))
            }
            Endpoint::ChatCompletions => Ok((recorder, None)),
        }
    }

    /// Phase 2: the body and its facts, in the endpoint's format, with the
    /// requested model on the record (a label only).
    async fn read(
        &self,
        recorder: UsageRecorder,
        pinned: Option<&Provider>,
        body: Result<Bytes, BytesRejection>,
        headers: &HeaderMap,
    ) -> Step<(UsageRecorder, Bytes, AdmitFacts)> {
        let pinned = pinned.map(Provider::slug);
        let body = match body {
            Ok(body) => body,
            Err(rejection) => {
                return Err(ended(
                    Phase::Read,
                    pinned,
                    recorder,
                    body_rejection(rejection),
                ));
            }
        };
        let large = &self.state.large_bodies;
        let facts = match self.endpoint {
            Endpoint::Messages => read_facts(large, &body, RequestFacts::parse)
                .await
                // `anthropic-beta` can raise a model's limits.
                .map(|facts| {
                    AdmitFacts::Messages(RequestFacts {
                        beta: headers.contains_key(ANTHROPIC_BETA),
                        ..facts
                    })
                }),
            Endpoint::ChatCompletions => read_facts(large, &body, ChatFacts::parse)
                .await
                .map(AdmitFacts::Chat),
        };
        match facts {
            Ok(facts) => {
                Decision::passed(Phase::Read, Outcome::Accepted, pinned).write();
                let model = facts.model_label().map(str::to_owned);
                Ok((recorder.with_model(model), body, facts))
            }
            Err(error) => Err(ended(Phase::Read, pinned, recorder, error)),
        }
    }

    /// Phase 3: the pinned provider, else the one the model name routes
    /// to ([`chat::route`]); none is a 404 with no fallback.
    fn route(
        &self,
        recorder: UsageRecorder,
        pinned: Option<&'a Provider>,
        facts: &AdmitFacts,
    ) -> Step<(UsageRecorder, Routed<'a>)> {
        if let Some(provider) = pinned {
            let routed = Routed {
                provider,
                forwarded: false,
            };
            return Ok((recorder, routed));
        }
        // Only Chat Completions routes by model: Messages always pins its
        // provider above, so it never gets here, and if it ever did it would
        // be refused as unrouted rather than sent anywhere.
        let routed = match facts {
            AdmitFacts::Chat(facts) => chat::route(&self.state.providers, facts),
            AdmitFacts::Messages(_) => None,
        };
        let Some(routed) = routed else {
            tracing::info!(
                model = facts.model_label(),
                "no provider serves the requested model"
            );
            return Err(ended(
                Phase::Route,
                None,
                recorder,
                GatewayError::ModelNotFound,
            ));
        };
        Ok((recorder.with_provider(routed.provider.slug()), routed))
    }

    /// Phase 4: the body rewrite the provider needs, decided before
    /// admission so a config gap holds nothing. Messages bodies go as
    /// sent. It completes the route phase, so the route's one decision
    /// record is written here: routed (or forwarded) once the rewrite is
    /// known to be possible, refused if it isn't.
    fn prepare(
        &self,
        recorder: UsageRecorder,
        facts: &AdmitFacts,
        routed: Routed<'_>,
    ) -> Step<(UsageRecorder, Option<ChatRewrite>)> {
        let provider = routed.provider;
        let rewrite = match facts {
            AdmitFacts::Messages(_) => None,
            AdmitFacts::Chat(facts) => match ChatRewrite::for_provider(facts, provider) {
                Ok(rewrite) => Some(rewrite),
                Err(error) => {
                    return Err(ended(
                        Phase::Route,
                        Some(provider.slug()),
                        recorder,
                        chat::rewrite_failure(error, provider),
                    ));
                }
            },
        };
        let outcome = if routed.forwarded {
            Outcome::Forwarded
        } else {
            Outcome::Routed
        };
        Decision::passed(Phase::Route, outcome, Some(provider.slug())).write();
        Ok((recorder, rewrite))
    }

    /// Phase 6: the prepared rewrite applied ([`chat::Rewriting`]), after
    /// admission. Takes the body by value, so the one sent is the only
    /// copy kept while the provider answers.
    async fn rewrite(
        &self,
        recorder: UsageRecorder,
        view: &BudgetView,
        rewrite: Option<ChatRewrite>,
        provider: &Provider,
        body: Bytes,
    ) -> Step<(UsageRecorder, Bytes)> {
        let Some(rewrite) = rewrite else {
            return Ok((recorder, body));
        };
        chat::Rewriting::new(&self.state.large_bodies, rewrite, provider)
            .run(recorder, view, &body)
            .await
        // The client's body is dropped here, before the send: only the
        // rewritten one is held while the provider answers.
    }
}

/// Ends the request before admission, in `phase`: nothing was held, so
/// the record settles nothing. The phase's decision record says why.
fn ended(
    phase: Phase,
    provider: Option<&str>,
    recorder: UsageRecorder,
    error: GatewayError,
) -> Box<Response> {
    Decision::refused(phase, provider, error.reason()).write();
    Box::new(recorder.fail(error, None, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_endpoint_reads_and_answers_in_its_own_format() {
        // Arrange
        let endpoints = [Endpoint::Messages, Endpoint::ChatCompletions];

        // Act
        let shapes: Vec<_> = endpoints
            .iter()
            .map(|endpoint| (endpoint.format(), endpoint.shape()))
            .collect();

        // Assert
        assert_eq!(
            shapes,
            [
                (WireFormat::AnthropicMessages, ErrorShape::Anthropic),
                (WireFormat::OpenAiChat, ErrorShape::OpenAi),
            ]
        );
    }
}
