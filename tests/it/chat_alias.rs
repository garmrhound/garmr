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

/// Part 3c: an alias with several targets tries the next when one fails
/// before the first byte (it can't be reached, or answers 401, 403, 429 or
/// a 5xx), under the one hold admission took for the dearest; settles by
/// the book of the target that answered; and never retries once a status
/// was passed on or a byte of a body was. `chat` is vLLM then OpenAI.
mod fallback {
    use super::*;
    use crate::ephemeral::{DEV_KEY, budget, dev_gateway, send};

    /// `astr` (OpenAI alone), `slowchat` (a vLLM with a one-second read
    /// timeout, then OpenAI) and `deadchat` (nothing listening, then
    /// OpenAI).
    fn extra(slow: &str) -> String {
        format!(
            r#"
[[providers]]
slug = "slow"
format = "openai_chat"
base_url = "{slow}/v1"
connect_timeout_secs = 1
read_timeout_secs = 1
[providers.models."qwen3-slow"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096

[[providers]]
slug = "dead"
format = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[providers.models."qwen3-dead"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096
---
astr = ["openai:gpt-6-astra"]
slowchat = ["slow:qwen3-slow", "openai:gpt-6-astra"]
deadchat = ["dead:qwen3-dead", "openai:gpt-6-astra"]
triple = ["dead:qwen3-dead", "vllm:qwen3", "openai:gpt-6-astra"]
deadone = ["dead:qwen3-dead"]
slowone = ["slow:qwen3-slow"]
"#
        )
    }

    fn gateway(openai: &str, vllm: &str, slow: &str) -> axum::Router {
        dev_gateway(
            providers_with(openai, vllm, &extra(slow)),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", "5")],
        )
    }

    fn post(model: &str) -> Request<Body> {
        Request::post("/v1/chat/completions")
            .header(header::AUTHORIZATION, format!("Bearer {DEV_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(asking_for(model).to_string()))
            .unwrap()
    }

    fn usd(text: &str) -> Micros {
        Micros::parse_usd(text).expect("dollars")
    }

    async fn remaining(app: &axum::Router) -> Micros {
        let (status, answer) = send(app, budget(DEV_KEY)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        usd(answer["budgets"][0]["remaining_usd"].as_str().unwrap())
    }

    /// A fake answering `status` once with a small JSON error body, and
    /// failing the test if called again.
    async fn failing_once(status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_raw(r#"{"error":{"message":"no"}}"#, "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// OpenAI answering once, and failing the test if called again.
    async fn openai_once() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completion("gpt-6-astra"))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// What one request costs, settled, and what the budget then shows
    /// spent: `(status, cost, spent, model sent to OpenAI)`.
    async fn run(app: &axum::Router, model: &str) -> (StatusCode, Micros, Micros) {
        let limit = remaining(app).await;
        let response = app.clone().oneshot(post(model)).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let _ = text(response).await;
        let cost = headers
            .get("x-garmr-cost-usd")
            .map_or(Micros::ZERO, |value| usd(value.to_str().unwrap()));
        let spent = limit.checked_sub(remaining(app).await).unwrap();
        (status, cost, spent)
    }

    /// What `astr` (OpenAI's model, pinned) costs for the same request.
    async fn openai_alone() -> Micros {
        let openai = openai_once().await;
        let (vllm, slow) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());
        let (status, cost, _) = run(&app, "astr").await;
        assert_eq!(status, StatusCode::OK);
        cost
    }

    #[tokio::test]
    async fn each_status_that_means_try_elsewhere_falls_back_and_settles_at_the_answering_book() {
        let expected = openai_alone().await;
        assert!(expected > Micros::ZERO);
        for failure in [503, 500, 502, 429, 401, 403] {
            // Arrange: vLLM fails once; OpenAI answers once.
            let vllm = failing_once(failure).await;
            let openai = openai_once().await;
            let slow = untouched().await;
            let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

            // Act
            let (status, cost, spent) = run(&app, "chat").await;

            // Assert: OpenAI's answer, priced by OpenAI's book exactly as
            // the pinned `astr` is, and only that counted; the failed
            // attempt cost nothing.
            assert_eq!(status, StatusCode::OK, "{failure}");
            assert_eq!(cost, expected, "{failure}");
            assert_eq!(spent, cost, "{failure}");
            let (_, sent) = only_request(&openai).await;
            let sent: Value = serde_json::from_slice(&sent).unwrap();
            assert_eq!(sent["model"], "gpt-6-astra", "{failure}");
        }
    }

    #[tokio::test]
    async fn a_target_that_cannot_be_reached_falls_back() {
        // Arrange: nothing listens at `dead`'s port.
        let openai = openai_once().await;
        let (vllm, slow) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, cost, spent) = run(&app, "deadchat").await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cost, openai_alone().await);
        assert_eq!(spent, cost);
    }

    #[tokio::test]
    async fn an_alias_falls_back_twice_and_settles_at_the_third_target_s_book() {
        // Arrange: `triple`: nothing listens at `dead`, vLLM answers 503
        // once, OpenAI answers once (the mocks fail the test on a second
        // call to either).
        let vllm = failing_once(503).await;
        let openai = openai_once().await;
        let slow = untouched().await;
        let metrics = Arc::new(garmr::metrics::Metrics::new(false));
        let app = crate::ephemeral::dev_gateway_counted(
            providers_with(&openai.uri(), &vllm.uri(), &extra(&slow.uri())),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", "5")],
            Arc::clone(&metrics),
        );

        // Act
        let (status, cost, spent) = run(&app, "triple").await;

        // Assert: OpenAI's answer, priced exactly as the pinned `astr` is
        // and only that counted; each failed attempt counted once, by the
        // provider that failed.
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cost, openai_alone().await);
        assert_eq!(spent, cost);
        let (_, sent) = only_request(&openai).await;
        let sent: Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(sent["model"], "gpt-6-astra");
        assert_eq!(fallbacks(&metrics, "dead", "upstream_unavailable"), Some(1));
        assert_eq!(fallbacks(&metrics, "vllm", "upstream_error"), Some(1));
        assert_eq!(fallbacks(&metrics, "openai", "upstream_error"), None);
    }

    /// A listener whose accept queue is full, so a new connection to it
    /// hangs until the client's connect timeout (stock Linux drops a SYN
    /// that a full queue can't take; with `tcp_abort_on_overflow` set it
    /// would be reset instead): the listener, the connections that filled
    /// it (kept open), and its base URL. Full once two connects in a row
    /// hang, so one slow connect on a busy runner isn't taken for it.
    #[cfg(target_os = "linux")]
    async fn hung_listener() -> (tokio::net::TcpListener, Vec<tokio::net::TcpStream>, String) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut filled = Vec::new();
        let mut hung = 0;
        for _ in 0..64 {
            let connect = tokio::net::TcpStream::connect(addr);
            match tokio::time::timeout(std::time::Duration::from_millis(300), connect).await {
                Ok(Ok(stream)) => {
                    filled.push(stream);
                    hung = 0;
                }
                Ok(Err(error)) => panic!("connect: {error}"),
                Err(_) if hung == 1 => return (listener, filled, format!("http://{addr}")),
                Err(_) => hung += 1,
            }
        }
        panic!("the accept queue never filled");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_target_whose_connect_times_out_falls_back() {
        // Arrange: `hung` never completes a connection (nothing was sent,
        // so nothing can have been generated); OpenAI answers once.
        let (_listener, _filled, hung) = hung_listener().await;
        let openai = openai_once().await;
        let vllm = untouched().await;
        let extra = format!(
            r#"
[[providers]]
slug = "hung"
format = "openai_chat"
base_url = "{hung}/v1"
connect_timeout_secs = 1
[providers.models."qwen3-hung"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096
---
hungchat = ["hung:qwen3-hung", "openai:gpt-6-astra"]
"#
        );
        let metrics = Arc::new(garmr::metrics::Metrics::new(false));
        let app = crate::ephemeral::dev_gateway_counted(
            providers_with(&openai.uri(), &vllm.uri(), &extra),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", "5")],
            Arc::clone(&metrics),
        );

        // Act
        let (status, cost, spent) = run(&app, "hungchat").await;

        // Assert: OpenAI's answer at OpenAI's book; the hung attempt cost
        // nothing and is counted as a timeout.
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cost, openai_alone().await);
        assert_eq!(spent, cost);
        assert_eq!(fallbacks(&metrics, "hung", "upstream_timeout"), Some(1));
    }

    #[tokio::test]
    async fn a_target_that_times_out_after_the_request_was_sent_does_not_fall_back() {
        // Arrange: `slow` takes the request and answers after its read
        // timeout. It may have generated, so trying OpenAI could count one
        // answer while two were paid for: the attempts end there.
        let slow = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(completion("qwen3-slow").set_delay(std::time::Duration::from_secs(3)))
            .mount(&slow)
            .await;
        let (openai, vllm) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, cost, spent) = run(&app, "slowchat").await;

        // Assert: the timeout the client would get without an alias, its
        // usage unknown, so the estimate is counted.
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(cost > Micros::ZERO);
        assert_eq!(spent, cost);
    }

    #[tokio::test]
    async fn any_other_status_is_the_answer_and_nothing_else_is_tried() {
        for answered in [400, 404, 422] {
            // Arrange
            let vllm = failing_once(answered).await;
            let (openai, slow) = (untouched().await, untouched().await);
            let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

            // Act
            let (status, cost, spent) = run(&app, "chat").await;

            // Assert: vLLM's status (its body replaced, as for any
            // self-hosted error), at $0; OpenAI never called.
            assert_eq!(status.as_u16(), answered);
            assert_eq!((cost, spent), (Micros::ZERO, Micros::ZERO), "{answered}");
        }
    }

    #[tokio::test]
    async fn a_stream_whose_first_byte_arrived_is_never_retried() {
        // Arrange: vLLM answers 200 and a stream cut short (no usage, no
        // `[DONE]`): bytes reached the client, so OpenAI is never tried.
        let vllm = openai_answering(ResponseTemplate::new(200).set_body_raw(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "text/event-stream",
        ))
        .await;
        let (openai, slow) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());
        let mut body = asking_for("chat");
        body["stream"] = json!(true);
        let request = Request::post("/v1/chat/completions")
            .header(header::AUTHORIZATION, format!("Bearer {DEV_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();

        // Act
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let streamed = text(response).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert!(streamed.contains("hi"), "{streamed}");
    }

    /// The status, `x-garmr-reason`, `x-should-retry` and `retry-after`
    /// of one request, and what it cost and counted.
    async fn refused(
        app: &axum::Router,
        model: &str,
    ) -> (
        StatusCode,
        Option<String>,
        Option<String>,
        Option<String>,
        Micros,
        Micros,
    ) {
        let limit = remaining(app).await;
        let response = app.clone().oneshot(post(model)).await.unwrap();
        let status = response.status();
        let header_of = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|value| value.to_str().unwrap().to_string())
        };
        let (reason, retry, after) = (
            header_of("x-garmr-reason"),
            header_of("x-should-retry"),
            header_of("retry-after"),
        );
        let cost = header_of("x-garmr-cost-usd").map_or(Micros::ZERO, |value| usd(&value));
        let body = text(response).await;
        assert!(
            !body.contains("\"no\""),
            "the provider's body is never passed on: {body}"
        );
        let spent = limit.checked_sub(remaining(app).await).unwrap();
        (status, reason, retry, after, cost, spent)
    }

    #[tokio::test]
    async fn when_every_target_fails_the_alias_answers_a_retryable_503_and_costs_nothing() {
        // Arrange: both fail; OpenAI (hosted) answers 429.
        let vllm = failing_once(503).await;
        let openai = failing_once(429).await;
        let slow = untouched().await;
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, reason, retry, after, cost, spent) = refused(&app, "chat").await;

        // Assert: each called once (the mocks check); ADR 0006's retryable
        // 503 with its own reason, never the last provider's answer, at $0.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reason.as_deref(), Some("alias_unavailable"));
        assert_eq!(retry.as_deref(), Some("true"));
        assert_eq!(after.as_deref(), Some("1"));
        assert_eq!((cost, spent), (Micros::ZERO, Micros::ZERO));
    }

    #[tokio::test]
    async fn a_pinned_alias_whose_provider_fails_answers_a_retryable_503() {
        for failure in [503, 500, 502, 429] {
            // Arrange: `local` is pinned to vLLM, which fails once.
            let vllm = failing_once(failure).await;
            let (openai, slow) = (untouched().await, untouched().await);
            let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

            // Act
            let (status, reason, retry, _, cost, spent) = refused(&app, "local").await;

            // Assert: never another provider (OpenAI is untouched), at $0.
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{failure}");
            assert_eq!(reason.as_deref(), Some("alias_unavailable"), "{failure}");
            assert_eq!(retry.as_deref(), Some("true"), "{failure}");
            assert_eq!((cost, spent), (Micros::ZERO, Micros::ZERO), "{failure}");
        }
    }

    #[tokio::test]
    async fn a_refused_operator_key_on_the_last_target_stays_the_502_with_no_retry() {
        for (model, code) in [("local", 401), ("local", 403), ("chat", 401)] {
            // Arrange: the last target (vLLM pinned, or OpenAI after vLLM
            // fell back on a 503) refuses the operator's key: a
            // misconfiguration retrying can't fix, so not the alias's 503.
            let (vllm, openai) = if model == "local" {
                (failing_once(code).await, untouched().await)
            } else {
                (failing_once(503).await, failing_once(code).await)
            };
            let slow = untouched().await;
            let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

            // Act
            let (status, reason, retry, _, cost, spent) = refused(&app, model).await;

            // Assert
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{model} {code}");
            assert_eq!(reason.as_deref(), Some("upstream_unavailable"));
            assert_eq!(retry, None, "{model} {code}");
            assert_eq!((cost, spent), (Micros::ZERO, Micros::ZERO));
        }
    }

    #[tokio::test]
    async fn a_pinned_alias_that_times_out_after_sending_is_the_504_at_the_estimate() {
        // Arrange: `slowone` is pinned to `slow`, which takes the request
        // and answers after its read timeout: it may have generated.
        let slow = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(completion("qwen3-slow").set_delay(std::time::Duration::from_secs(3)))
            .mount(&slow)
            .await;
        let (openai, vllm) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, cost, spent) = run(&app, "slowone").await;

        // Assert: not the alias's 503 at $0.
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(cost > Micros::ZERO);
        assert_eq!(spent, cost);
    }

    #[tokio::test]
    async fn a_pinned_alias_whose_provider_cannot_be_reached_answers_a_retryable_503() {
        // Arrange: `deadone` is pinned to `dead`, where nothing listens.
        let (openai, vllm, slow) = (untouched().await, untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, reason, retry, _, cost, spent) = refused(&app, "deadone").await;

        // Assert
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reason.as_deref(), Some("alias_unavailable"));
        assert_eq!(retry.as_deref(), Some("true"));
        assert_eq!((cost, spent), (Micros::ZERO, Micros::ZERO));
    }

    #[tokio::test]
    async fn the_last_target_s_retry_after_in_seconds_is_kept() {
        // Arrange: OpenAI asks for 30 seconds on its 429.
        let openai = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
            .expect(1)
            .mount(&openai)
            .await;
        let (vllm, slow) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, reason, _, after, _, _) = refused(&app, "astr").await;

        // Assert: a client told to come back in a second would retry
        // thirty times into the provider's limit.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reason.as_deref(), Some("alias_unavailable"));
        assert_eq!(after.as_deref(), Some("30"));
    }

    #[tokio::test]
    async fn a_pinned_alias_still_passes_on_an_answer_that_is_not_a_failure() {
        // Arrange: vLLM refuses the request itself (a 400): the client's
        // to fix, so it is the answer, as without an alias.
        let vllm = failing_once(400).await;
        let (openai, slow) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, cost, _) = run(&app, "local").await;

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(cost, Micros::ZERO);
    }

    #[tokio::test]
    async fn the_same_model_by_its_own_name_still_answers_as_its_provider_does() {
        // Arrange: `qwen3` is vLLM's listed name, not an alias.
        let vllm = failing_once(503).await;
        let (openai, slow) = (untouched().await, untouched().await);
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());

        // Act
        let (status, reason, _, _, _, _) = refused(&app, "qwen3").await;

        // Assert: vLLM's 503, its body replaced as for any self-hosted
        // error, and no alias reason.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reason.as_deref(), Some("upstream_error"));
    }

    #[tokio::test]
    async fn the_last_failure_is_on_the_send_decision() {
        // Arrange
        let vllm = failing_once(503).await;
        let openai = failing_once(429).await;
        let slow = untouched().await;
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());
        let captured = Captured::default();
        let _guard = tracing::subscriber::set_default(captured.subscriber());

        // Act
        let (status, ..) = refused(&app, "chat").await;

        // Assert: vLLM fell back, OpenAI's 429 failed the request, and
        // its decision says why.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let sends: Vec<_> = captured
            .text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a JSON line"))
            .filter(|line| line["target"] == DECISION_TARGET && line["fields"]["phase"] == "send")
            .map(|line| {
                let fields = &line["fields"];
                (
                    fields["outcome"].clone(),
                    fields["provider"].clone(),
                    fields["reason"].clone(),
                    fields["upstream_status"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sends,
            [
                (
                    json!("fell_back"),
                    json!("vllm"),
                    json!("upstream_error"),
                    json!(503)
                ),
                (
                    json!("failed"),
                    json!("openai"),
                    json!("upstream_error"),
                    json!(429)
                ),
            ],
            "{}",
            captured.text()
        );
    }

    #[tokio::test]
    async fn the_record_and_each_send_decision_name_every_attempt() {
        // Arrange
        let vllm = failing_once(503).await;
        let openai = openai_once().await;
        let slow = untouched().await;
        let app = gateway(&openai.uri(), &vllm.uri(), &slow.uri());
        let captured = Captured::default();
        let _guard = tracing::subscriber::set_default(captured.subscriber());

        // Act
        let (status, _, _) = run(&app, "chat").await;

        // Assert: vLLM fell back on a 503, OpenAI answered; the one usage
        // line names the provider and model that answered, and the alias.
        assert_eq!(status, StatusCode::OK);
        let lines: Vec<Value> = captured
            .text()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect();
        let sends: Vec<_> = lines
            .iter()
            .filter(|line| line["target"] == DECISION_TARGET && line["fields"]["phase"] == "send")
            .map(|line| {
                let fields = &line["fields"];
                (
                    fields["outcome"].clone(),
                    fields["provider"].clone(),
                    fields["reason"].clone(),
                    fields["upstream_status"].clone(),
                )
            })
            .collect();
        assert_eq!(
            sends,
            [
                (
                    json!("fell_back"),
                    json!("vllm"),
                    json!("upstream_error"),
                    json!(503)
                ),
                (json!("answered"), json!("openai"), Value::Null, json!(200)),
            ],
            "{}",
            captured.text()
        );
        let usage: Vec<_> = lines
            .iter()
            .filter(|line| {
                line["fields"]["alias"] == "chat" && line["fields"]["kind"] == "model_call"
            })
            .map(|line| &line["fields"])
            .collect();
        assert_eq!(usage.len(), 1, "{}", captured.text());
        assert_eq!(usage[0]["provider"], "openai");
        assert_eq!(usage[0]["model"], "gpt-6-astra");
    }

    #[tokio::test]
    async fn a_gate_that_priced_no_later_target_never_falls_back() {
        // Arrange: a gate pricing vLLM alone (its tickets carry no later
        // target), so nothing could price OpenAI's answer.
        let vllm = failing_once(503).await;
        let openai = untouched().await;
        let providers = providers(&openai.uri(), &vllm.uri());
        let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

        // Act
        let response = app.oneshot(chat(&asking_for("chat"))).await.unwrap();
        let status = response.status();
        let _ = text(response).await;

        // Assert: vLLM's 503 (body replaced), recorded at vLLM.
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let records = sink.reports();
        assert_eq!(records[0].provider.as_deref(), Some("vllm"));
    }

    /// `garmr_alias_fallbacks_total`'s line for `provider` and `reason`.
    fn fallbacks(metrics: &garmr::metrics::Metrics, provider: &str, reason: &str) -> Option<u64> {
        let text = garmr::metrics::render(metrics, &garmr::metrics::Gauges::default());
        let prefix =
            format!("garmr_alias_fallbacks_total{{provider=\"{provider}\",reason=\"{reason}\"}} ");
        text.lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .map(|value| value.parse().expect("a count"))
    }

    #[tokio::test]
    async fn each_fallback_is_counted_by_the_provider_that_failed_and_why() {
        // Arrange: vLLM answers 503 then 401; `dead` refuses connections;
        // OpenAI answers the three requests.
        let vllm = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&vllm)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&vllm)
            .await;
        let openai = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completion("gpt-6-astra"))
            .expect(3)
            .mount(&openai)
            .await;
        let slow = untouched().await;
        let metrics = Arc::new(garmr::metrics::Metrics::new(false));
        let app = crate::ephemeral::dev_gateway_counted(
            providers_with(&openai.uri(), &vllm.uri(), &extra(&slow.uri())),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", "5")],
            Arc::clone(&metrics),
        );

        // Act
        for model in ["chat", "chat", "deadchat"] {
            let response = app.clone().oneshot(post(model)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{model}");
            let _ = text(response).await;
        }

        // Assert: one per failed attempt, by the provider that failed and
        // the reason its send decision gives; OpenAI, which answered, has
        // none.
        assert_eq!(fallbacks(&metrics, "vllm", "upstream_error"), Some(1));
        assert_eq!(fallbacks(&metrics, "vllm", "upstream_unavailable"), Some(1));
        assert_eq!(fallbacks(&metrics, "dead", "upstream_unavailable"), Some(1));
        assert_eq!(fallbacks(&metrics, "openai", "upstream_error"), None);
    }

    #[tokio::test]
    async fn a_request_that_never_falls_back_counts_no_fallback() {
        // Arrange: a pinned alias whose provider fails, and a two-target
        // alias whose first answers.
        let vllm = failing_once(503).await;
        let openai = openai_once().await;
        let slow = untouched().await;
        let metrics = Arc::new(garmr::metrics::Metrics::new(false));
        let app = crate::ephemeral::dev_gateway_counted(
            providers_with(&openai.uri(), &vllm.uri(), &extra(&slow.uri())),
            &[("GARMR_DEV_KEY", DEV_KEY), ("GARMR_DEV_DAILY_USD", "5")],
            Arc::clone(&metrics),
        );

        // Act
        for model in ["local", "hosted"] {
            let response = app.clone().oneshot(post(model)).await.unwrap();
            let _ = text(response).await;
        }

        // Assert: the family is written with no series.
        let text = garmr::metrics::render(&metrics, &garmr::metrics::Gauges::default());
        assert!(
            text.contains("# TYPE garmr_alias_fallbacks_total counter"),
            "{text}"
        );
        assert!(!text.contains("garmr_alias_fallbacks_total{"), "{text}");
    }
}

/// 5c task 4: an alias's callout sees every target, so a fallback never
/// reaches a target the operator's policy wasn't asked about.
mod callouts {
    use super::*;

    use std::time::Duration;

    use common::{RecordingSink, alice_store};
    use garmr::{
        AppState, build_app,
        callout::{
            Grants,
            client::CalloutClient,
            policy::{PolicyCallouts, PolicyEntry},
        },
        config::OnFailure,
    };
    use http_body_util::BodyExt;

    async fn callout(decision: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(decision.to_owned()))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    fn gateway(
        providers: Arc<Providers>,
        check: &MockServer,
    ) -> (axum::Router, Arc<RecordingSink>) {
        let url = format!("{}/check", check.uri()).parse().expect("URL");
        let client = CalloutClient::new(url, Duration::from_millis(200), None).expect("client");
        let entry = PolicyEntry::new("targets", OnFailure::Deny, Grants::default(), client);
        let sink = Arc::new(RecordingSink::default());
        let gate = strict(&providers, "vllm");
        let state = AppState::from_providers(Arc::new(alice_store()), providers, gate)
            .with_callouts(PolicyCallouts::from_entries(vec![entry]))
            .with_usage_sink(sink.clone());
        (build_app(state), sink)
    }

    async fn received(server: &MockServer) -> Vec<Value> {
        server
            .received_requests()
            .await
            .expect("recording")
            .iter()
            .map(|request| serde_json::from_slice(&request.body).expect("JSON"))
            .collect()
    }

    #[tokio::test]
    async fn an_alias_s_callout_names_the_alias_and_every_target_in_order() {
        // Arrange: `chat` is vLLM's `qwen3`, then OpenAI's `gpt-6-astra`.
        let vllm = openai_answering(completion("qwen3")).await;
        let openai = untouched().await;
        let check = callout(r#"{"decision":"allow"}"#).await;
        let (app, _sink) = gateway(providers(&openai.uri(), &vllm.uri()), &check);

        // Act
        let response = app.oneshot(chat(&asking_for("chat"))).await.unwrap();

        // Assert: the first target is the routed one, and both are listed.
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.into_body().collect().await.unwrap();
        let bodies = received(&check).await;
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["provider"], "vllm");
        assert_eq!(bodies[0]["model"], "qwen3");
        assert_eq!(bodies[0]["alias"], "chat");
        assert_eq!(
            bodies[0]["alias_targets"],
            json!([
                {"provider": "vllm", "model": "qwen3"},
                {"provider": "openai", "model": "gpt-6-astra"},
            ])
        );
    }

    /// [`gateway`] on ephemeral mode's real in-memory gate (the dev key, a
    /// strict $5 daily cap), which holds an alias at its dearest target.
    fn memory_gateway(
        providers: Arc<Providers>,
        check: &MockServer,
    ) -> (axum::Router, Arc<RecordingSink>) {
        use crate::ephemeral::DEV_KEY;
        use garmr::{
            control::{
                ControlCache,
                dev::{DevKey, EphemeralSource, dev_snapshot},
            },
            store::memory_store,
        };
        let EphemeralSource::Dev(settings) = EphemeralSource::from_env(|name: &str| {
            (name == "GARMR_DEV_KEY").then(|| DEV_KEY.to_owned())
        })
        .expect("valid") else {
            panic!("the dev identity");
        };
        let key = DevKey::resolve(settings.key).expect("key");
        let snapshot = dev_snapshot(key.sha256(), settings.daily_limit, &providers.catalogs());
        let cache = Arc::new(ControlCache::new(snapshot));
        let (gate, _settles) = memory_store(Arc::clone(&cache), 10);
        let url = format!("{}/check", check.uri()).parse().expect("URL");
        let client = CalloutClient::new(url, Duration::from_millis(200), None).expect("client");
        let entry = PolicyEntry::new("targets", OnFailure::Deny, Grants::default(), client);
        let sink = Arc::new(RecordingSink::default());
        let state = AppState::from_providers(cache, providers, Arc::new(gate))
            .with_callouts(PolicyCallouts::from_entries(vec![entry]))
            .with_usage_sink(sink.clone());
        (build_app(state), sink)
    }

    #[tokio::test]
    async fn an_alias_s_callout_gets_the_dearest_target_s_estimate_the_amount_held() {
        // Arrange: OpenAI's `gpt-6-astra`, the fallback, costs more than
        // vLLM's `qwen3`, the first target.
        let vllm = openai_answering(completion("qwen3")).await;
        let openai = untouched().await;
        let check = callout(r#"{"decision":"allow"}"#).await;
        let (app, sink) = memory_gateway(providers(&openai.uri(), &vllm.uri()), &check);
        let request = Request::post("/v1/chat/completions")
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", crate::ephemeral::DEV_KEY),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(asking_for("chat").to_string()))
            .unwrap();

        // Act
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.into_body().collect().await.unwrap();

        // Assert: a fallback can't spend more than the callout was shown.
        let record = sink.reports().remove(0);
        let admission = record.admission.as_ref().expect("admitted");
        assert!(
            admission.held > admission.estimated_cost,
            "the fallback is dearer: {admission:?}"
        );
        let shown = received(&check).await[0]["cost_estimate_usd"]
            .as_str()
            .map(|usd| Micros::parse_usd(usd).expect("dollars"));
        assert_eq!(shown, Some(admission.held));
    }

    #[tokio::test]
    async fn a_model_named_directly_has_no_alias_or_targets() {
        // Arrange
        let vllm = openai_answering(completion("qwen3")).await;
        let openai = untouched().await;
        let check = callout(r#"{"decision":"allow"}"#).await;
        let (app, _sink) = gateway(providers(&openai.uri(), &vllm.uri()), &check);

        // Act
        let response = app.oneshot(chat(&asking_for("qwen3"))).await.unwrap();

        // Assert: both keys are present and null, as the schema requires.
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.into_body().collect().await.unwrap();
        let body = &received(&check).await[0];
        assert_eq!(body["alias"], Value::Null);
        assert_eq!(body["alias_targets"], Value::Null);
        assert!(body.as_object().unwrap().contains_key("alias_targets"));
    }

    #[tokio::test]
    async fn a_denied_alias_reaches_no_target_and_never_falls_back() {
        // Arrange: neither target may be called.
        let vllm = untouched().await;
        let openai = untouched().await;
        let check = callout(r#"{"decision":"deny","reason":"no_aliases"}"#).await;
        let (app, sink) = gateway(providers(&openai.uri(), &vllm.uri()), &check);

        // Act
        let response = app.oneshot(chat(&asking_for("chat"))).await.unwrap();

        // Assert: refused, nothing held, no send row and no fallback.
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()["x-garmr-reason"], "callout_denied");
        let _ = response.into_body().collect().await.unwrap();
        let record = sink.reports().remove(0);
        assert!(record.admission.is_none(), "nothing held");
        assert!(
            record.decisions.iter().all(|row| row.phase != "send"),
            "never sent: {:?}",
            record.decisions
        );
    }
}
