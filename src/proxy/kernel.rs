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
//! 5. **admit**: the `policy` callouts first ([`Kernel::policy`], 5c), in
//!    config order, the first denial ending the request before anything is
//!    held; then the budget gate, in its own task ([`super::AdmissionTask`]).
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

use std::{sync::Arc, time::Instant};

use axum::{body::Bytes, extract::rejection::BytesRejection, http::HeaderMap, response::Response};
use time::UtcDateTime;

use super::{
    Exchange, OnFailure, body_rejection,
    chat::{self, ChatRoute},
    context::{Decision, Outcome, Phase},
    estimate, read_facts,
};
use crate::{
    AppState,
    budget::{
        AdmitError, AdmitFacts, AdmitRequest, Alternate, BudgetView, RequestFacts,
        estimate::{estimate as estimate_messages, estimate_chat},
    },
    callout::{
        self, Messages, RequestView,
        messages::MessagesError,
        policy::{CallOutcome, Prompt, Verdict},
    },
    error::{ErrorShape, GatewayError, ReasonCode},
    identity::Identity,
    metrics::{EstimateOutcome, Refusal},
    model_name,
    provider::{
        Candidate, Provider, Routed, WireFormat,
        anthropic::headers::ANTHROPIC_BETA,
        openai::{ChatFacts, ChatRewrite, rewrite},
    },
    rate_limit::{BucketKey, RateLimitCheck, RateLimitSpec},
    record::{UsageRecord, UsageRecorder, UsageSink},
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
    /// Where the request's one usage record goes: the gateway's sink, or
    /// nowhere for a pre-flight cost read ([`Kernel::estimate`]).
    sink: Arc<dyn UsageSink>,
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
            sink: Arc::clone(&state.usage_sink),
        }
    }

    /// The pre-flight cost read (milestone 5a slice 4, part D): the same
    /// phases as [`Kernel::run`] up to admission (pin, read, route,
    /// prepare), then the gate's [`crate::budget::BudgetGate::preview`]
    /// instead of its admission, and nothing after it. It holds, sends and
    /// writes nothing: no usage record (its recorder's sink discards), no
    /// spend, no admission refusal counted; only `garmr_estimates_total`
    /// (and, as any read of the store, a lost connection marks it down).
    /// Its phases' decision records are written as a real request's are,
    /// under the estimate's own request ID.
    pub(super) async fn estimate(
        self,
        headers: HeaderMap,
        body: Result<Bytes, BytesRejection>,
    ) -> Response {
        let kernel = Self {
            sink: Arc::new(Unrecorded),
            ..self
        };
        let (response, outcome) = kernel
            .estimate_phases(&headers, body)
            .await
            .unwrap_or_else(|ended| (*ended, EstimateOutcome::Failed));
        kernel.state.metrics.estimated(outcome);
        response
    }

    async fn estimate_phases(
        &self,
        headers: &HeaderMap,
        body: Result<Bytes, BytesRejection>,
    ) -> Step<(Response, EstimateOutcome)> {
        let recorder = self.recorder();
        let (recorder, pinned) = self.pin(recorder)?;
        let (recorder, body, facts) = self.read(recorder, pinned, body, headers).await?;
        let (recorder, to, facts) = self.route(recorder, pinned, facts)?;
        let routed = to.routed;
        let (alternates, later) = self.alternates(to, &facts);
        // The rewrites are only decided: a provider one can't be made for
        // refuses here, as the real request would be refused.
        let (recorder, _rewrite, later) = self
            .prepare(recorder, &facts, to, &alternates, later, &body)
            .await?;
        // Check x-garmr-end-user header before rate limits and budgets:
        // an untrusted key asserting an end user is refused with 403.
        let (recorder, _end_user_hash) =
            self.check_end_user_header(recorder, headers, routed.provider.slug())?;
        // Rate limits run before callouts and budgets; on estimate they count nothing.
        if self.any_rate_limits_configured() {
            let rl_checks = self.rate_limit_checks(routed.provider);
            if !rl_checks.is_empty() {
                let rl_tokens = self.max_estimated_tokens(
                    routed.provider,
                    &facts,
                    &later,
                    &alternates,
                    body.len(),
                );
                if let Err(exceeded) =
                    self.state
                        .rate_limiter
                        .preview(Instant::now(), &rl_checks, rl_tokens)
                {
                    drop(recorder);
                    return Ok(estimate::render(
                        estimate::Answer::RateLimited(exceeded),
                        routed.provider.slug(),
                        facts.model_label(),
                        self.started_at,
                    ));
                }
            }
        }
        // A callout's denial is part of the answer (5c decision 4); its
        // failure under `deny`, or an oversized projection, is the error
        // the request itself would get.
        let recorder = match self
            .policy(recorder, &body, &facts, to, &alternates, &later, true)
            .await
        {
            Ok(recorder) => recorder,
            Err(refused) if matches!(refused.error, GatewayError::CalloutDenied { .. }) => {
                let Refused { recorder, error } = *refused;
                drop(recorder);
                return Ok(estimate::render(
                    estimate::Answer::Callout(error),
                    routed.provider.slug(),
                    facts.model_label(),
                    self.started_at,
                ));
            }
            Err(refused) => return Err(refused.fail()),
        };
        let request = AdmitRequest {
            request_id: &self.request_id,
            identity: &self.identity,
            provider: routed.provider.slug(),
            facts: &facts,
            body_len: body.len(),
            started_at: self.started_at,
            forwarded: routed.forwarded,
            alternates: &alternates,
        };
        let previewed = self
            .state
            .budget
            .preview(request, &self.state.budget_reads)
            .await;
        let answer = match previewed {
            Ok(preview) => estimate::Answer::Previewed(preview),
            // An unavailable or busy store: no estimate, a retryable 503 in
            // the endpoint's shape, as the request itself would get.
            Err(AdmitError::StoreUnavailable) => {
                return Err(Box::new(recorder.fail(
                    AdmitError::StoreUnavailable.into_gateway_error(self.started_at),
                    None,
                    false,
                )));
            }
            // Refused before any spend is read: no estimate to give.
            Err(error) => estimate::Answer::Unpriced(error),
        };
        drop(recorder);
        Ok(estimate::render(
            answer,
            routed.provider.slug(),
            facts.model_label(),
            self.started_at,
        ))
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
        let (recorder, to, facts) = self.route(recorder, pinned, facts)?;
        let routed = to.routed;
        let aliased = to.aliased.is_some();
        let (alternates, later) = self.alternates(to, &facts);
        let (recorder, rewrite, later) = self
            .prepare(recorder, &facts, to, &alternates, later, &body)
            .await?;
        // Check x-garmr-end-user header: untrusted key -> 403 end_user_not_allowed;
        // trusted key -> atomically provision/resolve end user (never keeping raw ID).
        let (recorder, end_user_hash) =
            self.check_end_user_header(recorder, headers, routed.provider.slug())?;
        // Order in the kernel: allowlists -> rate limits -> callouts -> budgets.
        let recorder = self.check_rate_limit(
            recorder,
            routed.provider,
            &facts,
            &later,
            &alternates,
            body.len(),
        )?;
        let recorder = self
            .policy(recorder, &body, &facts, to, &alternates, &later, false)
            .await
            .map_err(Refused::fail)?;
        let end_user = match end_user_hash {
            Some(hash) => match self
                .state
                .budget
                .resolve_end_user(self.identity.org_id, hash, self.started_at)
                .await
            {
                Ok(eu) => eu,
                Err(error) => {
                    return Err(ended(
                        Phase::Admit,
                        Some(routed.provider.slug()),
                        recorder,
                        error.into_gateway_error(self.started_at),
                    ));
                }
            },
            None => None,
        };
        let exchange = self.exchange(routed.provider);
        let (recorder, view) = exchange
            .admit(
                recorder,
                facts,
                alternates,
                body.len(),
                routed.forwarded,
                end_user,
            )
            .await?;
        if !later.is_empty() {
            return self
                .attempts(
                    recorder,
                    &view,
                    (routed.provider, rewrite),
                    later,
                    body,
                    headers,
                )
                .await;
        }
        let (recorder, body) = self
            .rewrite(recorder, &view, rewrite, routed.provider, body)
            .await?;
        // A pinned alias's provider failing is a retryable 503, never its
        // own answer (ADR 0006); any other name answers as its provider.
        let on_failure = if aliased {
            OnFailure::Refuse
        } else {
            OnFailure::Answer
        };
        Ok(exchange
            .send(recorder, &view, body, headers, on_failure)
            .await)
    }

    /// Validates the optional `x-garmr-end-user` header and ensures the caller's
    /// key is marked `trusted` when the header is present.
    ///
    /// Returns `Ok((recorder, None))` when absent, `Ok((recorder, Some(hash)))`
    /// when valid and trusted (dropping the raw header immediately), `400` when
    /// malformed, or `403 end_user_not_allowed` when the key is untrusted.
    fn check_end_user_header(
        &self,
        mut recorder: UsageRecorder,
        headers: &HeaderMap,
        provider: &str,
    ) -> Step<(UsageRecorder, Option<[u8; 32]>)> {
        let parsed = match crate::identity::parse_end_user_header(headers) {
            Ok(Some((hash, _))) => hash,
            Ok(None) => return Ok((recorder, None)),
            Err(msg) => {
                return Err(ended(
                    Phase::Read,
                    Some(provider),
                    recorder,
                    GatewayError::BadRequest(msg),
                ));
            }
        };
        let trusted = self
            .state
            .rules_cache
            .as_ref()
            .is_some_and(|cache| cache.snapshot().is_trusted_key(self.identity.key_id));
        if !trusted {
            self.state.metrics.refused(Refusal::EndUserNotAllowed);
            Decision::passed(Phase::Admit, Outcome::Refused, Some(provider))
                .because(ReasonCode::EndUserNotAllowed)
                .write(&mut recorder);
            return Err(Box::new(recorder.fail(
                GatewayError::EndUserNotAllowed,
                None,
                false,
            )));
        }
        Ok((recorder, Some(parsed)))
    }

    /// Whether either the control snapshot or any configured provider has rate
    /// limits, checked lock-free so the unconfigured path does zero locks,
    /// zero `Arc` clones, and zero heap allocations.
    fn any_rate_limits_configured(&self) -> bool {
        self.state.providers.has_rate_limits()
            || self
                .state
                .rules_cache
                .as_ref()
                .is_some_and(|cache| cache.has_rate_limits())
    }

    /// Collects the rate-limit checks in force for this request (key, member,
    /// team from the snapshot, plus the routed provider's TPM ceiling).
    fn rate_limit_checks(&self, provider: &Provider) -> Vec<RateLimitCheck> {
        let mut checks = self
            .state
            .rules_cache
            .as_ref()
            .filter(|cache| cache.has_rate_limits())
            .and_then(|cache| {
                let snapshot = cache.snapshot();
                snapshot
                    .rules(self.identity.org_id)
                    .map(|rules| rules.rate_limits_for(&self.identity, self.started_at))
            })
            .unwrap_or_default();
        if let Some(tpm) = provider.tokens_per_minute() {
            checks.push(RateLimitCheck {
                bucket: BucketKey::Provider(provider.slug().to_owned()),
                spec: RateLimitSpec {
                    requests_per_minute: None,
                    tokens_per_minute: Some(tpm),
                },
            });
        }
        checks
    }

    /// Maximum estimated tokens across the primary target and any alias
    /// fallback targets, so key/member/team TPM buckets cover the dearest
    /// target an alias may reach.
    fn max_estimated_tokens(
        &self,
        primary: &Provider,
        facts: &AdmitFacts,
        later: &[Target<'_>],
        alternates: &[Alternate],
        body_len: usize,
    ) -> u64 {
        let mut max_tokens =
            estimate_tokens_for_rate_limit(primary, facts, body_len, self.started_at);
        for (target, alternate) in later.iter().zip(alternates) {
            let alt_tokens = estimate_tokens_for_rate_limit(
                target.provider,
                &alternate.facts,
                body_len,
                self.started_at,
            );
            max_tokens = max_tokens.max(alt_tokens);
        }
        max_tokens
    }

    /// Evaluates rate limits before callouts and budget admission, attaching
    /// the RAII hold to `recorder` so any later refusal or early disconnect
    /// frees it and completion settles it with real tokens.
    fn check_rate_limit(
        &self,
        mut recorder: UsageRecorder,
        provider: &Provider,
        facts: &AdmitFacts,
        later: &[Target<'_>],
        alternates: &[Alternate],
        body_len: usize,
    ) -> Step<UsageRecorder> {
        if !self.any_rate_limits_configured() {
            return Ok(recorder);
        }
        let checks = self.rate_limit_checks(provider);
        if checks.is_empty() {
            return Ok(recorder);
        }
        let estimated = self.max_estimated_tokens(provider, facts, later, alternates, body_len);
        match self
            .state
            .rate_limiter
            .check_and_admit(Instant::now(), &checks, estimated)
        {
            Ok(Some(hold)) => Ok(recorder.with_rate_limit(hold)),
            Ok(None) => Ok(recorder),
            Err(exceeded) => {
                self.state.metrics.refused(Refusal::RateLimited);
                Decision::passed(Phase::Admit, Outcome::Refused, Some(provider.slug()))
                    .because(ReasonCode::RateLimited)
                    .write(&mut recorder);
                Err(Box::new(recorder.fail(
                    exceeded.into_gateway_error(),
                    None,
                    false,
                )))
            }
        }
    }

    /// The core that admits the request and sends it to `provider`.
    fn exchange(&self, provider: &'a Provider) -> Exchange<'a> {
        Exchange::new(
            self.state,
            provider,
            (
                self.request_id.clone(),
                Arc::clone(&self.identity),
                self.started_at,
            ),
            self.endpoint.shape(),
        )
    }

    /// Phases 6 and 7 for an alias with more than one target (5a slice 5,
    /// part 3c): each target in order, its body rewritten from the
    /// client's, until one answers. The next is tried only when an attempt
    /// fails before the first byte ([`Exchange::try_send`]) and the ticket
    /// can price that target; then the record names it and settlement uses
    /// its book, under the one hold admission took for the dearest. The
    /// last target's answer goes to the client, unless it too failed
    /// before the first byte: then ADR 0006's retryable 503
    /// ([`OnFailure::Refuse`]). The
    /// client's body is kept until the attempts end, so each target's is
    /// made from it.
    async fn attempts(
        &self,
        recorder: UsageRecorder,
        view: &BudgetView,
        (first, first_rewrite): (&'a Provider, Option<ChatRewrite>),
        later: Vec<Target<'a>>,
        body: Bytes,
        headers: &HeaderMap,
    ) -> Step<Response> {
        let mut recorder = recorder;
        let (mut provider, mut rewrite) = (first, first_rewrite);
        let mut later = later.into_iter().enumerate().peekable();
        loop {
            let (attempt, sent) = self
                .rewrite(recorder, view, rewrite, provider, body.clone())
                .await?;
            // The last target, or one the ticket can't price after it,
            // ends the attempts: a failure there is the alias's 503.
            let on_failure = if later
                .peek()
                .is_some_and(|(index, _)| attempt.can_fall_back(*index))
            {
                OnFailure::FallBack
            } else {
                OnFailure::Refuse
            };
            let tried = self
                .exchange(provider)
                .try_send(attempt, view, sent, headers, on_failure)
                .await;
            let mut attempt = match tried {
                Ok(response) => return Ok(response),
                Err(attempt) => *attempt,
            };
            let Some((index, target)) = later.next() else {
                // `try_send` falls back only on `OnFailure::FallBack`,
                // when a next target exists.
                tracing::error!("an alias attempt fell back with no target left");
                return Ok(attempt.fail(GatewayError::UpstreamUnavailable, None, false));
            };
            let moved = attempt.fall_back(
                index,
                target.provider.slug(),
                Some(model_name::label(target.model)),
            );
            if !moved {
                // Checked by `can_fall_back`; never send where the ticket
                // can't price the answer.
                tracing::error!("an alias attempt fell back to a target its ticket can't price");
                return Ok(attempt.fail(GatewayError::Internal, None, false));
            }
            if self.any_rate_limits_configured()
                && let Err(exceeded) = attempt.switch_rate_limit_provider(
                    &self.state.rate_limiter,
                    Instant::now(),
                    provider.slug(),
                    target.provider.slug(),
                    target.provider.tokens_per_minute(),
                    target.estimated_tokens,
                )
            {
                self.state.metrics.refused(Refusal::RateLimited);
                Decision::passed(Phase::Admit, Outcome::Refused, Some(target.provider.slug()))
                    .because(ReasonCode::RateLimited)
                    .write(&mut attempt);
                return Ok(attempt.fail(exceeded.into_gateway_error(), None, false));
            }
            recorder = attempt;
            (provider, rewrite) = (target.provider, target.rewrite);
        }
    }

    /// The request's recorder, rendering errors in the endpoint's shape.
    fn recorder(&self) -> UsageRecorder {
        UsageRecorder::start(
            Arc::clone(&self.sink),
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
                let mut recorder = recorder;
                Decision::passed(Phase::Read, Outcome::Accepted, pinned).write(&mut recorder);
                let model = facts.model_label().map(str::to_owned);
                Ok((recorder.with_model(model), body, facts))
            }
            Err(error) => Err(ended(Phase::Read, pinned, recorder, error)),
        }
    }

    /// Phase 3: the pinned provider, else the one the model name routes
    /// to ([`chat::route`]); none is a 404 with no fallback. An alias's
    /// facts come back aimed at its target ([`ChatFacts::aimed_at`]), and
    /// the record names the target's model: from here on the request is
    /// one for that model, sized, priced, held, rewritten and settled as
    /// such.
    fn route(
        &self,
        recorder: UsageRecorder,
        pinned: Option<&'a Provider>,
        facts: AdmitFacts,
    ) -> Step<(UsageRecorder, ChatRoute<'a>, AdmitFacts)> {
        if let Some(provider) = pinned {
            let to = ChatRoute {
                routed: Routed {
                    provider,
                    forwarded: false,
                },
                aliased: None,
            };
            return Ok((recorder, to, facts));
        }
        let to = match &facts {
            AdmitFacts::Chat(facts) => chat::route(&self.state.providers, facts),
            // Messages always pins its provider; nothing else routes it.
            AdmitFacts::Messages(_) => None,
        };
        let Some(to) = to else {
            tracing::info!(
                model = facts.model_label(),
                "no OpenAI Chat provider serves the requested model"
            );
            return Err(ended(
                Phase::Route,
                None,
                recorder,
                GatewayError::ModelNotFound,
            ));
        };
        let recorder = recorder.with_provider(to.routed.provider.slug());
        let (recorder, facts) = match (to.aliased, facts) {
            (Some(alias), AdmitFacts::Chat(facts)) => (
                recorder
                    .with_model(Some(model_name::label(alias.model)))
                    .with_alias(alias.name),
                AdmitFacts::Chat(facts.aimed_at(alias.model)),
            ),
            (_, facts) => (recorder, facts),
        };
        Ok((recorder, to, facts))
    }

    /// The providers an alias's request may go to after its first target
    /// (5a slice 5, part 3b), each with the facts aimed at that target's
    /// model, for admission to hold at the dearest of them, and the same
    /// targets for the send to try (part 3c); both empty for any other
    /// request. Part of the route phase: the targets are the operator's
    /// configured ones, never client text.
    fn alternates(
        &self,
        to: ChatRoute<'_>,
        facts: &AdmitFacts,
    ) -> (Vec<Alternate>, Vec<Candidate<'a>>) {
        let (Some(alias), AdmitFacts::Chat(facts)) = (to.aliased, facts) else {
            return (Vec::new(), Vec::new());
        };
        let later: Vec<Candidate<'a>> = self
            .state
            .providers
            .alias(alias.name)
            .into_iter()
            .flatten()
            .skip(1)
            .collect();
        let alternates = later
            .iter()
            .map(|target| Alternate {
                provider: target.provider.slug().to_owned(),
                facts: AdmitFacts::Chat(facts.aimed_at(target.model)),
            })
            .collect();
        (alternates, later)
    }

    /// Phase 4: the body rewrite the provider needs, and each later alias
    /// target's (part 3c), decided before admission so a config gap holds
    /// nothing. Messages bodies go as sent. It completes the route phase,
    /// so the route's one decision record is written here: routed (or
    /// forwarded, or aliased) once every rewrite is known to be possible,
    /// refused if one isn't. When any rewrite will change the body, the
    /// body is parsed here as the rewrite will parse it
    /// ([`rewrite::check_body`]), so a body only the rewrite can refuse is
    /// refused before admission holds or writes anything.
    async fn prepare(
        &self,
        recorder: UsageRecorder,
        facts: &AdmitFacts,
        to: ChatRoute<'_>,
        alternates: &[Alternate],
        later: Vec<Candidate<'a>>,
        body: &Bytes,
    ) -> Step<(UsageRecorder, Option<ChatRewrite>, Vec<Target<'a>>)> {
        let ChatRoute { routed, aliased } = to;
        let provider = routed.provider;
        let rewrite = match facts {
            AdmitFacts::Messages(_) => None,
            AdmitFacts::Chat(facts) => match ChatRewrite::for_provider(facts, provider) {
                Ok(rewrite) => Some(match aliased {
                    Some(alias) => rewrite.with_model(alias.model),
                    None => rewrite,
                }),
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
        let mut targets = Vec::with_capacity(later.len());
        for (target, alternate) in later.into_iter().zip(alternates) {
            // Only Chat Completions has aliases; a target is never skipped,
            // so the targets stay in the ticket's order.
            let rewrite = match &alternate.facts {
                AdmitFacts::Chat(facts) => ChatRewrite::for_provider(facts, target.provider)
                    .map(|rewrite| Some(rewrite.with_model(target.model))),
                AdmitFacts::Messages(_) => Ok(None),
            };
            match rewrite {
                Ok(rewrite) => {
                    let estimated_tokens = if target.provider.tokens_per_minute().is_some() {
                        estimate_tokens_for_rate_limit(
                            target.provider,
                            &alternate.facts,
                            body.len(),
                            self.started_at,
                        )
                    } else {
                        0
                    };
                    targets.push(Target {
                        provider: target.provider,
                        model: target.model,
                        rewrite,
                        estimated_tokens,
                    });
                }
                Err(error) => {
                    return Err(ended(
                        Phase::Route,
                        Some(target.provider.slug()),
                        recorder,
                        chat::rewrite_failure(error, target.provider),
                    ));
                }
            }
        }
        let changes = |rewrite: &Option<ChatRewrite>| {
            rewrite.as_ref().is_some_and(|rewrite| !rewrite.is_noop())
        };
        if changes(&rewrite) || targets.iter().any(|target| changes(&target.rewrite)) {
            let sent = body.clone();
            let checked = self
                .state
                .large_bodies
                .run(body.len(), move || rewrite::check_body(&sent))
                .await;
            let error = match checked {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(chat::rewrite_failure(error, provider)),
                Err(error) => Some(error),
            };
            if let Some(error) = error {
                return Err(ended(Phase::Route, Some(provider.slug()), recorder, error));
            }
        }
        let outcome = if routed.forwarded {
            Outcome::Forwarded
        } else if aliased.is_some() {
            Outcome::Aliased
        } else {
            Outcome::Routed
        };
        let mut recorder = recorder;
        Decision::passed(Phase::Route, outcome, Some(provider.slug()))
            .for_alias(aliased.map(|alias| alias.name))
            .write(&mut recorder);
        Ok((recorder, rewrite, targets))
    }

    /// Phase 5's first part (5c task 4): the `policy` callouts, after
    /// prepare and before the budget gate, so a refusal holds, sends and
    /// charges nothing. With no entry configured it does nothing at all:
    /// no estimate is priced and no record written. Otherwise each entry
    /// gets the request's facts (an alias's every target, the estimate
    /// admission would make, from the same pricing:
    /// [`crate::budget::BudgetGate::price`]), and the identity and message
    /// text where granted; each entry reached writes one `admit` decision
    /// record naming it, before the gate's. A fallback never calls them
    /// again: the decision covers every target.
    #[allow(clippy::too_many_arguments)]
    async fn policy(
        &self,
        recorder: UsageRecorder,
        body: &Bytes,
        facts: &AdmitFacts,
        to: ChatRoute<'a>,
        alternates: &[Alternate],
        later: &[Target<'a>],
        estimate: bool,
    ) -> Result<UsageRecorder, Box<Refused>> {
        let callouts = Arc::clone(&self.state.callouts);
        if callouts.is_empty() {
            return Ok(recorder);
        }
        let provider = to.routed.provider.slug();
        let mut recorder = recorder;
        let text = if callouts.needs_prompt() {
            match self.prompt_text(body).await {
                Ok(text) => Some(text),
                Err(error) => {
                    Decision::refused(Phase::Admit, Some(provider), error.reason())
                        .write(&mut recorder);
                    return Err(Box::new(Refused { recorder, error }));
                }
            }
        } else {
            None
        };
        let prompt = match &text {
            Some(Ok(messages)) => Prompt::Text(messages),
            Some(Err(MessagesError::TooLarge)) => Prompt::TooLarge,
            // Only `TooLarge` reaches here; the others refused above.
            Some(Err(_)) | None => Prompt::Text(&NO_MESSAGES),
        };
        let cost_estimate = self
            .state
            .budget
            .price(&AdmitRequest {
                request_id: &self.request_id,
                identity: &self.identity,
                provider,
                facts,
                body_len: body.len(),
                started_at: self.started_at,
                forwarded: to.routed.forwarded,
                alternates,
            })
            // A refusal before spend is the gate's to send: the callout
            // gets `null`, and the gate refuses as before.
            .unwrap_or(None);
        let model = match to.aliased {
            Some(alias) => alias.model,
            None => facts.model_label().unwrap_or_default(),
        };
        let alias = to.aliased.map(|alias| {
            let targets = std::iter::once(callout::Target {
                provider,
                model: alias.model,
            })
            .chain(later.iter().map(|target| callout::Target {
                provider: target.provider.slug(),
                model: target.model,
            }))
            .collect();
            (alias.name, targets)
        });
        let view = RequestView {
            request_id: self.request_id.as_str(),
            estimate,
            endpoint: match self.endpoint {
                Endpoint::Messages => callout::Endpoint::Messages,
                Endpoint::ChatCompletions => callout::Endpoint::ChatCompletions,
            },
            provider,
            model,
            alias,
            cost_estimate,
        };
        let Verdict {
            refusal,
            skipped: _,
            records,
        } = callouts
            .run(&view, &self.identity, prompt, &self.state.metrics)
            .await;
        for record in &records {
            let decision = match record.reason() {
                Some(reason) => Decision::refused(Phase::Admit, Some(provider), reason),
                None => Decision::passed(
                    Phase::Admit,
                    if record.outcome == CallOutcome::Skipped {
                        Outcome::Skipped
                    } else {
                        Outcome::Allowed
                    },
                    Some(provider),
                ),
            };
            // The `skipped` row is what flags the ledger `callout_skipped`
            // (`budget::settle`), so the flag can't disagree with it.
            decision
                .for_callout(&record.name, record.callout_reason.as_deref())
                .write(&mut recorder);
        }
        match refusal {
            Some(error) => Err(Box::new(Refused { recorder, error })),
            None => Ok(recorder),
        }
    }

    /// The message text for `read_prompt` entries, read from the client's
    /// body in the endpoint's format; over 1 MiB on a blocking thread, as
    /// the facts were. Text over the projection's cap comes back as
    /// `TooLarge`, for the entry that would receive it to refuse; an
    /// unknown role or malformed messages refuse the request here, before
    /// any entry is called (a `400` naming `messages`).
    async fn prompt_text(
        &self,
        body: &Bytes,
    ) -> Result<Result<Messages, MessagesError>, GatewayError> {
        let read = match self.endpoint {
            Endpoint::Messages => callout::messages::from_messages_body,
            Endpoint::ChatCompletions => callout::messages::from_chat_body,
        };
        let owned = body.clone();
        match self
            .state
            .large_bodies
            .run(body.len(), move || read(&owned))
            .await?
        {
            Ok(messages) => Ok(Ok(messages)),
            Err(MessagesError::TooLarge) => Ok(Err(MessagesError::TooLarge)),
            Err(MessagesError::UnknownRole) => Err(GatewayError::InvalidField {
                message: "a message has a role a callout can't be sent",
                param: "messages",
            }),
            Err(MessagesError::Malformed) => Err(GatewayError::InvalidField {
                message: "the messages could not be read",
                param: "messages",
            }),
            Err(MessagesError::RenderedUnread { field }) => Err(GatewayError::InvalidField {
                message: "this field is rendered into the prompt, which a callout reading the prompt can't be shown",
                param: field,
            }),
        }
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
        // rewritten one is held while the provider answers. An alias with
        // later targets keeps it until its attempts end (`attempts`).
    }
}

/// An alias's later target, as the send tries it (5a slice 5, part 3c).
struct Target<'a> {
    provider: &'a Provider,
    /// The model as the operator listed it, sent and recorded.
    model: &'a str,
    rewrite: Option<ChatRewrite>,
    /// Estimated tokens for this target's provider TPM ceiling (0 when the
    /// target provider has no `tokens_per_minute` ceiling configured).
    estimated_tokens: u64,
}

/// Message text for a run whose entries read none.
static NO_MESSAGES: Messages = Messages {
    parts: Vec::new(),
    omitted: 0,
};

/// A `policy` callout refused the request, its records written.
struct Refused {
    recorder: UsageRecorder,
    error: GatewayError,
}

impl Refused {
    /// The client's answer: nothing was held, so the record settles
    /// nothing.
    fn fail(self: Box<Self>) -> Box<Response> {
        Box::new(self.recorder.fail(self.error, None, false))
    }
}

/// A pre-flight cost read's recorder writes here: nowhere. It holds
/// nothing and sends nothing, so it has nothing to record.
struct Unrecorded;

impl UsageSink for Unrecorded {
    fn record(&self, _record: UsageRecord) {}
}

/// Ends the request before admission, in `phase`: nothing was held, so
/// the record settles nothing. The phase's decision record says why.
fn ended(
    phase: Phase,
    provider: Option<&str>,
    recorder: UsageRecorder,
    error: GatewayError,
) -> Box<Response> {
    let mut recorder = recorder;
    Decision::refused(phase, provider, error.reason()).write(&mut recorder);
    Box::new(recorder.fail(error, None, false))
}

/// Estimates total tokens (input + output) for rate limiting using the same
/// sizing rules as budget admission (`budget::estimate`).
///
/// Returns `0` when `provider.prices()` is `None`, avoiding `u64::MAX` token
/// inflation so unpriced providers proceed to budget admission and return the
/// non-retryable `403 provider_not_priced` instead of a retryable `429`.
fn estimate_tokens_for_rate_limit(
    provider: &Provider,
    facts: &AdmitFacts,
    body_len: usize,
    at: UtcDateTime,
) -> u64 {
    let Some(cat) = provider.prices() else {
        return 0;
    };
    let book = crate::pricing::PriceBook::new(Arc::clone(cat), Vec::new());
    let est = match facts {
        AdmitFacts::Messages(req) => {
            let model_for_limits = if req.beta { None } else { req.model.as_deref() };
            let limits = book.limits(model_for_limits, at);
            estimate_messages(
                req,
                body_len,
                limits,
                crate::budget::DEFAULT_SERVER_TOOL_USES,
            )
        }
        AdmitFacts::Chat(chat) => {
            let limits = book.limits(
                chat.model()
                    .and_then(crate::provider::openai::RequestedModel::exact),
                at,
            );
            estimate_chat(chat, body_len, limits)
        }
    };
    est.input_tokens.saturating_add(est.output_tokens)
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
