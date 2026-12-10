//! `[aliases]` on `/v1/chat/completions` (5a slice 5, part 2): a name the
//! operator maps to `<provider>:<model>` targets is sent to its first
//! target, with `model` set to the target's, and is held, priced, recorded
//! and settled exactly as a request naming that target would be, and the
//! record and the route's decision name the alias. An alias with several
//! targets is held at the dearest of them (part 3b, [`dearest_hold`]);
//! falling back to a later target is part 3c. No real API is ever called.

use crate::common;

use std::{
    io,
    sync::{Arc, Mutex},
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY,
    openai::{
        OPENAI_KEY, OPENAI_KEY_ENV, app, astra, chat, fixture, only_request, openai_answering,
        strict, text, untouched,
    },
};
use garmr::{
    budget::settle::budget_spend,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    money::Micros,
    provider::Providers,
    proxy::context::DECISION_TARGET,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing_subscriber::EnvFilter;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

/// OpenAI on its catalog, a config-priced vLLM listing `qwen3`, and three
/// aliases: `chat` (vLLM first, then OpenAI), and the pinned `local`
/// (vLLM) and `hosted` (OpenAI).
fn providers(openai: &str, vllm: &str) -> Arc<Providers> {
    providers_with(openai, vllm, "")
}

/// [`providers`], with `extra` TOML added before `[aliases]` (more
/// `[[providers]]` entries) and at the end of it (more aliases): `extra`
/// is split at a line holding only `---`.
fn providers_with(openai: &str, vllm: &str, extra: &str) -> Arc<Providers> {
    let (more_providers, more_aliases) = extra.split_once("\n---\n").unwrap_or((extra, ""));
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{openai}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"

[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "{vllm}/v1"
[providers.models."qwen3"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096
{more_providers}

[aliases]
chat = ["vllm:qwen3", "openai:gpt-6-astra"]
hosted = ["openai:gpt-6-astra"]
local = ["vllm:qwen3"]
{more_aliases}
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
        Providers::from_config(config.upstream.as_ref(), &config.providers)
            .and_then(|providers| providers.with_aliases(&config.aliases))
            .expect("providers"),
    )
}

/// OpenAI's documented completion, as `model` answers it.
fn completion(model: &str) -> ResponseTemplate {
    let body =
        fixture("openai_chat_completion.json").replace("\"gpt-6-astra\"", &format!("\"{model}\""));
    ResponseTemplate::new(200).set_body_raw(body, "application/json")
}

fn asking_for(model: &str) -> Value {
    json!({
        "model": model,
        "max_completion_tokens": 16,
        "messages": [{"role": "user", "content": "chat"}],
    })
}

#[tokio::test]
async fn a_pinned_alias_counts_exactly_as_a_request_for_its_target() {
    // Arrange: the same request twice, once naming the alias and once its
    // target, each against a fresh vLLM. (A pinned alias, so part 3's hold
    // at the dearest of several targets doesn't apply.)
    let mut seen = Vec::new();
    for model in ["local", "qwen3"] {
        let vllm = openai_answering(completion("qwen3")).await;
        let openai = untouched().await;
        let providers = providers(&openai.uri(), &vllm.uri());
        let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

        // Act
        let response = app.oneshot(chat(&asking_for(model))).await.unwrap();

        // Assert (each): answered by vLLM, never OpenAI.
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        let cost = response.headers()["x-garmr-cost-usd"].clone();
        let _ = text(response).await;
        let (_, body) = only_request(&vllm).await;
        let upstream: Value = serde_json::from_slice(&body).unwrap();
        let record = sink.reports().remove(0);
        seen.push((upstream, record, cost));
    }

    // Assert: vLLM was asked for `qwen3`, with the same body and the same
    // cap either way; the messages, which also say "chat", go as sent.
    let (alias_body, alias, alias_cost) = &seen[0];
    let (direct_body, direct, direct_cost) = &seen[1];
    assert_eq!(alias_body["model"], "qwen3");
    assert_eq!(alias_body["messages"][0]["content"], "chat");
    assert_eq!(alias_body, direct_body);
    // One record, naming the provider and model that served it, held and
    // settled exactly as the direct request.
    assert_eq!(alias.provider.as_deref(), Some("vllm"));
    assert_eq!(alias.model.as_deref(), Some("qwen3"));
    let (held, direct_held) = (
        alias.admission.as_ref().expect("admitted"),
        direct.admission.as_ref().expect("admitted"),
    );
    assert!(held.held > Micros::ZERO);
    assert_eq!(held.held, direct_held.held);
    assert_eq!(held.held_tokens, direct_held.held_tokens);
    let settled = budget_spend(alias).expect("settled");
    assert!(settled.amount > Micros::ZERO, "priced at vLLM's rates");
    assert_eq!(settled, budget_spend(direct).expect("settled"));
    assert_eq!(alias_cost, direct_cost);
}

#[tokio::test]
async fn an_alias_with_several_targets_goes_to_the_first() {
    // Arrange
    let vllm = openai_answering(completion("qwen3")).await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

    // Act
    let response = app.oneshot(chat(&asking_for("chat"))).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&vllm).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["model"], "qwen3");
    assert_eq!(sink.reports()[0].provider.as_deref(), Some("vllm"));
}

#[tokio::test]
async fn a_pinned_alias_at_a_hosted_provider_changes_only_the_model() {
    // Arrange
    let openai = openai_answering(completion("gpt-6-astra")).await;
    let vllm = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));
    let sent = astra(json!({"model": "hosted", "max_completion_tokens": 16}));

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: a hosted provider's caps pass through; only `model` changed.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&openai).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        upstream,
        astra(json!({"max_completion_tokens": 16})),
        "the target's name, nothing else"
    );
    let record = &sink.reports()[0];
    assert_eq!(record.provider.as_deref(), Some("openai"));
    assert_eq!(record.model.as_deref(), Some("gpt-6-astra"));
    assert!(budget_spend(record).expect("settled").amount > Micros::ZERO);
}

#[tokio::test]
async fn an_alias_name_is_matched_exactly() {
    // Arrange: an alias is the operator's exact name; no case folding,
    // snapshot or Ollama resolution applies to it.
    let openai = untouched().await;
    let vllm = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

    for model in ["Chat", "chat-2026-01-01", "chat:latest"] {
        // Act
        let response = app.clone().oneshot(chat(&asking_for(model))).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{model}");
    }
    assert!(sink.reports().iter().all(|r| r.admission.is_none()));
}

/// Log lines captured as JSON, with decision records on.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// Set with `set_default`; `#[tokio::test]` runs every task on the
    /// test's own thread, so the admission task's records arrive too.
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(EnvFilter::new(format!("info,{DECISION_TARGET}=debug")))
            .with_writer(move || writer.clone())
            .finish()
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The route phase's decision records.
    fn route_decisions(&self) -> Vec<Value> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a JSON line"))
            .filter(|line| line["target"] == DECISION_TARGET && line["fields"]["phase"] == "route")
            .map(|line| line["fields"].clone())
            .collect()
    }
}

#[tokio::test]
async fn the_record_and_the_route_decision_name_the_alias_sent() {
    // Arrange: one request naming the alias `chat`, one naming its target,
    // each against a fresh vLLM; the capture starts once all is built.
    let mut setups = Vec::new();
    for model in ["chat", "qwen3"] {
        let vllm = openai_answering(completion("qwen3")).await;
        let openai = untouched().await;
        let providers = providers(&openai.uri(), &vllm.uri());
        let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));
        setups.push((model, app, sink, vllm, openai));
    }
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.subscriber());

    // Act
    let mut records = Vec::new();
    for (model, app, sink, _vllm, _openai) in &setups {
        let response = app.clone().oneshot(chat(&asking_for(model))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        let _ = text(response).await;
        records.push(sink.reports().remove(0));
    }

    // Assert: the alias is named beside the target's model, and only when
    // the client sent one.
    assert_eq!(records[0].alias.as_deref(), Some("chat"));
    assert_eq!(records[0].model.as_deref(), Some("qwen3"));
    assert_eq!(records[1].alias, None);
    let routes = captured.route_decisions();
    assert_eq!(routes.len(), 2, "{}", captured.text());
    assert_eq!(routes[0]["outcome"], "aliased");
    assert_eq!(routes[0]["alias"], "chat");
    assert_eq!(routes[0]["provider"], "vllm");
    assert_eq!(routes[1]["outcome"], "routed");
    assert!(routes[1].get("alias").is_none(), "{:?}", routes[1]);
    // The record's own route row names it too, for the decision store.
    let route_row = |record: &garmr::record::UsageRecord| {
        record
            .decisions
            .iter()
            .find(|row| row.phase == "route")
            .cloned()
            .expect("a route row")
    };
    let aliased = route_row(&records[0]);
    assert_eq!(
        (
            aliased.outcome,
            aliased.alias.as_deref(),
            aliased.provider.as_deref()
        ),
        ("aliased", Some("chat"), Some("vllm"))
    );
    let routed = route_row(&records[1]);
    assert_eq!((routed.outcome, routed.alias), ("routed", None));
}

#[tokio::test]
async fn the_estimate_of_an_alias_is_the_estimate_of_its_target() {
    // Arrange
    let vllm = untouched().await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));
    let estimate = |model: &str| {
        Request::post("/garmr/v1/estimate/chat/completions")
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(asking_for(model).to_string()))
            .unwrap()
    };

    // Act
    let mut answers = Vec::new();
    for model in ["local", "qwen3"] {
        let response = app.clone().oneshot(estimate(model)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        answers.push(serde_json::from_str::<Value>(&text(response).await).unwrap());
    }

    // Assert: the same cost and hold, sending and recording nothing.
    let (alias, direct) = (&answers[0], &answers[1]);
    assert_eq!(alias["admitted"], true, "{alias}");
    assert_eq!(alias["estimate"], direct["estimate"]);
    assert_eq!(alias["hold"], direct["hold"]);
    assert_ne!(alias["estimate"]["cost_usd"], "0.000000", "{alias}");
    assert!(sink.reports().is_empty(), "an estimate records nothing");
}

#[tokio::test]
async fn an_escaped_model_key_naming_an_alias_is_sent_with_the_target_s_model() {
    // Arrange: `model` spelled with a JSON escape, which decodes to the
    // same key; the provider must see one `model`, the target's.
    let vllm = openai_answering(completion("qwen3")).await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));
    let raw = r#"{"model": "local", "max_completion_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}"#;
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(raw))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&vllm).await;
    let sent = String::from_utf8(body).unwrap();
    assert_eq!(sent.matches("model").count(), 1, "{sent}");
    let upstream: Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(upstream["model"], "qwen3");
    assert_eq!(sink.reports()[0].alias.as_deref(), Some("local"));
}

#[tokio::test]
async fn an_ollama_spelled_target_is_sent_as_written_and_priced_as_the_listed_model() {
    // Arrange: an Ollama provider listing `llama3.1:latest`, and an alias
    // whose target spells it as Ollama resolves it, `llama3.1`.
    let ollama = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("ollama_chat_completion.json"), "application/json"),
    )
    .await;
    let vllm = untouched().await;
    let openai = untouched().await;
    let extra = format!(
        r#"
[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "{}/v1"
quirks = ["ollama"]
[providers.models."llama3.1:latest"]
input_usd_per_mtok = "0.25"
output_usd_per_mtok = "0.75"
context_window = 131072
max_output_tokens = 8192
---
llama = ["ollama:llama3.1"]
"#,
        ollama.uri()
    );
    let providers = providers_with(&openai.uri(), &vllm.uri(), &extra);
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "ollama"));

    // Act
    let response = app.oneshot(chat(&asking_for("llama"))).await.unwrap();

    // Assert: Ollama is asked for the target as written, and the request
    // is held and settled at the listed model's rates.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&ollama).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["model"], "llama3.1");
    let record = &sink.reports()[0];
    assert_eq!(record.provider.as_deref(), Some("ollama"));
    assert_eq!(record.alias.as_deref(), Some("llama"));
    assert!(record.admission.as_ref().expect("admitted").held > Micros::ZERO);
    assert!(budget_spend(record).expect("settled").amount > Micros::ZERO);
}

#[tokio::test]
async fn a_streamed_alias_to_a_config_priced_target_asks_for_usage_and_settles_from_it() {
    // Arrange
    let stream = fixture("ollama_chat_stream_usage.sse").replace("llama3.1:latest", "qwen3");
    let vllm =
        openai_answering(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
            .await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));
    let mut sent = asking_for("local");
    sent["stream"] = json!(true);

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: the target's name, usage asked for, the cap the hold took.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&vllm).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["model"], "qwen3");
    assert_eq!(upstream["stream_options"]["include_usage"], true);
    assert_eq!(upstream["max_tokens"], 16);
    let record = &sink.reports()[0];
    assert!(record.stream);
    assert!(!record.usage_uncertain, "the stream's usage was read");
    assert!(record.usage.is_some());
    assert!(budget_spend(record).expect("settled").amount > Micros::ZERO);
}

#[tokio::test]
async fn an_alias_goes_to_its_target_even_beside_a_forwarding_provider() {
    // Arrange: a provider that forwards every unlisted name, which would
    // take `local` if it were no alias.
    let forwarder = untouched().await;
    let vllm = openai_answering(completion("qwen3")).await;
    let openai = untouched().await;
    let extra = format!(
        r#"
[[providers]]
slug = "router"
format = "openai_chat"
base_url = "{}/v1"
unlisted_models = "forward"
default_model = {{ input_usd_per_mtok = "1", output_usd_per_mtok = "1", context_window = 8192, max_output_tokens = 1024 }}
"#,
        forwarder.uri()
    );
    let providers = providers_with(&openai.uri(), &vllm.uri(), &extra);
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

    // Act
    let response = app.oneshot(chat(&asking_for("local"))).await.unwrap();

    // Assert: vLLM answered (the forwarder's mock would fail on a call).
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&vllm).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["model"],
        "qwen3"
    );
    assert_eq!(sink.reports()[0].provider.as_deref(), Some("vllm"));
}

#[tokio::test]
async fn an_alias_name_on_v1_messages_is_not_an_alias() {
    // Arrange: Anthropic configured, and a Messages request naming the
    // Chat alias `chat`. Aliases serve `/v1/chat/completions` only.
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            std::fs::read_to_string("tests/fixtures/stream_complete.sse").unwrap(),
            "text/event-stream",
        ))
        .expect(1)
        .mount(&anthropic)
        .await;
    let vllm = untouched().await;
    let openai = untouched().await;
    let extra = format!(
        r#"
[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "{}"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"
"#,
        anthropic.uri()
    );
    let providers = providers_with(&openai.uri(), &vllm.uri(), &extra);
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "anthropic"));
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"model": "chat", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]})
                .to_string(),
        ))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let _ = text(response).await;

    // Assert: sent to Anthropic with `model` as the client wrote it, never
    // to the alias's targets, and the record names no alias.
    assert_eq!(status, StatusCode::OK);
    let (_, body) = only_request(&anthropic).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["model"],
        "chat"
    );
    let record = &sink.reports()[0];
    assert_eq!(record.provider.as_deref(), Some("anthropic"));
    assert_eq!(record.model.as_deref(), Some("chat"));
    assert_eq!(record.alias, None);
}

#[tokio::test]
async fn an_aliased_request_refused_at_admission_holds_nothing_and_names_alias_and_target() {
    // Arrange: the alias `local` (vLLM's `qwen3`) under a strict budget
    // already used up; neither provider may be called.
    let vllm = untouched().await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let gate = common::gate::FakeGate::priced_by(
        garmr::policy::Enforcement::Strict,
        Micros::new(1),
        common::openai::book(&providers, "vllm"),
    );
    gate.set_spent(Micros::new(1));
    let (app, sink) = app(Arc::clone(&providers), gate.clone());

    // Act
    let response = app.oneshot(chat(&asking_for("local"))).await.unwrap();
    let status = response.status();
    let reason = response.headers()["x-garmr-reason"].clone();
    let _ = text(response).await;

    // Assert: a budget refusal, nothing more held, and a record naming the
    // alias beside its target's model, its admit row refused.
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(reason, "budget_exhausted");
    assert_eq!(gate.spent(), Micros::new(1), "nothing held");
    let record = &sink.reports()[0];
    assert_eq!(record.alias.as_deref(), Some("local"));
    assert_eq!(record.model.as_deref(), Some("qwen3"));
    let rows: Vec<_> = record
        .decisions
        .iter()
        .map(|row| (row.phase, row.outcome, row.alias.as_deref()))
        .collect();
    assert_eq!(
        rows,
        [
            ("read", "accepted", None),
            ("route", "aliased", Some("local")),
            ("admit", "refused", None),
        ]
    );
}

/// Part 3b: an alias with several targets is held once, at the dearest
/// target's reservation, against the real in-memory gate (ephemeral mode's
/// dev key, a strict $5 daily cap), and settles at the book of the target
/// that answered, releasing the rest. Aliases of one name length each, so
/// every body is the same size and only the targets differ.
mod dearest_hold {
    use super::*;
    use crate::ephemeral::{DEV_KEY, budget, dev_gateway, send};

    const EXTRA: &str = "\n---\nastr = [\"openai:gpt-6-astra\"]\nqwen = [\"vllm:qwen3\"]\n";

    fn gateway(openai: &str, vllm: &str) -> axum::Router {
        dev_gateway(
            providers_with(openai, vllm, EXTRA),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", "5")],
        )
    }

    fn post(path: &str, model: &str) -> Request<Body> {
        Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {DEV_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(asking_for(model).to_string()))
            .unwrap()
    }

    fn usd(value: &Value) -> Micros {
        Micros::parse_usd(value.as_str().expect("a decimal string")).expect("dollars")
    }

    async fn estimate(app: &axum::Router, model: &str) -> Value {
        let (status, answer) = send(app, post("/garmr/v1/estimate/chat/completions", model)).await;
        assert_eq!(status, StatusCode::OK, "{model}: {answer}");
        assert_eq!(answer["admitted"], true, "{model}: {answer}");
        answer
    }

    /// What the dev key has left today, from `GET /garmr/v1/budget`.
    async fn remaining(app: &axum::Router) -> Micros {
        let (status, answer) = send(app, budget(DEV_KEY)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        usd(&answer["budgets"][0]["remaining_usd"])
    }

    #[tokio::test]
    async fn an_alias_is_held_at_its_dearest_target_and_estimated_at_its_first() {
        // Arrange: nothing is sent.
        let (openai, vllm) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri());

        // Act
        let chat = estimate(&app, "chat").await;
        let first = estimate(&app, "qwen").await;
        let dearest = estimate(&app, "astr").await;

        // Assert: the hold is OpenAI's (the dearer), the estimate vLLM's
        // (where the request goes); the dearer is dearer.
        assert!(
            usd(&dearest["hold"]["usd"]) > usd(&first["hold"]["usd"]),
            "the test needs OpenAI dearer: {dearest} {first}"
        );
        assert_eq!(chat["hold"], dearest["hold"], "{chat}");
        assert_eq!(chat["estimate"], first["estimate"], "{chat}");
    }

    #[tokio::test]
    async fn an_alias_settles_at_the_target_that_answered_releasing_the_rest_of_its_hold() {
        // Arrange: the same request twice, by the alias and by a pinned
        // alias of its first target, each on a fresh gateway and vLLM.
        let mut seen = Vec::new();
        for model in ["chat", "qwen"] {
            let vllm = openai_answering(completion("qwen3")).await;
            let openai = untouched().await;
            let app = gateway(&openai.uri(), &vllm.uri());
            let limit = remaining(&app).await;
            let held = usd(&estimate(&app, model).await["hold"]["usd"]);

            // Act
            let response = app
                .clone()
                .oneshot(post("/v1/chat/completions", model))
                .await;
            let response = response.unwrap();

            // Assert (each): vLLM answered; the hold was the estimate's;
            // what is spent afterwards is the settled cost alone.
            assert_eq!(response.status(), StatusCode::OK, "{model}");
            let headers = response.headers().clone();
            let _ = text(response).await;
            assert_eq!(headers["x-garmr-cost-basis"], "settled", "{model}");
            let cost = usd(&Value::String(
                headers["x-garmr-cost-usd"].to_str().unwrap().to_owned(),
            ));
            let left_while_held = usd(&Value::String(
                headers["x-garmr-budget-remaining-usd"]
                    .to_str()
                    .unwrap()
                    .to_owned(),
            ));
            assert_eq!(left_while_held, limit.checked_sub(held).unwrap(), "{model}");
            let spent = limit.checked_sub(remaining(&app).await).unwrap();
            assert_eq!(spent, cost, "{model}: settled, the rest released");
            seen.push((held, cost));
        }

        // Assert: the alias held more (OpenAI's reservation) but cost
        // exactly what vLLM's answer costs by vLLM's book.
        let ((alias_held, alias_cost), (first_held, first_cost)) = (seen[0], seen[1]);
        assert!(alias_held > first_held, "{alias_held} vs {first_held}");
        assert_eq!(alias_cost, first_cost);
        assert!(alias_cost > Micros::ZERO);
    }

    #[tokio::test]
    async fn an_alias_whose_dearest_target_would_pass_the_cap_is_refused_and_nothing_is_sent() {
        // Arrange: a daily cap between the first target's hold and the
        // dearest's.
        let (openai, vllm) = (untouched().await, untouched().await);
        let probe = gateway(&openai.uri(), &vllm.uri());
        let first = usd(&estimate(&probe, "qwen").await["hold"]["usd"]);
        let dearest = usd(&estimate(&probe, "astr").await["hold"]["usd"]);
        let cap = Micros::new((first.get() + dearest.get()) / 2).to_string();
        let app = dev_gateway(
            providers_with(&openai.uri(), &vllm.uri(), EXTRA),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", &cap)],
        );

        // Act
        let first_alone = estimate(&app, "qwen").await;
        let (status, answer) = send(&app, post("/v1/chat/completions", "chat")).await;

        // Assert: its first target alone would fit; the alias does not,
        // and neither provider is called (the mocks check).
        assert_eq!(first_alone["admitted"], true);
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
        assert_eq!(
            answer["error"]["garmr"]["reason"], "budget_exhausted",
            "{answer}"
        );
    }
}
