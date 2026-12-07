//! Metrics for `/v1/chat/completions`: each request's series names its
//! provider, and its model when that provider lists it. The live check
//! against Ollama found every Ollama model counted as `model="other"`,
//! because the labels came only from Anthropic's catalog.

use crate::common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use common::{
    RecordingSink, alice_store,
    openai::{OLLAMA_MODEL, astra, chat, fixture, openai_answering, providers, strict, text},
};
use garmr::{
    AppState,
    budget::BudgetGate,
    build_app,
    metrics::{Gauges, Metrics, MetricsSink, ModelLabels, render},
    provider::Providers,
};
use serde_json::json;
use tower::ServiceExt;
use wiremock::ResponseTemplate;

/// The gateway as `main` wires it: the sink counts into `metrics`, with
/// labels from every provider.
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
async fn requests_to_two_providers_are_labelled_by_provider_and_listed_model() {
    // Arrange
    let answer = |name| ResponseTemplate::new(200).set_body_raw(fixture(name), "application/json");
    let openai = openai_answering(answer("openai_chat_completion.json")).await;
    let ollama = openai_answering(answer("ollama_chat_completion.json")).await;
    let providers = providers(&openai.uri(), &ollama.uri());
    let metrics = Arc::new(Metrics::new(false));
    let to_openai = counted(&providers, strict(&providers, "openai"), &metrics);
    let to_ollama = counted(&providers, strict(&providers, "ollama"), &metrics);
    let llama = json!({"model": OLLAMA_MODEL, "messages": [{"role": "user", "content": "hi"}]});
    let unknown = json!({"model": "made-up", "messages": [{"role": "user", "content": "hi"}]});

    // Act
    for (app, body) in [
        (
            to_openai.clone(),
            astra(json!({"max_completion_tokens": 50})),
        ),
        (to_ollama.clone(), llama),
        (to_ollama, unknown),
    ] {
        let response = app.oneshot(chat(&body)).await.unwrap();
        let _ = text(response).await; // the record is written when the body ends
    }

    // Assert
    let text = render(&metrics, &Gauges::default());
    let team = "payments";
    for line in [
        format!(
            "garmr_requests_total{{model=\"gpt-6-astra\",provider=\"openai\",status=\"200\",team=\"{team}\"}} 1\n"
        ),
        format!(
            "garmr_requests_total{{model=\"{OLLAMA_MODEL}\",provider=\"ollama\",status=\"200\",team=\"{team}\"}} 1\n"
        ),
        format!(
            "garmr_requests_total{{model=\"other\",provider=\"none\",status=\"{}\",team=\"{team}\"}} 1\n",
            StatusCode::NOT_FOUND.as_u16()
        ),
        format!(
            "garmr_spend_usd_micros_total{{model=\"{OLLAMA_MODEL}\",provider=\"ollama\",team=\"{team}\"}} 0\n"
        ),
    ] {
        assert!(text.contains(&line), "{line}in\n{text}");
    }
    assert!(
        text.contains("garmr_tokens_total{model=\"gpt-6-astra\",provider=\"openai\""),
        "{text}"
    );
    assert!(!text.contains("made-up"), "{text}");
}
