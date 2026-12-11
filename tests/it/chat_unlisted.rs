//! `unlisted_models = "forward"` against a fake OpenAI: a model no
//! provider lists goes to the forward provider, is held on tokens only and
//! settles at its real tokens and $0, flagged `unpriced`. No real API is
//! ever called.

use crate::common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use common::{
    RecordingSink, Step, alice_store,
    gate::FakeGate,
    openai::{
        OPENAI_KEY, OPENAI_KEY_ENV, app, book, chat, fixture, only_request, openai_answering, text,
        untouched,
    },
    scripted_upstream,
};
use garmr::{
    AppState,
    budget::{
        AdmitError, BudgetGate,
        settle::{SettleOutcome, budget_spend},
    },
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    metrics::{Gauges, Metrics, MetricsSink, ModelLabels, render},
    money::Micros,
    policy::Enforcement,
    pricing::UNPRICED_FLAG,
    provider::Providers,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::ResponseTemplate;

const UNLISTED: &str = "gpt-5.4-nano";
const SNAPSHOT: &str = "gpt-5.4-nano-2026-03-17";

/// OpenAI on its catalog with `openai_extra`, and a config-priced vLLM
/// with `vllm_extra`.
fn providers_with(
    openai: &str,
    openai_extra: &str,
    vllm: &str,
    vllm_extra: &str,
) -> Arc<Providers> {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[upstream]
base_url = "http://127.0.0.1:9"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{openai}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"
{openai_extra}

[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "{vllm}/v1"
{vllm_extra}
[providers.models."qwen3"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096
"#
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-unused".to_string()),
        OPENAI_KEY_ENV => Some(OPENAI_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("test config is valid");
    Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    )
}

/// OpenAI forwarding unlisted models.
fn forwarding(openai: &str) -> Arc<Providers> {
    providers_with(
        openai,
        "unlisted_models = \"forward\"",
        "http://127.0.0.1:9",
        "",
    )
}

fn strict(providers: &Providers, slug: &str) -> Arc<FakeGate> {
    FakeGate::priced_by(
        Enforcement::Strict,
        Micros::new(1_000_000_000),
        book(providers, slug),
    )
}

fn unlisted(extra: Value) -> Value {
    let mut body = json!({
        "model": UNLISTED,
        "max_completion_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    });
    if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        body.extend(extra.clone());
    }
    body
}

/// OpenAI's documented completion, answered by a dated snapshot the
/// catalog doesn't list.
fn snapshot_completion() -> String {
    fixture("openai_chat_completion.json").replace("\"gpt-6-astra\"", &format!("\"{SNAPSHOT}\""))
}

#[tokio::test]
async fn an_unlisted_model_is_forwarded_and_settles_its_real_tokens_at_nothing() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200).set_body_raw(snapshot_completion(), "application/json"),
    )
    .await;
    let providers = forwarding(&openai.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));
    let sent = unlisted(json!({}));

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: sent as is (a hosted provider's body is never capped).
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .contains_key("x-garmr-budget-remaining-usd"),
        "the budget headers apply"
    );
    let _ = text(response).await; // the record is written when the body ends
    let (_, body) = only_request(&openai).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream, sent);
    let records = sink.reports();
    let record = &records[0];
    assert_eq!(record.provider.as_deref(), Some("openai"));
    assert_eq!(record.model.as_deref(), Some(UNLISTED));
    assert_eq!(record.response_model.as_deref(), Some(SNAPSHOT));
    let ticket = record.admission.as_ref().expect("admitted");
    assert!(ticket.unpriced);
    assert!(
        ticket.held > Micros::ZERO,
        "held at the dearest reachable rates"
    );
    assert_eq!(ticket.estimated_cost, Micros::ZERO, "but never counted");
    assert!(ticket.held_tokens > 16);
    let settled = budget_spend(record).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.tokens, 29);
    assert_eq!(settled.flags, [UNPRICED_FLAG]);
}

#[tokio::test]
async fn an_unlisted_model_is_a_404_when_no_provider_forwards() {
    // Arrange
    let openai = untouched().await;
    let providers = providers_with(&openai.uri(), "", "http://127.0.0.1:9", "");
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app.oneshot(chat(&unlisted(json!({})))).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["error"]["code"], "model_not_found");
    assert!(sink.reports()[0].admission.is_none());
}

#[tokio::test]
async fn a_blocked_unpriced_model_is_a_403_model_not_priced_never_sent() {
    // Arrange: the org's `on_unpriced_model = "block"`, as the gate says.
    let openai = untouched().await;
    let providers = forwarding(&openai.uri());
    let (app, sink) = app(
        Arc::clone(&providers),
        FakeGate::refusing(AdmitError::ModelNotPriced),
    );

    // Act
    let response = app.oneshot(chat(&unlisted(json!({})))).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["x-should-retry"], "false");
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["error"]["code"], "model_not_priced");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    let records = sink.reports();
    assert_eq!(records[0].provider.as_deref(), Some("openai"));
    assert!(records[0].admission.is_none(), "nothing held");
}

#[tokio::test]
async fn an_unpriced_stream_without_usage_counts_its_token_estimate() {
    // Arrange: OpenAI's stream with its usage chunk cut out.
    let stream: String = fixture("openai_chat_stream.sse")
        .split("\n\n")
        .filter(|event| !event.contains("\"usage\":{"))
        .map(|event| format!("{event}\n\n"))
        .collect();
    let openai = scripted_upstream("text/event-stream", vec![Step::Send(stream)]).await;
    let providers = forwarding(&openai);
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&unlisted(json!({"stream": true}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let records = sink.reports();
    let record = &records[0];
    assert!(record.usage_uncertain);
    let ticket = record.admission.as_ref().expect("admitted");
    let settled = budget_spend(record).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::Incomplete);
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.tokens, ticket.held_tokens);
    assert!(
        settled.flags.contains(&UNPRICED_FLAG),
        "{:?}",
        settled.flags
    );
}

#[tokio::test]
async fn a_forwarded_unpriced_stream_says_its_estimate_is_unpriced() {
    // Arrange
    let openai = scripted_upstream(
        "text/event-stream",
        vec![Step::Send(fixture("openai_chat_stream.sse"))],
    )
    .await;
    let providers = forwarding(&openai);
    let (app, _) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&unlisted(json!({"stream": true}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-garmr-cost-usd"], "0.000000");
    assert_eq!(response.headers()["x-garmr-cost-basis"], "unpriced");
    let _ = text(response).await;
}

#[tokio::test]
async fn a_forwarded_unpriced_answer_settles_at_nothing_and_says_so() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200).set_body_raw(snapshot_completion(), "application/json"),
    )
    .await;
    let providers = forwarding(&openai.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app.oneshot(chat(&unlisted(json!({})))).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-garmr-cost-usd"], "0.000000");
    assert_eq!(response.headers()["x-garmr-cost-basis"], "unpriced");
    let _ = text(response).await;
    let settled = budget_spend(&sink.reports()[0]).expect("settled");
    assert_eq!(settled.amount, Micros::ZERO);
}

#[tokio::test]
async fn a_forwarding_provider_s_default_model_prices_and_caps_a_forwarded_model() {
    // Arrange: vLLM forwards, with a default model at $1 / $2 per million.
    let vllm = openai_answering(ResponseTemplate::new(200).set_body_raw(
        fixture("openai_chat_completion.json").replace("gpt-6-astra", "mistral-7b"),
        "application/json",
    ))
    .await;
    let providers = providers_with(
        "http://127.0.0.1:9",
        "",
        &vllm.uri(),
        "unlisted_models = \"forward\"\n\
         default_model = { input_usd_per_mtok = \"1\", output_usd_per_mtok = \"2\", \
         context_window = 8192, max_output_tokens = 512 }",
    );
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));
    let sent = json!({"model": "mistral-7b", "messages": [{"role": "user", "content": "hi"}]});

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: capped at the default's maximum; priced at its rates.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&vllm).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["max_tokens"], 512);
    let records = sink.reports();
    let ticket = records[0].admission.as_ref().expect("admitted");
    assert!(!ticket.unpriced);
    assert!(ticket.held > Micros::ZERO);
    let settled = budget_spend(&records[0]).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert_eq!(settled.amount, Micros::new(19 + 20));
    assert!(!settled.flags.contains(&UNPRICED_FLAG));
}

/// The gateway as `main` wires it, counting into `metrics`.
fn counted(
    providers: &Arc<Providers>,
    gate: Arc<dyn BudgetGate>,
    metrics: &Arc<Metrics>,
) -> Router {
    let sink = Arc::new(garmr::record::outbox::Outbox::gateway(
        Some(Arc::new(MetricsSink::new(
            Arc::clone(metrics),
            Arc::new(ModelLabels::from_providers(providers)),
        ))),
        Arc::new(garmr::record::outbox::Forward(Arc::new(
            RecordingSink::default(),
        ))),
    ));
    let state = AppState::from_providers(Arc::new(alice_store()), Arc::clone(providers), gate)
        .with_usage_sink(sink)
        .with_metrics(Arc::clone(metrics));
    build_app(state)
}

#[tokio::test]
async fn a_forwarded_model_is_counted_as_other_under_its_provider() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200).set_body_raw(snapshot_completion(), "application/json"),
    )
    .await;
    let providers = forwarding(&openai.uri());
    let metrics = Arc::new(Metrics::new(false));
    let app = counted(&providers, strict(&providers, "openai"), &metrics);

    // Act
    let response = app.oneshot(chat(&unlisted(json!({})))).await.unwrap();
    let _ = text(response).await;

    // Assert: a bounded model label, real tokens, no spend.
    let text = render(&metrics, &Gauges::default());
    for line in [
        "garmr_requests_total{model=\"other\",provider=\"openai\",status=\"200\",team=\"payments\"} 1\n",
        "garmr_spend_usd_micros_total{model=\"other\",provider=\"openai\",team=\"payments\"} 0\n",
        "garmr_unpriced_requests_total{provider=\"openai\"} 1\n",
    ] {
        assert!(text.contains(line), "{line}in\n{text}");
    }
    assert!(
        text.contains("garmr_tokens_total{model=\"other\",provider=\"openai\""),
        "{text}"
    );
    assert!(!text.contains(UNLISTED), "{text}");
}

const DATED: &str = "gpt-6-astra-2026-11-01";

/// A request for `model`, capped, as a client sends it.
fn asking_for(model: &str, extra: Value) -> Value {
    let mut body = unlisted(extra);
    body["model"] = json!(model);
    body
}

#[tokio::test]
async fn a_dated_snapshot_of_a_listed_model_is_priced_never_forwarded_at_nothing() {
    // Arrange: the response names the same snapshot.
    let openai = openai_answering(ResponseTemplate::new(200).set_body_raw(
        fixture("openai_chat_completion.json").replace("\"gpt-6-astra\"", &format!("\"{DATED}\"")),
        "application/json",
    ))
    .await;
    let providers = forwarding(&openai.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));
    let sent = asking_for(DATED, json!({}));

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: sent and recorded under the name the client used.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&openai).await;
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), sent);
    let records = sink.reports();
    assert_eq!(records[0].model.as_deref(), Some(DATED));
    let ticket = records[0].admission.as_ref().expect("admitted");
    assert!(!ticket.unpriced && ticket.model_listed);
    assert!(ticket.held > Micros::ZERO);
    let settled = budget_spend(&records[0]).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert!(settled.amount > Micros::ZERO);
    assert!(!settled.flags.contains(&UNPRICED_FLAG));
}

#[tokio::test]
async fn a_streamed_dated_snapshot_is_priced() {
    // Arrange
    let stream =
        fixture("openai_chat_stream.sse").replace("\"gpt-6-astra\"", &format!("\"{DATED}\""));
    let openai = scripted_upstream("text/event-stream", vec![Step::Send(stream)]).await;
    let providers = forwarding(&openai);
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&asking_for(DATED, json!({"stream": true}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let records = sink.reports();
    assert!(!records[0].usage_uncertain);
    let settled = budget_spend(&records[0]).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert!(settled.amount > Micros::ZERO);
}

#[tokio::test]
async fn a_dated_snapshot_whose_response_names_no_model_counts_its_estimate() {
    // Arrange: a response with no `model` field.
    let mut answer: Value = serde_json::from_str(&fixture("openai_chat_completion.json")).unwrap();
    answer.as_object_mut().unwrap().remove("model");
    let openai = openai_answering(ResponseTemplate::new(200).set_body_json(answer)).await;
    let providers = forwarding(&openai.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&asking_for(DATED, json!({}))))
        .await
        .unwrap();

    // Assert: Astra's dearest-rate estimate, never $0.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let records = sink.reports();
    let ticket = records[0].admission.as_ref().expect("admitted");
    let settled = budget_spend(&records[0]).expect("settled");
    assert_eq!(settled.amount, ticket.estimated_cost);
    assert!(settled.amount > Micros::ZERO);
    assert!(!settled.flags.contains(&UNPRICED_FLAG));
}

#[tokio::test]
async fn a_suffix_that_is_not_a_date_is_still_an_unlisted_model() {
    // Arrange
    let openai = openai_answering(ResponseTemplate::new(200).set_body_raw(
        fixture("openai_chat_completion.json").replace("\"gpt-6-astra\"", "\"gpt-6-astra-pro\""),
        "application/json",
    ))
    .await;
    let providers = forwarding(&openai.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&asking_for("gpt-6-astra-pro", json!({}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let records = sink.reports();
    assert!(records[0].admission.as_ref().expect("admitted").unpriced);
    let settled = budget_spend(&records[0]).expect("settled");
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.flags, [UNPRICED_FLAG]);
}
