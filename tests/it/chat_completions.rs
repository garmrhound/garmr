//! `POST /v1/chat/completions` against a fake OpenAI and a fake Ollama:
//! wiremock for JSON and for inspecting what goes upstream, the scripted
//! server for streams. No real API is ever called.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, Step, alice_store,
    gate::{FakeGate, allow_all},
    openai::{
        CHAT_PATH, OLLAMA_MAX_OUTPUT, OLLAMA_MODEL, OPENAI_KEY, allow_all_for, app, astra, chat,
        fixture, only_request, openai_answering, providers, strict, text, untouched,
    },
    scripted_upstream,
};
use garmr::{
    AppState,
    budget::{
        AdmitError, BudgetScope,
        settle::{SettleOutcome, budget_spend},
    },
    build_app,
    money::Micros,
    period::Period,
    record::BodyEnd,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::fmt::MakeWriter;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header as header_eq, method, path},
};

#[tokio::test]
async fn a_json_completion_is_metered_and_recorded_with_its_provider() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .insert_header("x-request-id", "req_openai_1")
            .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
    )
    .await;
    let ollama = untouched().await;
    let providers = providers(&openai.uri(), &ollama.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&astra(json!({"max_completion_tokens": 64}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-request-id"], "req_openai_1");
    assert!(
        response
            .headers()
            .contains_key("x-garmr-budget-remaining-usd"),
        "the budget headers apply"
    );
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["usage"]["prompt_tokens"], 19);
    let records = sink.reports();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.provider.as_deref(), Some("openai"));
    assert_eq!(record.model.as_deref(), Some("gpt-6-astra"));
    assert_eq!(record.response_model.as_deref(), Some("gpt-6-astra"));
    assert_eq!(record.upstream_request_id.as_deref(), Some("req_openai_1"));
    let usage = record.usage.expect("metered");
    assert_eq!((usage.input_tokens, usage.output_tokens), (19, 10));
    assert!(!record.usage_uncertain);
    assert!(
        record
            .admission
            .as_ref()
            .is_some_and(|a| a.held > Micros::ZERO)
    );
}

#[tokio::test]
async fn a_stream_is_metered_and_its_usage_chunk_reaches_the_client() {
    // Arrange
    let stream = fixture("openai_chat_stream.sse");
    let openai = scripted_upstream("text/event-stream", vec![Step::Send(stream.clone())]).await;
    let providers = providers(&openai, "http://127.0.0.1:9");
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&astra(json!({"stream": true}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let received = text(response).await;
    assert_eq!(received, stream, "passed through unchanged");
    assert!(received.contains(r#""choices":[],"usage":{"prompt_tokens":19"#));
    let records = sink.reports();
    let record = &records[0];
    assert!(record.stream);
    assert!(!record.usage_uncertain);
    let usage = record.usage.expect("metered");
    assert_eq!((usage.input_tokens, usage.output_tokens), (19, 10));
    assert_eq!(record.provider.as_deref(), Some("openai"));
}

#[tokio::test]
async fn a_stream_goes_upstream_with_usage_on_and_its_rewritten_length() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("openai_chat_stream.sse"), "text/event-stream"),
    )
    .await;
    let ollama = untouched().await;
    let providers = providers(&openai.uri(), &ollama.uri());
    let (app, _) = app(Arc::clone(&providers), allow_all_for(&providers, "openai"));
    let sent = astra(json!({"stream": true, "stream_options": {"include_usage": false}}));

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let (headers, body) = only_request(&openai).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["stream_options"]["include_usage"], true);
    assert_eq!(upstream["messages"], sent["messages"]);
    assert_eq!(
        headers[header::CONTENT_LENGTH],
        body.len().to_string().as_str(),
        "the length of the body actually sent"
    );
    assert_ne!(body.len(), sent.to_string().len(), "the body was rewritten");
}

#[tokio::test]
async fn a_config_priced_provider_gets_max_tokens_and_no_auth() {
    // Arrange
    let ollama = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("ollama_chat_completion.json"), "application/json"),
    )
    .await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &ollama.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "ollama"));
    let sent = json!({
        "model": OLLAMA_MODEL,
        "max_completion_tokens": 50,
        "messages": [{"role": "user", "content": "hi"}],
    });

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await; // the record is written when the body ends
    let (headers, body) = only_request(&ollama).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["max_tokens"], 50);
    assert!(upstream.get("max_completion_tokens").is_none());
    assert!(
        headers.get(header::AUTHORIZATION).is_none(),
        "no key configured"
    );
    assert_eq!(
        headers[header::CONTENT_LENGTH],
        body.len().to_string().as_str()
    );
    let records = sink.reports();
    assert_eq!(records[0].provider.as_deref(), Some("ollama"));
    assert_eq!(records[0].usage.map(|u| u.output_tokens), Some(8));
}

#[tokio::test]
async fn an_uncapped_request_to_a_config_priced_provider_gets_its_maximum() {
    // Arrange
    let ollama = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("ollama_chat_completion.json"), "application/json"),
    )
    .await;
    let providers = providers("http://127.0.0.1:9", &ollama.uri());
    let (app, _) = app(Arc::clone(&providers), strict(&providers, "ollama"));

    // Act
    let response = app
        .oneshot(chat(&json!({"model": OLLAMA_MODEL, "messages": []})))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let (_, body) = only_request(&ollama).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["max_tokens"], OLLAMA_MAX_OUTPUT);
}

#[tokio::test]
async fn a_budget_refusal_is_a_403_in_openai_s_shape_and_is_not_retried() {
    // Arrange
    let openai = untouched().await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let gate = FakeGate::refusing(AdmitError::Exhausted {
        scope: BudgetScope::Developer,
        period: Period::Daily,
    });
    let (app, sink) = app(providers, gate);

    // Act
    let response = app.oneshot(chat(&astra(json!({})))).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["x-should-retry"], "false");
    assert_eq!(
        response.headers()["x-garmr-budget-exhausted"],
        "member/daily"
    );
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["error"]["type"], "insufficient_quota");
    assert_eq!(body["error"]["code"], "insufficient_quota");
    assert_eq!(
        body["error"]["message"],
        "daily budget exhausted for this member"
    );
    assert!(body["error"]["param"].is_null());
    assert!(body.get("type").is_none(), "not Anthropic's shape");
    assert_eq!(sink.reports().len(), 1);
}

#[tokio::test]
async fn an_unknown_or_claude_or_missing_model_is_a_404_model_not_found() {
    // Arrange
    let openai = untouched().await;
    let ollama = untouched().await;
    let providers = providers(&openai.uri(), &ollama.uri());
    let gate = strict(&providers, "openai");
    let (app, sink) = app(providers, gate.clone());
    let long = format!("gpt-6-astra{}", "x".repeat(200));

    for model in [
        json!("gpt-unheard-of"),
        json!("claude-sonnet-5-5"),
        json!(long),
        json!("a b"),
        Value::Null,
    ] {
        // Act
        let response = app
            .clone()
            .oneshot(chat(&json!({"model": model, "messages": []})))
            .await
            .unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{model}");
        let body: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(body["error"]["code"], "model_not_found", "{model}");
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["param"], "model");
    }
    assert_eq!(gate.calls(), 0, "never admitted");
    assert!(sink.reports().iter().all(|r| r.provider.is_none()));
}

#[tokio::test]
async fn a_bad_field_is_a_400_naming_it_in_param() {
    // Arrange
    let openai = untouched().await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let (app, _) = app(Arc::clone(&providers), strict(&providers, "openai"));
    let cases = [
        (astra(json!({"MAX_TOKENS": 4096})), json!("max_tokens")),
        (astra(json!({"N": 128})), json!("n")),
        (astra(json!({"n": 0})), json!("n")),
        (
            astra(json!({"web_search_options": {}})),
            json!("web_search_options"),
        ),
    ];

    for (body, param) in cases {
        // Act
        let response = app.clone().oneshot(chat(&body)).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        let error: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["param"], param, "{body}");
    }

    // Not JSON: a 400 with no param.
    let response = app
        .oneshot(
            Request::post(CHAT_PATH)
                .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
                .body(Body::from("not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: Value = serde_json::from_str(&text(response).await).unwrap();
    assert!(error["error"]["param"].is_null());
}

#[tokio::test]
async fn serde_json_s_reserved_key_is_a_400_that_never_goes_upstream() {
    // Arrange: since serde_json 1.0.157 (RUSTSEC-2026-0649) no raw value may
    // hold its private key as an object's first key. The facts skip values
    // unread, so it shows where the body is parsed for the rewrite: for a
    // stream to an `inject` provider and for any request to a config-priced
    // one. That parse runs before admission, so such a body never takes the
    // counters' locks or writes a ledger row.
    let key = "$serde_json::private::RawValue";
    let openai = untouched().await;
    let ollama = untouched().await;
    let providers = providers(&openai.uri(), &ollama.uri());
    let to_openai = app(Arc::clone(&providers), strict(&providers, "openai"));
    let to_ollama = app(Arc::clone(&providers), strict(&providers, "ollama"));
    let streamed = astra(json!({"stream": true, "tools": [{"type": "function",
        "function": {"name": "f", "parameters": {key: "x"}}}]}));
    let capped = json!({"model": OLLAMA_MODEL, "x": {key: "not json"},
        "messages": [{"role": "user", "content": "hi"}]});

    for ((app, sink), body) in [(to_openai, streamed), (to_ollama, capped)] {
        // Act
        let response = app.oneshot(chat(&body)).await.unwrap();

        // Assert: the client's error, with static text, refused before
        // admission: no ticket, so nothing held or written.
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(response.headers()["x-garmr-reason"], "invalid_request");
        let error: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(
            error["error"]["message"],
            "invalid request: the request body holds a reserved JSON key"
        );
        let records = sink.reports();
        assert_eq!(records.len(), 1);
        assert!(records[0].admission.is_none(), "{body}: admitted");
    }
}

#[tokio::test]
async fn missing_or_invalid_auth_is_a_401_in_openai_s_shape() {
    // Arrange
    let openai = untouched().await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let (app, sink) = app(providers, allow_all());
    let body = astra(json!({})).to_string();
    let requests = [
        Request::post(CHAT_PATH).body(Body::from(body.clone())),
        Request::post(CHAT_PATH)
            .header(header::AUTHORIZATION, "Bearer sk-garmr-test-mallory")
            .body(Body::from(body.clone())),
        Request::post(CHAT_PATH)
            .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
            .body(Body::from(body)),
    ];

    for request in requests {
        // Act
        let response = app.clone().oneshot(request.unwrap()).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let error: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["code"], "invalid_api_key");
        assert!(error.get("type").is_none(), "{error}");
    }
    assert!(sink.reports().is_empty(), "no record before authentication");
}

#[tokio::test]
async fn only_the_operator_s_bearer_key_and_allowlisted_headers_go_upstream() {
    // Arrange
    let openai = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .and(header_eq(
            "authorization",
            format!("Bearer {OPENAI_KEY}").as_str(),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
        )
        .expect(1)
        .mount(&openai)
        .await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let (app, _) = app(Arc::clone(&providers), allow_all_for(&providers, "openai"));
    let request = Request::post(CHAT_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header("openai-organization", "org-client")
        .header("openai-project", "proj_client")
        .header("x-api-key", ALICE_KEY)
        .header(header::COOKIE, "a=b")
        .body(Body::from(astra(json!({})).to_string()))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let (headers, _) = only_request(&openai).await;
    assert_eq!(
        headers[header::AUTHORIZATION],
        format!("Bearer {OPENAI_KEY}")
    );
    assert_eq!(headers[header::ACCEPT], "application/json");
    for dropped in [
        "openai-organization",
        "openai-project",
        "x-api-key",
        "cookie",
    ] {
        assert!(headers.get(dropped).is_none(), "{dropped} was forwarded");
    }
    assert!(
        !format!("{headers:?}").contains(ALICE_KEY),
        "the gateway key never leaves"
    );
}

#[tokio::test]
async fn the_upstream_gets_json_whatever_content_type_the_client_sent() {
    // Arrange: the gateway parsed this body as JSON; so must the upstream.
    let openai = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
        )
        .expect(1)
        .mount(&openai)
        .await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let (app, _) = app(Arc::clone(&providers), allow_all_for(&providers, "openai"));
    let request = Request::post(CHAT_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(astra(json!({})).to_string()))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let (headers, _) = only_request(&openai).await;
    let types: Vec<_> = headers.get_all(header::CONTENT_TYPE).iter().collect();
    assert_eq!(types, ["application/json"]);
}

#[tokio::test]
async fn upstream_garmr_headers_are_dropped_and_others_filtered() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .insert_header("x-garmr-budget-remaining-usd", "999")
            .insert_header("openai-organization", "org-operator")
            .insert_header("x-ratelimit-remaining-tokens", "100")
            .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
    )
    .await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let (app, _) = app(Arc::clone(&providers), allow_all_for(&providers, "openai"));

    // Act
    let response = app.oneshot(chat(&astra(json!({})))).await.unwrap();

    // Assert: `AllowAll` has no budgets, so no Garmr header at all.
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("x-garmr-budget-remaining-usd")
            .is_none()
    );
    assert!(response.headers().get("openai-organization").is_none());
    assert_eq!(response.headers()["x-ratelimit-remaining-tokens"], "100");
}

#[tokio::test]
async fn an_upstream_401_or_403_is_a_502() {
    for status in [401, 403] {
        // Arrange
        let openai = openai_answering(ResponseTemplate::new(status).set_body_json(json!({
            "error": {"message": "Incorrect API key provided: sk-op***key", "type": "invalid_request_error"}
        })))
        .await;
        let providers = providers(&openai.uri(), "http://127.0.0.1:9");
        let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

        // Act
        let response = app.oneshot(chat(&astra(json!({})))).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{status}");
        let body = text(response).await;
        assert!(!body.contains("Incorrect API key"), "{body}");
        let error: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(error["error"]["type"], "server_error");
        let records = sink.reports();
        assert_eq!(records[0].upstream_status.map(|s| s.as_u16()), Some(status));
    }
}

/// Collects what a tracing subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn the_operator_key_never_appears_in_a_response_or_a_log() {
    // Arrange: one success and one rejected key, logged at every level.
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(captured.clone())
        .finish();
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
    )
    .await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let gate = strict(&providers, "openai");
    // The default sink: the usage log line, written as the body ends.
    let app = build_app(AppState::from_providers(
        Arc::new(alice_store()),
        providers,
        gate,
    ));

    // Act
    let (ok, refused) = async {
        let ok = app.clone().oneshot(chat(&astra(json!({})))).await.unwrap();
        let ok = (format!("{:?}", ok.headers()), text(ok).await);
        let bad = Request::post(CHAT_PATH)
            .header(header::AUTHORIZATION, format!("Bearer {OPENAI_KEY}"))
            .body(Body::from(astra(json!({})).to_string()))
            .unwrap();
        let refused = app.oneshot(bad).await.unwrap();
        let refused = (format!("{:?}", refused.headers()), text(refused).await);
        (ok, refused)
    }
    .with_subscriber(subscriber)
    .await;

    // Assert
    let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains(r#""provider":"openai""#),
        "the usage line: {logged}"
    );
    for (what, seen) in [
        ("log", logged.as_str()),
        ("ok headers", ok.0.as_str()),
        ("ok body", ok.1.as_str()),
        ("401 headers", refused.0.as_str()),
        ("401 body", refused.1.as_str()),
    ] {
        assert!(
            !seen.contains(OPENAI_KEY),
            "the operator key is in the {what}"
        );
    }
}

#[tokio::test]
async fn a_client_that_leaves_mid_stream_gets_one_record_and_its_hold_settled() {
    // Arrange: the provider sends one event, then hangs.
    let first = fixture("openai_chat_stream.sse")
        .split_inclusive("\n\n")
        .next()
        .expect("an event")
        .to_owned();
    let openai = scripted_upstream("text/event-stream", vec![Step::Send(first), Step::Hang]).await;
    let providers = providers(&openai, "http://127.0.0.1:9");
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));
    let response = app
        .oneshot(chat(&astra(json!({"stream": true}))))
        .await
        .unwrap();
    let mut body = response.into_body();
    let frame = http_body_util::BodyExt::frame(&mut body).await;
    assert!(frame.is_some(), "the first event arrived");

    // Act: the client goes away.
    drop(body);

    // Assert: one record, and its strict hold settles at the estimate.
    let records = sink.reports();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.body_end, Some(BodyEnd::ClientGone));
    assert!(record.usage_uncertain);
    let admission = record.admission.as_ref().expect("a ticket");
    assert!(admission.held > Micros::ZERO);
    let settled = budget_spend(record).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::Incomplete);
    assert_eq!(settled.amount, admission.estimated_cost);
}

/// What an internal server's error might say.
const INTERNAL_HOST: &str = "gpu-node-7.corp.internal";

#[tokio::test]
async fn a_self_hosted_error_body_is_replaced_with_static_text() {
    // Arrange
    let ollama = openai_answering(
        ResponseTemplate::new(500)
            .insert_header("x-request-id", "req_ollama_1")
            .set_body_string(format!(
                "llama runner crashed: dial tcp {INTERNAL_HOST}:11434: connection refused"
            )),
    )
    .await;
    let providers = providers("http://127.0.0.1:9", &ollama.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "ollama"));
    let sent = json!({"model": OLLAMA_MODEL, "messages": []});

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: the status is kept; nothing of the upstream's text is.
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let headers = format!("{:?}", response.headers());
    let body = text(response).await;
    assert!(!body.contains(INTERNAL_HOST) && !headers.contains(INTERNAL_HOST));
    assert!(!body.contains("llama runner"), "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        error["error"]["message"],
        "the upstream provider returned an error"
    );
    assert_eq!(error["error"]["type"], "upstream_error");
    assert_eq!(error["error"]["code"], "server_error");
    // Accounting as before: unmetered, settled at 0 as an upstream error.
    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].upstream_status,
        Some(StatusCode::INTERNAL_SERVER_ERROR)
    );
    let settled = budget_spend(&records[0]).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::UpstreamError);
    assert_eq!(settled.amount, Micros::ZERO);
}

#[tokio::test]
async fn a_self_hosted_429_keeps_its_back_off_headers() {
    // Arrange
    let ollama = openai_answering(
        ResponseTemplate::new(429)
            .insert_header("retry-after", "3")
            .insert_header("x-ratelimit-remaining-requests", "0")
            .insert_header("server", INTERNAL_HOST)
            .set_body_string(format!("queue full on {INTERNAL_HOST}")),
    )
    .await;
    let providers = providers("http://127.0.0.1:9", &ollama.uri());
    let (app, _) = app(Arc::clone(&providers), strict(&providers, "ollama"));

    // Act
    let response = app
        .oneshot(chat(&json!({"model": OLLAMA_MODEL, "messages": []})))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "3");
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "0");
    assert!(response.headers().get(header::SERVER).is_none());
    let body = text(response).await;
    assert!(!body.contains(INTERNAL_HOST));
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["error"]["code"], "rate_limit_exceeded");
}

#[tokio::test]
async fn a_hosted_provider_s_error_body_is_passed_through_unchanged() {
    // Arrange
    let upstream_body = r#"{"error":{"message":"Invalid value for 'temperature'.","type":"invalid_request_error","param":"temperature","code":"invalid_value"}}"#;
    let openai = openai_answering(
        ResponseTemplate::new(400).set_body_raw(upstream_body, "application/json"),
    )
    .await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));

    // Act
    let response = app
        .oneshot(chat(&astra(json!({"temperature": 9}))))
        .await
        .unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(text(response).await, upstream_body);
    let settled = budget_spend(&sink.reports()[0]).expect("settled");
    assert_eq!(settled.outcome, SettleOutcome::UpstreamError);
}
