use bytes::Bytes;
use serde_json::value::RawValue;

use super::*;
use crate::{
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    provider::{Providers, StreamUsage, WireFormat},
};

const MAX_OUTPUT: u64 = 8_192;
/// A provider's `stream_usage` and who enforces its maximum output.
type Target = (StreamUsage, Limit);

/// Hosted (catalog-priced), injecting stream usage.
const INJECT: Target = (StreamUsage::Inject, Limit::Hosted);
const ALWAYS_SENT: Target = (StreamUsage::AlwaysSent, Limit::Hosted);
/// Priced in its config (self-hosted): Garmr sends the cap.
const CAPPED: Target = (StreamUsage::Inject, Limit::Configured(Some(MAX_OUTPUT)));
const CAPPED_ALWAYS_SENT: Target = (StreamUsage::AlwaysSent, Limit::Configured(Some(MAX_OUTPUT)));

/// Rewrites `body` (accepted by `ChatFacts::parse`) for `target`.
fn rewrite(body: &str, target: Target) -> String {
    let bytes = Bytes::copy_from_slice(body.as_bytes());
    let out = plan(body, target).apply_now(&bytes).unwrap();
    String::from_utf8(out.to_vec()).unwrap()
}

fn plan(body: &str, (stream_usage, limit): Target) -> ChatRewrite {
    let facts = ChatFacts::parse(body.as_bytes()).unwrap();
    ChatRewrite::new(&facts, stream_usage, limit).unwrap()
}

/// The top-level keys and raw values, in order.
fn entries(body: &str) -> Vec<(String, String)> {
    let map: Vec<(String, Box<RawValue>)> = serde_json::from_str::<OrderedForTest>(body).unwrap().0;
    map.into_iter()
        .map(|(key, value)| (key, value.get().to_owned()))
        .collect()
}

/// An order-preserving view of an object, for assertions only.
struct OrderedForTest(Vec<(String, Box<RawValue>)>);

impl<'de> serde::Deserialize<'de> for OrderedForTest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = OrderedForTest;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<OrderedForTest, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(OrderedForTest(entries))
            }
        }
        deserializer.deserialize_map(Visit)
    }
}

fn value_of(body: &str, key: &str) -> Option<String> {
    entries(body)
        .into_iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

const STREAMED: &str = r#"{"model":"m","messages":[],"stream":true}"#;

// ---- Stream usage ----

#[test]
fn a_client_include_usage_false_becomes_true() {
    // Arrange
    let body = r#"{"model":"m","stream":true,"stream_options":{"include_usage":false}}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(
        out,
        r#"{"model":"m","stream":true,"stream_options":{"include_usage":true}}"#
    );
}

#[test]
fn a_streamed_request_without_stream_options_gets_them_at_the_end() {
    // Act
    let out = rewrite(STREAMED, INJECT);

    // Assert
    assert_eq!(
        out,
        r#"{"model":"m","messages":[],"stream":true,"stream_options":{"include_usage":true}}"#
    );
}

#[test]
fn a_null_stream_options_on_a_stream_is_replaced_in_place() {
    // Arrange
    let body = r#"{"stream_options":null,"model":"m","stream":true}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(
        out,
        r#"{"stream_options":{"include_usage":true},"model":"m","stream":true}"#
    );
}

#[test]
fn other_stream_options_keys_survive_in_order() {
    // Arrange
    let body = r#"{"model":"m","stream":true,
        "stream_options":{"a":1,"include_usage":null,"z":{"y":[1, 2]}}}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(
        value_of(&out, "stream_options").unwrap(),
        r#"{"a":1,"include_usage":true,"z":{"y":[1, 2]}}"#
    );
}

#[test]
fn stream_options_without_include_usage_gain_it_last() {
    // Arrange
    let body = r#"{"model":"m","stream":true,"stream_options":{"continuous_usage_stats":true}}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(
        value_of(&out, "stream_options").unwrap(),
        r#"{"continuous_usage_stats":true,"include_usage":true}"#
    );
}

#[test]
fn a_request_that_is_not_streamed_never_gains_stream_options() {
    for body in [
        r#"{"model":"m","messages":[]}"#,
        r#"{"model":"m","messages":[],"stream":false}"#,
        r#"{"model":"m","messages":[],"stream":null}"#,
    ] {
        // Act
        let out = rewrite(body, INJECT);

        // Assert
        assert_eq!(out, body);
        assert_eq!(value_of(&out, "stream_options"), None, "{body}");
    }
}

#[test]
fn a_client_stream_options_on_a_request_that_is_not_streamed_is_left_alone() {
    // Arrange
    let body = r#"{"model":"m","stream":false,"stream_options":{"include_usage":false}}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(out, body);
}

#[test]
fn always_sent_leaves_a_stream_unchanged() {
    for body in [
        STREAMED,
        r#"{"model":"m","stream":true,"stream_options":{"include_usage":false}}"#,
    ] {
        // Act
        let out = rewrite(body, ALWAYS_SENT);

        // Assert
        assert_eq!(out, body);
    }
}

// ---- The Ollama cap ----

#[test]
fn the_cap_comes_from_max_completion_tokens_which_is_removed() {
    // Arrange
    let body = r#"{"model":"m","max_completion_tokens":300,"messages":[]}"#;

    // Act
    let out = rewrite(body, CAPPED);

    // Assert
    assert_eq!(out, r#"{"model":"m","messages":[],"max_tokens":300}"#);
}

#[test]
fn the_cap_keeps_a_client_max_tokens_in_place() {
    // Arrange
    let body = r#"{"model":"m","max_tokens":200,"messages":[]}"#;

    // Act
    let out = rewrite(body, CAPPED);

    // Assert
    assert_eq!(out, body);
}

#[test]
fn the_cap_is_the_larger_of_both_client_caps() {
    for (body, expected) in [
        (
            r#"{"max_tokens":200,"max_completion_tokens":300}"#,
            r#"{"max_tokens":300}"#,
        ),
        (
            r#"{"max_completion_tokens":300,"max_tokens":500}"#,
            r#"{"max_tokens":500}"#,
        ),
    ] {
        // Act
        let out = rewrite(body, CAPPED);

        // Assert
        assert_eq!(out, expected, "{body}");
    }
}

#[test]
fn the_cap_matches_what_the_reservation_held() {
    for body in [
        r#"{"max_tokens":200,"max_completion_tokens":300}"#,
        r#"{"max_tokens":20000}"#,
        r#"{"max_completion_tokens":7}"#,
        r#"{"model":"m"}"#,
    ] {
        // Arrange
        let facts = ChatFacts::parse(body.as_bytes()).unwrap();
        let held = facts
            .reserved_cap()
            .map_or(MAX_OUTPUT, |cap| cap.min(MAX_OUTPUT));

        // Act
        let out = rewrite(body, CAPPED);

        // Assert
        assert_eq!(
            value_of(&out, "max_tokens"),
            Some(held.to_string()),
            "{body}"
        );
    }
}

#[test]
fn without_a_client_cap_the_model_maximum_is_sent() {
    // Arrange
    let body = r#"{"model":"m","messages":[]}"#;

    // Act
    let out = rewrite(body, CAPPED);

    // Assert
    assert_eq!(out, r#"{"model":"m","messages":[],"max_tokens":8192}"#);
}

#[test]
fn null_caps_count_as_not_sent_and_are_replaced_or_removed() {
    // Arrange
    let body = r#"{"max_tokens":null,"model":"m","max_completion_tokens":null}"#;

    // Act
    let out = rewrite(body, CAPPED);

    // Assert
    assert_eq!(out, r#"{"max_tokens":8192,"model":"m"}"#);
}

#[test]
fn a_client_cap_above_the_model_maximum_is_clamped() {
    for body in [
        r#"{"max_tokens":100000}"#,
        r#"{"max_completion_tokens":100000}"#,
        r#"{"max_tokens":9000,"max_completion_tokens":100000}"#,
    ] {
        // Act
        let out = rewrite(body, CAPPED);

        // Assert
        assert_eq!(out, r#"{"max_tokens":8192}"#, "{body}");
    }
}

#[test]
fn a_capped_provider_with_always_sent_rewrites_only_the_cap() {
    // Arrange
    let body = r#"{"stream":true,"max_completion_tokens":5}"#;

    // Act
    let out = rewrite(body, CAPPED_ALWAYS_SENT);

    // Assert
    assert_eq!(out, r#"{"stream":true,"max_tokens":5}"#);
}

#[test]
fn a_hosted_provider_passes_both_caps_through() {
    // Arrange
    let body = r#"{"max_tokens":200,"max_completion_tokens":300,"stream":false}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(out, body);
}

#[test]
fn an_unknown_configured_maximum_is_an_error_not_a_guess() {
    for body in [r#"{"model":"m"}"#, r#"{"model":"m","max_tokens":10}"#] {
        // Arrange
        let facts = ChatFacts::parse(body.as_bytes()).unwrap();

        // Act
        let result = ChatRewrite::new(&facts, StreamUsage::Inject, Limit::Configured(None));

        // Assert
        assert_eq!(result.err(), Some(RewriteError::UnknownMaximum), "{body}");
    }
}

#[test]
fn a_hosted_provider_needs_no_maximum() {
    // Arrange
    let facts = ChatFacts::parse(STREAMED.as_bytes()).unwrap();

    // Act
    let result = ChatRewrite::new(&facts, StreamUsage::Inject, Limit::Hosted);

    // Assert
    assert!(result.is_ok());
}

// ---- Both, and everything else ----

#[test]
fn both_changes_apply_at_once() {
    // Arrange
    let body = r#"{"model":"m","stream":true,"stream_options":{"include_usage":false},
        "max_completion_tokens":64,"temperature":0.2}"#;

    // Act
    let out = rewrite(body, CAPPED);

    // Assert
    assert_eq!(
        out,
        r#"{"model":"m","stream":true,"stream_options":{"include_usage":true},"temperature":0.2,"max_tokens":64}"#
    );
}

/// Bodies with escapes, odd numbers, whitespace, unicode, nested values and
/// a repeated field Garmr doesn't read.
const VARIED: [&str; 6] = [
    r#"{"model":"m","messages":[{"role":"user","content":"héllo \"quoted\""}]}"#,
    r#"{"z":1,"a":2,"model":"m","big":123456789012345678901234567890,"f":1.50,"e":1E400}"#,
    "{ \"messages\" : [ {\"role\":\"system\",\n \"content\" : \"x\" } ] ,\t\"seed\": -0 }",
    r#"{"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"b":{},"a":{}}}}}],"tool_choice":"auto"}"#,
    r#"{"metadata":{"k":"v"},"metadata":{"k":"w"},"user":"ü✓","logit_bias":{"50256":-100}}"#,
    r#"{"response_format":{"type":"json_schema","json_schema":{"schema":{"z":null,"a":[true,false]}}},"n":2}"#,
];

#[test]
fn every_other_field_and_key_order_survive_every_rewrite() {
    for body in VARIED {
        for target in [INJECT, ALWAYS_SENT, CAPPED, CAPPED_ALWAYS_SENT] {
            for streamed in [false, true] {
                // Arrange
                let input = with_stream(body, streamed);
                let expected = entries(&input);

                // Act
                let out = rewrite(&input, target);

                // Assert
                let kept: Vec<_> = entries(&out)
                    .into_iter()
                    .filter(|(key, _)| !SET_FIELDS.contains(&key.as_str()))
                    .collect();
                assert_eq!(kept, expected, "{input} with {target:?}");
            }
        }
    }
}

const SET_FIELDS: [&str; 3] = ["stream_options", "max_tokens", "max_completion_tokens"];

/// `body` with `"stream":true` added first when `streamed`.
fn with_stream(body: &str, streamed: bool) -> String {
    if streamed {
        body.replacen('{', r#"{"stream":true,"#, 1)
    } else {
        body.to_owned()
    }
}

#[test]
fn messages_are_passed_through_byte_for_byte() {
    // Arrange
    let messages = "[ {\"role\" : \"user\", \"content\": \"\\u00e9 \\n x\" } ]";
    let body = format!(r#"{{"stream":true,"messages":{messages},"max_completion_tokens":3}}"#);

    // Act
    let out = rewrite(&body, CAPPED);

    // Assert
    assert!(out.contains(messages), "{out}");
}

#[test]
fn an_escaped_top_level_key_is_re_escaped_canonically_and_values_kept_verbatim() {
    // Arrange: `m\u006fdel` is `model`; the value's escapes stay as sent.
    let body = r#"{"m\u006fdel":"m\u00e9","stream":true}"#;

    // Act
    let out = rewrite(body, INJECT);

    // Assert
    assert_eq!(
        out,
        r#"{"model":"m\u00e9","stream":true,"stream_options":{"include_usage":true}}"#
    );
}

#[test]
fn a_deeply_nested_pass_through_value_is_kept_on_a_rewrite() {
    // Arrange: 100,000 levels, in a field the facts skip, on a body that
    // needs both changes.
    let deep = format!("{}0{}", "[".repeat(100_000), "]".repeat(100_000));
    let body = format!(r#"{{"metadata":{deep},"stream":true,"max_completion_tokens":3}}"#);

    // Act
    let out = rewrite(&body, CAPPED);

    // Assert
    assert_eq!(
        out,
        format!(
            r#"{{"metadata":{deep},"stream":true,"stream_options":{{"include_usage":true}},"max_tokens":3}}"#
        )
    );
}

// ---- The unchanged-body fast path ----

#[test]
fn nothing_to_change_returns_the_same_bytes() {
    for (body, target) in [
        (r#"{"model":"m","messages":[]}"#, INJECT),
        (STREAMED, ALWAYS_SENT),
        (
            r#"{"model":"m","stream":true,"stream_options":{"include_usage":true}}"#,
            INJECT,
        ),
        (r#"{ "max_tokens" : 8192 }"#, CAPPED),
        (
            r#"{"max_tokens":100,"stream":true,"stream_options":{"include_usage":true}}"#,
            CAPPED,
        ),
    ] {
        // Arrange
        let bytes = Bytes::copy_from_slice(body.as_bytes());

        // Act
        let out = plan(body, target).apply_now(&bytes).unwrap();

        // Assert
        assert_eq!(out.as_ptr(), bytes.as_ptr(), "{body}");
        assert_eq!(out, bytes);
    }
}

// ---- Large bodies ----

#[tokio::test]
async fn a_large_body_is_rewritten_off_the_async_thread() {
    // Arrange
    let text = "a".repeat(INLINE_PARSE_MAX_BYTES);
    let body = format!(
        r#"{{"model":"m","messages":[{{"role":"user","content":"{text}"}}],"stream":true}}"#
    );
    let bytes = Bytes::from(body.clone());
    let rewrite = plan(&body, CAPPED);

    // Act
    let out = rewrite.apply(&bytes).await.unwrap();

    // Assert
    assert!(out.len() > INLINE_PARSE_MAX_BYTES);
    let out = String::from_utf8(out.to_vec()).unwrap();
    assert!(
        out.ends_with(
            r#""stream":true,"stream_options":{"include_usage":true},"max_tokens":8192}"#
        )
    );
    assert!(out.contains(&text));
}

#[tokio::test]
async fn a_small_body_is_rewritten_inline_with_the_same_result() {
    // Arrange
    let bytes = Bytes::from_static(STREAMED.as_bytes());

    // Act
    let out = plan(STREAMED, INJECT).apply(&bytes).await.unwrap();

    // Assert
    assert_eq!(out, rewrite(STREAMED, INJECT));
}

// ---- The dependency on the facts ----

#[test]
fn a_body_the_facts_would_refuse_is_never_rewritten() {
    // Arrange: a plan from a clean body, applied to bodies the facts refuse.
    let rewrite = plan(STREAMED, CAPPED);
    for body in [
        r#"{"stream":true,"STREAM_OPTIONS":{"include_usage":false}}"#,
        r#"{"stream":true,"stream_options":{},"stream_options":{}}"#,
        r#"{"stream":true,"stream_options":{"Include_Usage":false}}"#,
        r#"{"stream":true,"stream_options":{"include_usage":false,"include_usage":false}}"#,
        r#"{"stream":true,"stream_options":7}"#,
        r#"{"stream":true,"MAX_TOKENS":4096}"#,
        r#"{"stream":true,"max_tokens":1,"max_tokens":2}"#,
        r#"{"stream":true,"Max_Completion_Tokens":4096}"#,
        r#"{"stream":true,"max_completion_tokens":1,"max_completion_tokens":2}"#,
        r#"[1]"#,
        r#"{"stream":true} trailing"#,
    ] {
        // Act
        let result = rewrite.apply_now(&Bytes::copy_from_slice(body.as_bytes()));

        // Assert
        assert_eq!(result.err(), Some(RewriteError::NotParsedBody), "{body}");
    }
}

#[test]
fn every_odd_case_spelling_the_rewrite_relies_on_is_refused_by_the_facts() {
    for body in [
        r#"{"STREAM_OPTIONS":{}}"#,
        r#"{"stream_options":{"Include_Usage":true}}"#,
        r#"{"MAX_TOKENS":1}"#,
        r#"{"max_COMPLETION_tokens":1}"#,
    ] {
        // Act
        let result = ChatFacts::parse(body.as_bytes());

        // Assert
        assert!(
            matches!(
                result.err(),
                Some(crate::provider::openai::ChatFactsError::OddCaseField(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn errors_have_static_client_safe_text() {
    assert_eq!(
        RewriteError::UnknownMaximum.to_string(),
        "the model's maximum output is not configured"
    );
    assert_eq!(
        RewriteError::NotParsedBody.to_string(),
        "the request body changed after it was read"
    );
    assert_eq!(
        RewriteError::ReservedKey.to_string(),
        "the request body holds a reserved JSON key"
    );
}

// ---- From a provider ----

/// Ollama (the `ollama` quirk) serving `listed`, with `default_model` when
/// `default` is set; a vLLM priced in its config without the quirk; and a
/// hosted provider on the OpenAI catalog.
fn providers(default: bool) -> Providers {
    let default_model = if default {
        "default_model = { input_usd_per_mtok = \"0\", output_usd_per_mtok = \"0\", \
         context_window = 4096, max_output_tokens = 1024 }\n"
    } else {
        ""
    };
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:11434/v1\"\nquirks = [\"ollama\"]\n{default_model}\
         [providers.models.\"listed\"]\ninput_usd_per_mtok = \"0\"\n\
         output_usd_per_mtok = \"0\"\ncontext_window = 131072\nmax_output_tokens = 2048\n\
         [[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:8000/v1\"\n\
         [providers.models.\"served\"]\ninput_usd_per_mtok = \"0\"\n\
         output_usd_per_mtok = \"0.1\"\ncontext_window = 32768\nmax_output_tokens = 4096\n\
         [[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\n\
         catalog = \"openai\"\n"
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        "OPENAI_API_KEY" => Some("sk-openai-test".to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .unwrap();
    Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap()
}

/// `body` rewritten for the provider `slug`.
fn rewrite_for(providers: &Providers, slug: &str, body: &str) -> Result<Bytes, RewriteError> {
    let facts = ChatFacts::parse(body.as_bytes()).unwrap();
    let provider = providers.get(slug).unwrap();
    ChatRewrite::for_provider(&facts, provider)?.apply_now(&Bytes::copy_from_slice(body.as_bytes()))
}

fn for_provider(providers: &Providers, body: &str) -> Result<String, RewriteError> {
    let out = rewrite_for(providers, "ollama", body)?;
    Ok(String::from_utf8(out.to_vec()).unwrap())
}

#[test]
fn a_config_priced_provider_without_the_quirk_gets_the_model_maximum() {
    // Act
    let out = rewrite_for(&providers(false), "vllm", r#"{"model":"served"}"#).unwrap();

    // Assert
    assert_eq!(out, r#"{"model":"served","max_tokens":4096}"#);
}

#[test]
fn a_config_priced_provider_without_the_quirk_has_its_cap_clamped() {
    for body in [
        r#"{"model":"served","max_tokens":100000}"#,
        r#"{"model":"served","max_completion_tokens":100000}"#,
    ] {
        // Act
        let out = rewrite_for(&providers(false), "vllm", body).unwrap();

        // Assert
        assert_eq!(out, r#"{"model":"served","max_tokens":4096}"#, "{body}");
    }
}

#[test]
fn a_hosted_provider_keeps_its_caps_untouched() {
    for body in [
        r#"{"model":"gpt-6-luna"}"#,
        r#"{"model":"gpt-6-luna","max_completion_tokens":999999,"max_tokens":5}"#,
    ] {
        // Arrange
        let providers = providers(false);
        let openai = providers.get("openai").unwrap();

        // Act
        let out = rewrite_for(&providers, "openai", body).unwrap();

        // Assert
        assert!(!openai.is_config_priced());
        assert_eq!(out, body);
    }
}

#[test]
fn a_hosted_stream_gains_only_stream_usage() {
    // Arrange
    let body = r#"{"model":"gpt-6-luna","stream":true,"max_completion_tokens":999999}"#;

    // Act
    let out = rewrite_for(&providers(false), "openai", body).unwrap();

    // Assert
    assert_eq!(
        out,
        r#"{"model":"gpt-6-luna","stream":true,"max_completion_tokens":999999,"stream_options":{"include_usage":true}}"#
    );
}

#[test]
fn a_listed_model_takes_its_own_maximum_output() {
    // Act
    let out = for_provider(&providers(true), r#"{"model":"listed"}"#).unwrap();

    // Assert
    assert_eq!(out, r#"{"model":"listed","max_tokens":2048}"#);
}

#[test]
fn an_unlisted_model_takes_the_default_models_maximum_output() {
    for body in [
        r#"{"model":"other"}"#,
        r#"{"model":"other","max_tokens":5000}"#,
    ] {
        // Act
        let out = for_provider(&providers(true), body).unwrap();

        // Assert
        assert_eq!(out, r#"{"model":"other","max_tokens":1024}"#, "{body}");
    }
}

#[test]
fn an_unlisted_model_without_a_default_model_is_an_error() {
    for body in [r#"{"model":"other"}"#, r#"{"messages":[]}"#] {
        // Act
        let result = for_provider(&providers(false), body);

        // Assert
        assert_eq!(result.err(), Some(RewriteError::UnknownMaximum), "{body}");
    }
}

#[test]
fn the_anthropic_provider_has_no_maximum_and_no_ollama_quirk() {
    // Arrange
    let providers = providers(false);
    let facts = ChatFacts::parse(STREAMED.as_bytes()).unwrap();

    // Act
    let anthropic = providers.anthropic().unwrap();
    let rewrite = ChatRewrite::for_provider(&facts, anthropic).unwrap();

    // Assert
    assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
    assert_eq!(anthropic.max_output(Some("claude")), None);
    assert!(rewrite.is_noop());
}

#[test]
fn the_maximum_sent_is_the_limit_the_estimate_clamps_to() {
    for default in [false, true] {
        // Arrange
        let providers = providers(default);
        let provider = providers.get("ollama").unwrap();
        let book = crate::pricing::PriceBook::new(provider.prices().unwrap().clone(), Vec::new());
        let at = time::macros::datetime!(2026-11-08 12:00 UTC).to_utc();

        for model in ["listed", "other"] {
            // Act
            let sent = provider.max_output(Some(model));

            // Assert
            let reserved = book.limits(Some(model), at).max_output;
            match sent {
                Some(sent) => assert_eq!(sent, reserved, "{model}, default {default}"),
                None => assert!(!default && model == "other"),
            }
        }
    }
}

#[test]
fn the_serde_json_deep_input_advisory_never_reaches_the_rewrite() {
    // Arrange: RUSTSEC-2026-0650 overflows the stack parsing a
    // `serde_json::Value`, and RUSTSEC-2026-0649 concerns a `RawValue` read
    // from a map. The rewrite reads raw values from text only. Each body the
    // facts accept with 100,000 levels of objects, rewritten both ways.
    let levels = |n: usize| format!("{}0{}", r#"{"a":"#.repeat(n), "}".repeat(n));
    let deep = levels(100_000);
    // The whole body's one value, and every other body's nested one.
    let nested = levels(99_999);
    let bodies = [
        deep.clone(),
        format!(r#"{{"model":"m","x":{deep},"stream":true}}"#),
        format!(r#"{{"model":"m","messages":[{{"role":"user","content":{deep}}}],"stream":true}}"#),
    ];

    for body in &bodies {
        for target in [INJECT, CAPPED] {
            // Act
            let out = rewrite(body, target);

            // Assert: the nested value goes through byte for byte.
            assert!(out.contains(&nested), "{}", &out[..out.len().min(200)]);
        }
    }
}

// ---- An alias's target model (5a slice 5) ----

#[test]
fn an_alias_target_replaces_the_model_in_place_and_nothing_else() {
    // Arrange: the client asked for the alias `chat`; the target is
    // `llama3.1:latest`. No other change is due (hosted, not streamed).
    let body = r#"{"model":"chat","messages":[{"role":"user","content":"chat"}],"x":1}"#;
    let to = plan(body, INJECT).with_model("llama3.1:latest");

    // Act
    let out = to.apply_now(&Bytes::from_static(body.as_bytes())).unwrap();
    let out = String::from_utf8(out.to_vec()).unwrap();

    // Assert: the model is the target's, in its place; the messages (which
    // also say "chat") and the other keys go as sent.
    assert!(!to.is_noop());
    assert_eq!(
        entries(&out),
        [
            ("model".to_owned(), r#""llama3.1:latest""#.to_owned()),
            (
                "messages".to_owned(),
                r#"[{"role":"user","content":"chat"}]"#.to_owned()
            ),
            ("x".to_owned(), "1".to_owned()),
        ]
    );
}

#[test]
fn an_alias_target_comes_with_the_usual_stream_and_cap_changes() {
    // Arrange
    let to = plan(STREAMED, CAPPED).with_model("target");

    // Act
    let out = to
        .apply_now(&Bytes::from_static(STREAMED.as_bytes()))
        .unwrap();
    let out = String::from_utf8(out.to_vec()).unwrap();

    // Assert
    assert_eq!(value_of(&out, "model").as_deref(), Some(r#""target""#));
    assert_eq!(
        value_of(&out, "stream_options").as_deref(),
        Some(r#"{"include_usage":true}"#)
    );
    assert_eq!(value_of(&out, "max_tokens"), Some(MAX_OUTPUT.to_string()));
}

#[test]
fn an_alias_target_is_escaped_as_a_json_string() {
    // Arrange: a listed name can't hold a quote, but the writer never
    // trusts that.
    let body = r#"{"model":"chat"}"#;
    let to = plan(body, INJECT).with_model(r#"a"b"#);

    // Act
    let out = to.apply_now(&Bytes::from_static(body.as_bytes())).unwrap();

    // Assert
    assert_eq!(&out[..], br#"{"model":"a\"b"}"#);
}

#[test]
fn a_body_whose_model_is_repeated_or_misspelt_is_not_retargeted() {
    // Arrange: bodies the facts would have refused, as if the two drifted.
    for body in [
        r#"{"model":"chat","model":"other"}"#,
        r#"{"model":"chat","MODEL":"other"}"#,
    ] {
        let to = plan(r#"{"model":"chat"}"#, INJECT).with_model("target");

        // Act
        let out = to.apply_now(&Bytes::copy_from_slice(body.as_bytes()));

        // Assert
        assert_eq!(out, Err(RewriteError::NotParsedBody), "{body}");
    }
}

/// The bodies the facts accept with serde_json's reserved key as an
/// object's first key, in each place a client controls, as sent and with
/// the key escaped: since serde_json 1.0.157 (RUSTSEC-2026-0649) no raw
/// value may hold one.
fn reserved_key_bodies() -> Vec<(&'static str, String)> {
    let key = crate::provider::json::RESERVED_RAW_VALUE_KEY;
    let escaped = r"\u0024serde_json::private::RawValue";
    let mut bodies = Vec::new();
    for spelled in [key, escaped] {
        let reserved = format!(r#"{{"{spelled}":"x"}}"#);
        bodies.extend([
            (
                "an unknown field",
                format!(r#"{{"model":"m","stream":true,"x":{reserved}}}"#),
            ),
            (
                "an unknown field, nested",
                format!(r#"{{"model":"m","stream":true,"x":[{{"a":{reserved}}}]}}"#),
            ),
            (
                "a tool's parameters",
                format!(
                    r#"{{"model":"m","stream":true,"tools":[{{"type":"function","function":{{"name":"f","parameters":{reserved}}}}}]}}"#
                ),
            ),
            (
                "a content part's extra field",
                format!(
                    r#"{{"model":"m","stream":true,"messages":[{{"role":"user","content":[{{"type":"text","text":"hi","x":{reserved}}}]}}]}}"#
                ),
            ),
            (
                "stream_options",
                format!(r#"{{"model":"m","stream":true,"stream_options":{reserved}}}"#),
            ),
        ]);
    }
    // RUSTSEC-2026-0650's shape: the key chained through strings.
    let chain = crate::provider::json::reserved_key_chain(12);
    bodies.push((
        "the deep input advisory's shape",
        format!(r#"{{"model":"m","stream":true,"x":{chain}}}"#),
    ));
    // RUSTSEC-2026-0649's shape: the key over a string that isn't JSON.
    bodies.push((
        "the advisory's payload",
        format!(r#"{{"model":"m","stream":true,"x":{{"{key}":"not json"}}}}"#),
    ));
    bodies
}

#[test]
fn a_body_holding_serde_jsons_reserved_key_is_the_clients_error() {
    for (at, body) in reserved_key_bodies() {
        for target in [INJECT, CAPPED] {
            // Arrange: the facts accept it (they skip values unread).
            let rewrite = plan(&body, target);

            // Act
            let result = rewrite.apply_now(&Bytes::copy_from_slice(body.as_bytes()));

            // Assert: a 400 to come, not a drift (a 500).
            assert_eq!(
                result.err(),
                Some(RewriteError::ReservedKey),
                "{at}: {body}"
            );
        }
    }
}

#[test]
fn an_alias_target_for_a_body_with_no_model_is_refused_not_sent_without_one() {
    // Arrange: an alias always arrives with a model; a body without one
    // means the facts and the rewrite drifted apart, so it fails closed.
    let to = plan(r#"{"model":"chat"}"#, INJECT).with_model("target");

    // Act
    let out = to.apply_now(&Bytes::from_static(br#"{"messages":[]}"#));

    // Assert
    assert_eq!(out, Err(RewriteError::NotParsedBody));
}

#[test]
fn the_reserved_key_anywhere_but_first_is_rewritten() {
    // Arrange
    let key = crate::provider::json::RESERVED_RAW_VALUE_KEY;
    let body =
        format!(r#"{{"model":"m","stream":true,"x":{{"a":1,"{key}":"x"}},"y":"{key}","{key}":1}}"#);

    // Act
    let out = rewrite(&body, CAPPED);

    // Assert: forwarded as sent, plus the rewrite's two fields.
    assert!(
        out.contains(&format!(r#""x":{{"a":1,"{key}":"x"}}"#)),
        "{out}"
    );
    assert!(out.contains(r#""include_usage":true"#), "{out}");
}

#[test]
fn an_alias_only_rewrite_still_refuses_serde_jsons_reserved_key() {
    // Arrange: hosted and not streamed, so the target model is the only
    // change; the reserved key sits in an unknown field.
    let key = crate::provider::json::RESERVED_RAW_VALUE_KEY;
    let body = format!(r#"{{"model":"chat","x":{{"{key}":"x"}}}}"#);
    let to = plan(&body, INJECT).with_model("target");

    // Act
    let out = to.apply_now(&Bytes::copy_from_slice(body.as_bytes()));

    // Assert: the client's 400, as for any other rewrite.
    assert_eq!(out.err(), Some(RewriteError::ReservedKey));
}
