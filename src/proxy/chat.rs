//! `POST /v1/chat/completions`: OpenAI Chat in, sent unchanged but for the
//! body rewrite ([`ChatRewrite`]) to the provider its model routes to.
//! Errors, authentication's included, are in OpenAI's shape.

use std::sync::Arc;

use axum::{
    Extension,
    body::Bytes,
    extract::{State, rejection::BytesRejection},
    http::HeaderMap,
    response::Response,
};

use super::{
    Endpoint, Kernel, LargeBodies,
    context::{Decision, Phase},
    with_view,
};
use crate::{
    AppState,
    budget::BudgetView,
    error::GatewayError,
    identity::Identity,
    provider::{
        Provider, Providers, Routed,
        openai::{ChatFacts, ChatRewrite, RewriteError},
    },
    record::UsageRecorder,
    request_id::RequestId,
};

/// `POST /v1/chat/completions`. Runs after
/// [`crate::auth::require_identity_openai`].
///
/// The kernel's phases ([`super::kernel`]): the facts are read first (a bad
/// body is a 400 naming its field), then the model is routed by its exact
/// name ([`route`]; no provider, 404 `model_not_found`), then the rewrite
/// is decided, the request admitted, rewritten and sent. A name no provider
/// lists reaches the provider with `unlisted_models = "forward"`, if there
/// is one; admission decides what that costs (`budget::AdmitRequest::cost`,
/// told it was forwarded). A dated snapshot of a catalog model routes as
/// that model. One usage record, whatever happens, as on `/v1/messages`.
pub async fn chat_completions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    Kernel::new(&state, Endpoint::ChatCompletions, request_id, identity)
        .run(headers, body)
        .await
}

/// Where a Chat Completions request goes.
#[derive(Clone, Copy)]
pub(super) struct ChatRoute<'p> {
    pub(super) routed: Routed<'p>,
    /// The `[aliases]` entry the name sent was, and the target chosen.
    /// `None` for any other name, which goes as sent.
    pub(super) aliased: Option<Aliased<'p>>,
}

/// An `[aliases]` name and the target a request for it goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Aliased<'p> {
    /// The alias's name, as the operator configured it (and the client
    /// sent it): on the decision record and the usage log line, so an
    /// operator sees which alias each request used.
    pub(super) name: &'p str,
    /// The model the provider is asked for: the target's.
    pub(super) model: &'p str,
}

/// The provider for the exact model name sent, never its label: a cut or
/// malformed name has no exact form and routes nowhere. An `[aliases]`
/// name goes to its first target (5a slice 5, part 2; falling back to the
/// next before the first byte is part 3). A listed name goes to its
/// provider; any other goes to the provider forwarding unlisted models, or
/// nowhere. A `default_model` alone routes nothing; it prices what its own
/// provider forwards.
pub(super) fn route<'p>(providers: &'p Providers, facts: &ChatFacts) -> Option<ChatRoute<'p>> {
    let model = facts.model()?.exact()?;
    if let Some((name, targets)) = providers.alias_entry(model) {
        let first = targets.first()?;
        return Some(ChatRoute {
            routed: Routed {
                provider: first.provider,
                forwarded: false,
            },
            aliased: Some(Aliased {
                name,
                model: first.model,
            }),
        });
    }
    providers.route_chat(model).map(|routed| ChatRoute {
        routed,
        aliased: None,
    })
}

/// The body rewrite for one request, run after admission.
pub(super) struct Rewriting<'a> {
    large: &'a LargeBodies,
    rewrite: ChatRewrite,
    provider: &'a Provider,
}

impl<'a> Rewriting<'a> {
    /// The rewrite `prepare` decided for `provider`, bounded by `large`.
    pub(super) const fn new(
        large: &'a LargeBodies,
        rewrite: ChatRewrite,
        provider: &'a Provider,
    ) -> Self {
        Self {
            large,
            rewrite,
            provider,
        }
    }

    /// The body to send: on a blocking thread, bounded by `large`, for a
    /// large body that changes. After admission, so a failure here (a
    /// rewrite error, or no permit in time: 503) ends the request before it
    /// is sent: the record says it never reached the provider, and
    /// settlement releases its hold (`budget::settle`: `not_sent`, 0).
    pub(super) async fn run(
        self,
        recorder: UsageRecorder,
        view: &BudgetView,
        body: &Bytes,
    ) -> Result<(UsageRecorder, Bytes), Box<Response>> {
        let rewritten = if self.rewrite.is_noop() {
            Ok(Ok(body.clone()))
        } else {
            let (rewrite, body) = (self.rewrite, body.clone());
            self.large
                .run(body.len(), move || rewrite.apply_now(&body))
                .await
        };
        let error = match rewritten {
            Ok(Ok(body)) => return Ok((recorder, body)),
            Ok(Err(error)) => rewrite_failure(error, self.provider),
            Err(error) => error,
        };
        let mut recorder = recorder;
        Decision::refused(Phase::Send, Some(self.provider.slug()), error.reason())
            .write(&mut recorder);
        Err(Box::new(with_view(recorder.fail(error, None, false), view)))
    }
}

/// A rewrite that can't be done is Garmr's fault (a config gap, or a
/// drift between the facts and the rewrite): a 500 with static text,
/// logged with the reason, never the body. The one exception is a body
/// holding serde_json's reserved key, which only a client sends: a static
/// 400, logged at debug. Either way the record is not sent, so the hold
/// is released.
pub(super) fn rewrite_failure(error: RewriteError, provider: &Provider) -> GatewayError {
    if error == RewriteError::ReservedKey {
        tracing::debug!(
            provider = provider.slug(),
            reason = error.message(),
            "refused the request body"
        );
        return GatewayError::BadRequest(error.message());
    }
    tracing::error!(
        provider = provider.slug(),
        reason = error.message(),
        "cannot rewrite the request body"
    );
    GatewayError::Internal
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;

    use super::*;
    use crate::{
        budget::{
            settle::{SettleOutcome, budget_spend},
            test_support::admission,
        },
        config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
        error::ErrorShape,
        money::Micros,
        record::test_support::{Recorder, recorder_into},
    };

    const MODEL: &str = "llama3.1:latest";

    /// Anthropic plus a config-priced `ollama`, which injects stream usage
    /// and caps output.
    fn providers() -> Providers {
        let source = format!(
            r#"
[server]
listen_addr = "127.0.0.1:0"
[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[providers.models."{MODEL}"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 1000
max_output_tokens = 100
"#
        );
        let config = Config::parse(&source, |name| match name {
            ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
            DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
            _ => None,
        })
        .expect("config");
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers")
    }

    fn ollama(providers: &Providers) -> &Provider {
        providers.get("ollama").expect("ollama")
    }

    #[test]
    fn only_the_exact_name_of_a_listed_model_routes() {
        // Arrange
        let providers = providers();
        let parse = |body: String| ChatFacts::parse(body.as_bytes()).expect("facts");
        let listed = parse(format!(r#"{{"model":"{MODEL}"}}"#));
        let long = parse(format!(r#"{{"model":"{MODEL}{}"}}"#, "x".repeat(200)));
        let claude = parse(r#"{"model":"claude-sonnet-5-5"}"#.to_owned());
        let missing = parse("{}".to_owned());
        let invalid = parse(r#"{"model":"a b"}"#.to_owned());

        // Act + Assert
        assert_eq!(
            route(&providers, &listed).map(|to| to.routed.provider.slug()),
            Some("ollama")
        );
        for unrouted in [long, claude, missing, invalid] {
            assert!(route(&providers, &unrouted).is_none(), "{unrouted:?}");
        }
    }

    #[tokio::test]
    async fn a_rewrite_that_fails_after_admission_releases_the_hold() {
        // Arrange: a body the facts accepted, then one they wouldn't have
        // (a repeat of a field the rewrite sets), as if the two drifted.
        let providers = providers();
        let body = format!(r#"{{"model":"{MODEL}","stream":true}}"#);
        let facts = ChatFacts::parse(body.as_bytes()).expect("facts");
        let rewrite = ChatRewrite::for_provider(&facts, ollama(&providers)).expect("rewrite");
        let good = Bytes::from(body);
        let drifted = Bytes::from(format!(
            r#"{{"model":"{MODEL}","stream":true,"max_tokens":1,"max_tokens":2}}"#
        ));
        let sink = Arc::new(Recorder::default());
        let view = BudgetView::default();
        let ticket = admission();
        assert!(ticket.held > Micros::ZERO, "a strict hold");

        // Act
        let large = LargeBodies::default();
        let rewriting = || Rewriting {
            large: &large,
            rewrite: rewrite.clone(),
            provider: ollama(&providers),
        };
        let ok = rewriting().run(recorder_into(&sink), &view, &good).await;
        let failed = rewriting()
            .run(
                recorder_into(&sink)
                    .with_error_shape(ErrorShape::OpenAi)
                    .with_admission(ticket),
                &view,
                &drifted,
            )
            .await;

        // Assert: the good body is rewritten; the other is a 500 and its
        // record settles as never sent, with nothing counted.
        let Ok((recorder, sent)) = ok else {
            panic!("the accepted body is rewritten");
        };
        drop(recorder);
        assert!(
            sent.len() > good.len(),
            "include_usage and max_tokens added"
        );
        let Err(response) = failed else {
            panic!("the drifted body is refused");
        };
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 2);
        let failure = records
            .iter()
            .find(|record| record.status == Some(StatusCode::INTERNAL_SERVER_ERROR))
            .expect("the failure's record");
        let settled = budget_spend(failure).expect("the ticket is settled");
        assert_eq!(settled.outcome, SettleOutcome::NotSent);
        assert_eq!(settled.amount, Micros::ZERO);
        assert_eq!(settled.tokens, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_rewrite_with_no_permit_in_time_is_a_retryable_503_that_releases_the_hold() {
        // Arrange: a large body that needs rewriting, and no free permit.
        let providers = providers();
        let padding = "a".repeat(crate::provider::INLINE_PARSE_MAX_BYTES);
        let body = Bytes::from(format!(
            r#"{{"model":"{MODEL}","stream":true,"x":"{padding}"}}"#
        ));
        let facts = ChatFacts::parse(&body).expect("facts");
        let rewrite = ChatRewrite::for_provider(&facts, ollama(&providers)).expect("rewrite");
        let (large, _held) = LargeBodies::exhausted().await;
        let sink = Arc::new(Recorder::default());

        // Act
        let failed = Rewriting {
            large: &large,
            rewrite,
            provider: ollama(&providers),
        }
        .run(
            recorder_into(&sink).with_admission(admission()),
            &BudgetView::default(),
            &body,
        )
        .await;

        // Assert
        let Err(response) = failed else {
            panic!("no permit, no rewrite");
        };
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["x-should-retry"], "true");
        let records = sink.0.lock().unwrap();
        let settled = budget_spend(&records[0]).expect("settled");
        assert_eq!(settled.outcome, SettleOutcome::NotSent);
        assert_eq!(settled.amount, Micros::ZERO);
    }

    #[test]
    fn every_rewrite_error_but_the_reserved_key_is_an_internal_error() {
        // Arrange
        let providers = providers();

        for error in [
            RewriteError::UnknownMaximum,
            RewriteError::NotParsedBody,
            RewriteError::Internal,
        ] {
            // Act
            let mapped = rewrite_failure(error, ollama(&providers));

            // Assert: never a 400 carrying body text.
            assert!(matches!(mapped, GatewayError::Internal), "{error:?}");
        }
    }

    #[test]
    fn the_reserved_key_is_the_clients_error_with_static_text() {
        // Arrange
        let providers = providers();

        // Act
        let mapped = rewrite_failure(RewriteError::ReservedKey, ollama(&providers));

        // Assert
        assert!(
            matches!(
                mapped,
                GatewayError::BadRequest("the request body holds a reserved JSON key")
            ),
            "{mapped:?}"
        );
    }
}
