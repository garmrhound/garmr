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

use time::UtcDateTime;

use super::{Exchange, LargeBodies, body_rejection, read_facts, with_view};
use crate::{
    AppState,
    budget::BudgetView,
    error::{ErrorShape, GatewayError},
    identity::Identity,
    provider::{
        Provider, Providers, Routed,
        openai::{ChatFacts, ChatRewrite, RequestedModel, RewriteError},
    },
    record::UsageRecorder,
    request_id::RequestId,
};

/// `POST /v1/chat/completions`. Runs after
/// [`crate::auth::require_identity_openai`].
///
/// The facts are read first (a bad body is a 400 naming its field), then
/// the model is routed by its exact name (no provider, 404
/// `model_not_found`), then the request is admitted, rewritten and sent.
/// A name no provider lists reaches the provider with `unlisted_models =
/// "forward"`, if there is one; admission decides what that costs
/// (`budget::AdmitRequest::cost`, told it was forwarded). A dated
/// snapshot of a catalog model routes as that model.
/// One usage record, whatever happens, as on `/v1/messages`.
pub async fn chat_completions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let started_at = UtcDateTime::now();
    // Until routed, the recorder is built as `Exchange` builds it.
    let recorder = UsageRecorder::start(
        Arc::clone(&state.usage_sink),
        request_id.clone(),
        Arc::clone(&identity),
    )
    .with_error_shape(ErrorShape::OpenAi);
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return recorder.fail(body_rejection(rejection), None, false),
    };
    let facts = match read_facts(&state.large_bodies, &body, ChatFacts::parse).await {
        Ok(facts) => facts,
        Err(error) => return recorder.fail(error, None, false),
    };
    let recorder = recorder.with_model(facts.model().map(|model| model.label().to_owned()));
    let Some(Routed {
        provider,
        forwarded,
    }) = route(&state.providers, &facts)
    else {
        tracing::info!(
            model = facts.model().map(RequestedModel::label),
            "no OpenAI Chat provider serves the requested model"
        );
        return recorder.fail(GatewayError::ModelNotFound, None, false);
    };
    let recorder = recorder.with_provider(provider.slug());
    // Decided before admission: a config gap holds nothing.
    let rewrite = match ChatRewrite::for_provider(&facts, provider) {
        Ok(rewrite) => rewrite,
        Err(error) => return recorder.fail(rewrite_failure(error, provider), None, false),
    };
    let exchange = Exchange::new(
        &state,
        provider,
        (request_id, identity, started_at),
        ErrorShape::OpenAi,
    );
    let (recorder, view) = match exchange
        .admit(recorder, facts.into(), body.len(), forwarded)
        .await
    {
        Ok(admitted) => admitted,
        Err(refused) => return *refused,
    };
    let rewriting = Rewriting {
        large: &state.large_bodies,
        rewrite,
        provider,
    };
    let (recorder, body) = match rewriting.run(recorder, &view, &body).await {
        Ok(rewritten) => rewritten,
        Err(failed) => return *failed,
    };
    exchange.send(recorder, &view, body, &headers).await
}

/// The provider for the exact model name sent, never its label: a cut or
/// malformed name has no exact form and routes nowhere. A listed name goes
/// to its provider; any other goes to the provider forwarding unlisted
/// models, or nowhere. A `default_model` alone routes nothing; it prices
/// what its own provider forwards.
fn route<'p>(providers: &'p Providers, facts: &ChatFacts) -> Option<Routed<'p>> {
    let model = facts.model()?.exact()?;
    providers.route_chat(model)
}

/// The body rewrite for one request, run after admission.
struct Rewriting<'a> {
    large: &'a LargeBodies,
    rewrite: ChatRewrite,
    provider: &'a Provider,
}

impl Rewriting<'_> {
    /// The body to send: on a blocking thread, bounded by `large`, for a
    /// large body that changes. After admission, so a failure here (a
    /// rewrite error, or no permit in time: 503) ends the request before it
    /// is sent: the record says it never reached the provider, and
    /// settlement releases its hold (`budget::settle`: `not_sent`, 0).
    async fn run(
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
        Err(Box::new(with_view(recorder.fail(error, None, false), view)))
    }
}

/// A rewrite that can't be done is Garmr's fault (a config gap, or a
/// drift between the facts and the rewrite), never the client's: a 500
/// with static text. Logged with the reason, never the body.
fn rewrite_failure(error: RewriteError, provider: &Provider) -> GatewayError {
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
            route(&providers, &listed).map(|routed| routed.provider.slug()),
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
            rewrite,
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
    fn every_rewrite_error_is_an_internal_error() {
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
}
