//! Tests for [`super::facts`].

use super::facts::*;
use crate::{
    error::GatewayError,
    model_name::{INVALID_MODEL_LABEL, MAX_MODEL_LEN},
};

fn parse(json: &str) -> Result<ChatFacts, ChatFactsError> {
    ChatFacts::parse(json.as_bytes())
}

fn ok(json: &str) -> ChatFacts {
    let shown = &json[..json.len().min(200)];
    parse(json).unwrap_or_else(|error| panic!("{shown}: {error:?}"))
}

/// `c` as a JSON `\\uXXXX` escape, built at run time so no tool rewrites it.
fn json_escape(c: char) -> String {
    format!("{}u{:04x}", '\\', u32::from(c))
}

/// A body with one user message holding `part`.
fn with_part(part: &str) -> String {
    format!(r#"{{"model":"m","messages":[{{"role":"user","content":[{part}]}}]}}"#)
}

#[test]
fn reads_a_plain_request() {
    // Act
    let facts = ok(r#"{"model":"gpt-6-luna","messages":[{"role":"user","content":"hi"}]}"#);

    // Assert
    let model = facts.model().unwrap();
    assert_eq!(model.exact(), Some("gpt-6-luna"));
    assert_eq!(model.label(), "gpt-6-luna");
    assert_eq!(facts.max_completion_tokens(), None);
    assert_eq!(facts.max_tokens(), None);
    assert_eq!(facts.n(), 1);
    assert!(!facts.stream());
    assert_eq!(facts.stream_options(), StreamOptions::Absent);
    assert!(!facts.client_tools());
    assert!(!facts.external_input());
    assert_eq!(facts.output_cap(), None);
}

#[test]
fn the_exact_model_name_is_kept_for_routing_only_when_it_could_route() {
    // Arrange
    let longest = "m".repeat(MAX_MODEL_LEN);
    let too_long = "m".repeat(MAX_MODEL_LEN + 1);

    // Act
    let at_limit = ok(&format!(r#"{{"model":"{longest}"}}"#))
        .model()
        .cloned()
        .unwrap();
    let over = ok(&format!(r#"{{"model":"{too_long}"}}"#))
        .model()
        .cloned()
        .unwrap();
    let odd = ok(r#"{"model":"bad model\n"}"#).model().cloned().unwrap();
    let number = ok(r#"{"model":7}"#).model().cloned().unwrap();
    let invalid = ok(r#"{"model":"invalid"}"#).model().cloned().unwrap();
    let escaped = ok(&format!(r#"{{"model":"gpt{}6"}}"#, json_escape('-')))
        .model()
        .cloned()
        .unwrap();

    // Assert: a longer name is never cut to match a configured one.
    assert_eq!(at_limit.exact(), Some(longest.as_str()));
    assert_eq!(over.exact(), None);
    assert_eq!(over.label().len(), MAX_MODEL_LEN, "the label is still cut");
    assert_eq!(odd.exact(), None);
    assert_eq!(odd.label(), INVALID_MODEL_LABEL);
    assert_eq!(number.exact(), None);
    assert_eq!(number.label(), INVALID_MODEL_LABEL);
    assert_eq!(invalid.exact(), None, "`invalid` never routes");
    assert_eq!(escaped.exact(), Some("gpt-6"));
}

#[test]
fn a_missing_or_null_model_is_none() {
    assert_eq!(ok(r#"{"messages":[]}"#).model(), None);
    assert_eq!(ok(r#"{"model":null}"#).model(), None);
}

#[test]
fn max_completion_tokens_takes_precedence_over_max_tokens() {
    // Act
    let both = ok(r#"{"max_tokens":50,"max_completion_tokens":20}"#);
    let new_only = ok(r#"{"max_completion_tokens":20}"#);
    let old_only = ok(r#"{"max_tokens":50}"#);
    let null_new = ok(r#"{"max_completion_tokens":null,"max_tokens":50}"#);

    // Assert
    assert_eq!(both.output_cap(), Some(20));
    assert_eq!(new_only.output_cap(), Some(20));
    assert_eq!(old_only.output_cap(), Some(50));
    assert_eq!(null_new.output_cap(), Some(50));
}

#[test]
fn the_reserved_cap_is_the_larger_of_both_when_both_are_sent() {
    // A provider may honour either field, so the estimate takes the larger.
    assert_eq!(
        ok(r#"{"max_tokens":50,"max_completion_tokens":20}"#).reserved_cap(),
        Some(50)
    );
    assert_eq!(
        ok(r#"{"max_tokens":5,"max_completion_tokens":20}"#).reserved_cap(),
        Some(20)
    );
    assert_eq!(ok(r#"{"max_tokens":5}"#).reserved_cap(), Some(5));
    assert_eq!(ok("{}").reserved_cap(), None);
}

#[test]
fn a_cap_must_be_a_positive_integer() {
    for value in [
        "0",
        "-5",
        "1.5",
        r#""10""#,
        "true",
        "[1]",
        "{}",
        "18446744073709551616",
    ] {
        assert_eq!(
            parse(&format!(r#"{{"max_completion_tokens":{value}}}"#)),
            Err(ChatFactsError::MaxCompletionTokens),
            "{value}"
        );
        assert_eq!(
            parse(&format!(r#"{{"max_tokens":{value}}}"#)),
            Err(ChatFactsError::MaxTokens),
            "{value}"
        );
    }
}

#[test]
fn n_defaults_to_one_and_is_bounded() {
    // Act + Assert
    assert_eq!(ok("{}").n(), 1);
    assert_eq!(ok(r#"{"n":null}"#).n(), 1);
    assert_eq!(ok(r#"{"n":3}"#).n(), 3);
    assert_eq!(ok(&format!(r#"{{"n":{MAX_N}}}"#)).n(), MAX_N);
    for value in [
        "0".to_owned(),
        "-1".to_owned(),
        "2.5".to_owned(),
        r#""2""#.to_owned(),
        (MAX_N + 1).to_string(),
        "18446744073709551615".to_owned(),
    ] {
        assert_eq!(
            parse(&format!(r#"{{"n":{value}}}"#)),
            Err(ChatFactsError::N),
            "{value}"
        );
    }
}

#[test]
fn stream_is_a_boolean() {
    // Act + Assert
    assert!(ok(r#"{"stream":true}"#).stream());
    assert!(!ok(r#"{"stream":false}"#).stream());
    assert!(!ok(r#"{"stream":null}"#).stream());
    assert!(!ok("{}").stream());
    for value in [r#""true""#, "1", "{}", "[]"] {
        assert_eq!(
            parse(&format!(r#"{{"stream":{value}}}"#)),
            Err(ChatFactsError::Stream),
            "{value}"
        );
    }
}

#[test]
fn stream_options_record_whether_include_usage_was_sent() {
    // Act
    let absent = ok(r#"{"stream":true}"#);
    let null = ok(r#"{"stream":true,"stream_options":null}"#);
    let empty = ok(r#"{"stream":true,"stream_options":{}}"#);
    let on = ok(r#"{"stream":true,"stream_options":{"include_usage":true}}"#);
    let off = ok(r#"{"stream":true,"stream_options":{"include_usage":false,"other":1}}"#);
    let null_usage = ok(r#"{"stream_options":{"include_usage":null}}"#);

    // Assert
    assert_eq!(absent.stream_options(), StreamOptions::Absent);
    assert_eq!(null.stream_options(), StreamOptions::Absent);
    let present = |include_usage| StreamOptions::Present { include_usage };
    assert_eq!(empty.stream_options(), present(None));
    assert_eq!(on.stream_options(), present(Some(true)));
    assert_eq!(off.stream_options(), present(Some(false)));
    assert_eq!(null_usage.stream_options(), present(None));
}

#[test]
fn malformed_stream_options_are_refused() {
    for body in [
        r#"{"stream_options":true}"#,
        r#"{"stream_options":[]}"#,
        r#"{"stream_options":"x"}"#,
        r#"{"stream_options":{"include_usage":"yes"}}"#,
        r#"{"stream_options":{"include_usage":1}}"#,
    ] {
        assert_eq!(parse(body), Err(ChatFactsError::StreamOptions), "{body}");
    }
    assert_eq!(
        parse(r#"{"stream_options":{"include_usage":true,"include_usage":false}}"#),
        Err(ChatFactsError::RepeatedField)
    );
}

#[test]
fn function_and_custom_tools_are_client_side() {
    // Act
    let function = ok(
        r#"{"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"file"}}}]}"#,
    );
    let custom = ok(r#"{"tools":[{"type":"custom","custom":{"name":"c"}}]}"#);
    let untyped = ok(r#"{"tools":[{"function":{"name":"f"}}]}"#);
    let none = ok(r#"{"tools":[]}"#);
    let null = ok(r#"{"tools":null}"#);

    // Assert: no server rounds, and a tool schema is never content.
    assert!(function.client_tools() && !function.external_input());
    assert!(custom.client_tools());
    assert!(
        untyped.client_tools(),
        "a tool without a type is a function"
    );
    assert!(!none.client_tools());
    assert!(!null.client_tools());
}

#[test]
fn any_other_tool_type_is_refused() {
    for tools in [
        r#"[{"type":"web_search"}]"#,
        r#"[{"type":"file_search"}]"#,
        r#"[{"type":"function"},{"type":"code_interpreter"}]"#,
        r#"[{"type":7}]"#,
        r#"[{"type":null}]"#,
        r#"["function"]"#,
        r#"{"type":"function"}"#,
        r#""function""#,
    ] {
        assert_eq!(
            parse(&format!(r#"{{"tools":{tools}}}"#)),
            Err(ChatFactsError::Tools),
            "{tools}"
        );
    }
    assert_eq!(
        parse(r#"{"tools":[{"type":"function","type":"custom"}]}"#),
        Err(ChatFactsError::RepeatedField)
    );
}

#[test]
fn image_audio_and_file_parts_are_input_from_outside_the_body() {
    for part in [
        r#"{"type":"image_url","image_url":{"url":"https://x/y.png"}}"#,
        r#"{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}"#,
        r#"{"type":"input_audio","input_audio":{"data":"AAAA","format":"wav"}}"#,
        r#"{"type":"file","file":{"file_id":"file-1"}}"#,
        r#"{"type":"file","file":{"file_data":"AAAA","filename":"a.pdf"}}"#,
        r#"{"type":"video_url","video_url":{"url":"https://x/v.mp4"}}"#,
        r#"{"type":"audio_url","audio_url":{"url":"https://x/a.wav"}}"#,
        r#"{"type":"image_embeds","image_embeds":"AAAA"}"#,
        r#"{"type":"input_image","image_url":"https://x"}"#,
        r#"{"type":"something_new"}"#,
        r#"{"type":7,"text":"x"}"#,
        r#"{"type":"text","type":"image_url","text":"x"}"#,
        r#"{"image_url":{"url":"https://x"}}"#,
        r#"[{"type":"text"}]"#,
    ] {
        // Act + Assert
        assert!(ok(&with_part(part)).external_input(), "{part}");
    }
    let escaped = format!(r#"{{"type":"image{}url"}}"#, json_escape('_'));
    assert!(ok(&with_part(&escaped)).external_input());
    assert!(
        ok(r#"{"messages":[{"role":"user","content":{"type":"image_url"}}]}"#).external_input(),
        "content as one part"
    );
}

#[test]
fn text_and_refusal_parts_are_sized_by_their_bytes() {
    for part in [
        r#"{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}"#,
        r#"{"type":"refusal","refusal":"no"}"#,
        r#"{"text":"no type"}"#,
        r#""a bare string""#,
        "null",
    ] {
        // Act + Assert
        assert!(!ok(&with_part(part)).external_input(), "{part}");
    }
}

#[test]
fn an_earlier_audio_response_is_input_from_outside_the_body() {
    // Arrange: an assistant turn referring to audio by ID.
    let body = r#"{"messages":[{"role":"assistant","audio":{"id":"audio_1"}}]}"#;

    // Act + Assert
    assert!(ok(body).external_input());
    assert!(
        !ok(r#"{"messages":[{"role":"assistant","audio":null}]}"#).external_input(),
        "a null audio field refers to nothing"
    );
}

#[test]
fn text_content_is_not_external() {
    // Arrange: the words appear only as text and as other fields' values.
    let body = r#"{"model":"m","messages":[
        {"role":"system","content":"image_url file input_audio"},
        {"role":"user","content":[{"type":"text","text":"file"}]},
        {"role":"assistant","tool_calls":[{"id":"c","type":"function",
            "function":{"name":"open","arguments":"{\"type\":\"file\"}"}}]}
    ],
    "response_format":{"type":"json_schema","json_schema":{"schema":{
        "properties":{"file":{"type":"string"},"audio":{"type":"string"}}}}},
    "metadata":{"type":"file"}}"#;

    // Act + Assert: only `messages` can carry content.
    assert!(!ok(body).external_input());
}

#[test]
fn audio_output_is_refused() {
    assert_eq!(
        parse(r#"{"audio":{"voice":"alloy","format":"wav"}}"#),
        Err(ChatFactsError::AudioOutput)
    );
    assert_eq!(
        parse(r#"{"modalities":["text","audio"]}"#),
        Err(ChatFactsError::Modalities)
    );
    assert_eq!(
        parse(r#"{"modalities":"audio"}"#),
        Err(ChatFactsError::Modalities)
    );
    assert!(parse(r#"{"audio":null,"modalities":["text"]}"#).is_ok());
    assert!(parse(r#"{"modalities":null}"#).is_ok());
}

#[test]
fn web_search_and_predicted_outputs_are_refused() {
    assert_eq!(
        parse(r#"{"web_search_options":{}}"#),
        Err(ChatFactsError::WebSearchOptions)
    );
    assert_eq!(
        parse(r#"{"prediction":{"type":"content","content":"x"}}"#),
        Err(ChatFactsError::Prediction)
    );
    assert!(parse(r#"{"web_search_options":null,"prediction":null}"#).is_ok());
}

#[test]
fn service_tier_is_passed_through_whatever_it_says() {
    // The reservation is at the dearest reachable tier already, and the
    // upstream refuses values it doesn't take.
    for tier in [
        r#""auto""#,
        r#""priority""#,
        r#""ultrafast""#,
        r#""made-up""#,
        "7",
    ] {
        assert!(
            parse(&format!(r#"{{"service_tier":{tier}}}"#)).is_ok(),
            "{tier}"
        );
    }
}

#[test]
fn a_repeated_field_is_refused_rather_than_guessed() {
    for body in [
        r#"{"model":"a","model":"b"}"#,
        r#"{"max_tokens":1,"max_tokens":2}"#,
        r#"{"max_completion_tokens":1,"max_completion_tokens":2}"#,
        r#"{"n":1,"n":1}"#,
        r#"{"stream":true,"stream":false}"#,
        r#"{"stream_options":{},"stream_options":{}}"#,
        r#"{"tools":[],"tools":[]}"#,
        r#"{"audio":null,"audio":{"voice":"x"}}"#,
        r#"{"modalities":["text"],"modalities":["audio"]}"#,
        r#"{"messages":[],"messages":[]}"#,
        r#"{"web_search_options":null,"web_search_options":null}"#,
        r#"{"prediction":null,"prediction":null}"#,
    ] {
        assert_eq!(parse(body), Err(ChatFactsError::RepeatedField), "{body}");
    }
    // A repeat hidden by an escape.
    let escaped = format!(r#"{{"model":"a","m{}del":"b"}}"#, json_escape('o'));
    assert_eq!(parse(&escaped), Err(ChatFactsError::RepeatedField));
}

#[test]
fn anything_but_one_json_object_is_refused() {
    let bom = "\u{feff}{}";
    for body in [
        "", "not json", "[1,2]", "\"text\"", "{\"n\":1", "null", "7", "{} {}", bom,
    ] {
        assert_eq!(parse(body), Err(ChatFactsError::NotJson), "{body:?}");
    }
    assert!(parse(" \n {} \n").is_ok(), "whitespace is fine");
}

#[test]
fn deep_nesting_is_drained_without_recursing() {
    // Arrange: the visitors go at most five levels down (body, messages,
    // message, content, part); anything deeper is skipped by serde_json
    // without recursion, so no stack depends on the client.
    let deep = |n: usize| format!("{}0{}", "[".repeat(n), "]".repeat(n));
    let in_messages = format!(r#"{{"messages":{}}}"#, deep(100_000));
    let in_a_part = format!(
        r#"{{"messages":[{{"content":[{{"type":"text","x":{}}}]}}]}}"#,
        deep(100_000)
    );
    let elsewhere = format!(r#"{{"metadata":{}}}"#, deep(100_000));

    // Act + Assert
    assert!(!ok(&in_messages).external_input());
    assert!(!ok(&in_a_part).external_input());
    assert!(parse(&elsewhere).is_ok());
}

#[test]
fn a_wide_messages_array_is_scanned_without_keeping_it() {
    // Arrange: about 2 million elements, an image part at the very end.
    let body = format!(
        r#"{{"model":"m","messages":[{}{{"role":"user","content":[{{"type":"image_url"}}]}}]}}"#,
        "0,".repeat(2_000_000)
    );

    // Act
    let facts = ok(&body);

    // Assert
    assert!(facts.external_input());
}

#[test]
fn a_huge_string_is_read_without_being_kept() {
    // Arrange: a 20 MiB model name and a 20 MiB message.
    let long = "m".repeat(20 * 1024 * 1024);
    let body = format!(r#"{{"model":"{long}","messages":[{{"role":"user","content":"{long}"}}]}}"#);

    // Act
    let facts = ok(&body);

    // Assert: no route, and a label cut to the limit.
    let model = facts.model().unwrap();
    assert_eq!(model.exact(), None);
    assert_eq!(model.label().len(), MAX_MODEL_LEN);
}

#[test]
fn every_json_type_is_accepted_or_refused_where_a_field_is_read() {
    // Arrange: odd but valid JSON in each position the parser reads.
    let values = [
        "true",
        "null",
        "1.5",
        "-3",
        r#""s""#,
        r#"[1,{"a":[]}]"#,
        r#"{"a":{"b":1}}"#,
        "7",
    ];
    let fields = [
        "model",
        "max_tokens",
        "max_completion_tokens",
        "n",
        "stream",
        "stream_options",
        "tools",
        "audio",
        "modalities",
        "web_search_options",
        "prediction",
        "messages",
        "service_tier",
    ];

    for value in values {
        for field in fields {
            // Act
            let facts = parse(&format!(r#"{{"{field}":{value}}}"#));

            // Assert: it parses or is a clear 400, never a panic or NotJson.
            assert_ne!(facts, Err(ChatFactsError::NotJson), "{field}: {value}");
        }
        for body in [
            format!(r#"{{"messages":[{{"type":{value},"x":{value}}}]}}"#),
            format!(r#"{{"tools":[{{"function":{value}}}]}}"#),
            format!(r#"{{"stream_options":{{"x":{value}}}}}"#),
        ] {
            assert!(parse(&body).is_ok(), "{body}");
        }
    }
}

#[test]
fn every_error_is_a_bad_request_naming_its_field() {
    // Arrange
    let cases = [
        (ChatFactsError::NotJson, None),
        (ChatFactsError::RepeatedField, None),
        (
            ChatFactsError::OddCaseField("max_tokens"),
            Some("max_tokens"),
        ),
        (
            ChatFactsError::MaxCompletionTokens,
            Some("max_completion_tokens"),
        ),
        (ChatFactsError::MaxTokens, Some("max_tokens")),
        (ChatFactsError::N, Some("n")),
        (ChatFactsError::Stream, Some("stream")),
        (ChatFactsError::StreamOptions, Some("stream_options")),
        (ChatFactsError::Tools, Some("tools")),
        (ChatFactsError::AudioOutput, Some("audio")),
        (ChatFactsError::Modalities, Some("modalities")),
        (ChatFactsError::WebSearchOptions, Some("web_search_options")),
        (ChatFactsError::Prediction, Some("prediction")),
    ];

    for (error, param) in cases {
        // Act
        let gateway = GatewayError::from(error);

        // Assert
        assert_eq!(error.param(), param);
        let (message, named) = match gateway {
            GatewayError::BadRequest(message) => (message, None),
            GatewayError::InvalidField { message, param } => (message, Some(param)),
            other => panic!("{error:?} is not a bad request: {other:?}"),
        };
        assert_eq!(message, error.to_string());
        assert_eq!(named, param, "the param travels with the 400");
        // An odd-case spelling is named only in `param`: the message is
        // about the spelling, whichever field it is.
        if let Some(param) = param
            && !matches!(error, ChatFactsError::OddCaseField(_))
        {
            assert!(message.starts_with(param), "{message}");
        }
    }
}

#[test]
fn an_odd_case_spelling_of_a_read_field_is_refused() {
    // Arrange: an upstream matching keys case-insensitively, last match
    // winning, would read these instead of Garmr's copy.
    let kelvin = format!(r#"{{"max_tokens":1,"max_to{}ens":4096}}"#, '\u{212A}');
    let long_s = format!(r#"{{"{}tream":true}}"#, '\u{17F}');
    let bodies = [
        (r#"{"max_tokens":1,"MAX_TOKENS":4096}"#, "max_tokens"),
        (r#"{"N":128}"#, "n"),
        (r#"{"Model":"gpt-6-luna"}"#, "model"),
        (r#"{"Max_Completion_Tokens":5}"#, "max_completion_tokens"),
        (r#"{"Stream":true}"#, "stream"),
        (r#"{"Messages":[]}"#, "messages"),
        (r#"{"Web_Search_Options":{}}"#, "web_search_options"),
        (
            r#"{"stream_options":{"Include_Usage":false}}"#,
            "stream_options",
        ),
        (r#"{"tools":[{"Type":"web_search"}]}"#, "tools"),
        (
            r#"{"tools":[{"type":"function","TYPE":"code_interpreter"}]}"#,
            "tools",
        ),
        (kelvin.as_str(), "max_tokens"),
        (long_s.as_str(), "stream"),
    ];

    for (body, field) in bodies {
        // Act + Assert: refused, naming the field it resembles.
        assert_eq!(
            parse(body),
            Err(ChatFactsError::OddCaseField(field)),
            "{body}"
        );
    }
}

#[test]
fn keys_that_only_resemble_a_read_field_are_fine() {
    for body in [
        r#"{"models":"x","max_token":1,"nn":2,"streams":true}"#,
        r#"{"modèle":"x"}"#,
        r#"{"tools":[{"type":"function","types":"x"}]}"#,
    ] {
        assert!(parse(body).is_ok(), "{body}");
    }
}

#[test]
fn an_odd_case_spelling_in_a_message_counts_as_external_input() {
    for body in [
        r#"{"messages":[{"role":"user","content":[{"Type":"image_url"}]}]}"#,
        r#"{"messages":[{"role":"user","content":[{"type":"text","TYPE":"image_url"}]}]}"#,
        r#"{"messages":[{"role":"user","Content":[{"type":"image_url"}]}]}"#,
        r#"{"messages":[{"role":"assistant","Audio":{"id":"a"}}]}"#,
    ] {
        // Act + Assert: refused nowhere, but never sized from the bytes.
        assert!(ok(body).external_input(), "{body}");
    }
}

/// A body with `count` top-level fields (`"f0":0,…`).
fn with_fields(count: usize) -> String {
    let fields: Vec<String> = (0..count).map(|i| format!(r#""f{i}":0"#)).collect();
    format!("{{{}}}", fields.join(","))
}

#[test]
fn a_body_with_the_most_top_level_fields_allowed_is_read() {
    // Act + Assert
    assert!(parse(&with_fields(MAX_TOP_LEVEL_FIELDS)).is_ok());
}

#[test]
fn a_body_with_one_top_level_field_too_many_is_refused() {
    // Act
    let result = parse(&with_fields(MAX_TOP_LEVEL_FIELDS + 1));

    // Assert
    assert_eq!(result, Err(ChatFactsError::TooManyFields));
    assert_eq!(
        ChatFactsError::TooManyFields.message(),
        "request body has too many top-level fields"
    );
    assert_eq!(ChatFactsError::TooManyFields.param(), None);
}

#[test]
fn stream_options_with_too_many_fields_are_refused() {
    // Arrange
    let at_limit = with_fields(MAX_STREAM_OPTIONS_FIELDS);
    let over = with_fields(MAX_STREAM_OPTIONS_FIELDS + 1);

    // Act
    let accepted = parse(&format!(r#"{{"stream":true,"stream_options":{at_limit}}}"#));
    let refused = parse(&format!(r#"{{"stream":true,"stream_options":{over}}}"#));

    // Assert
    assert!(accepted.is_ok());
    assert_eq!(refused, Err(ChatFactsError::StreamOptionsTooManyFields));
    assert_eq!(
        ChatFactsError::StreamOptionsTooManyFields.message(),
        "stream_options has too many fields"
    );
    assert_eq!(
        ChatFactsError::StreamOptionsTooManyFields.param(),
        Some("stream_options")
    );
}

/// `n` levels of objects (`{"a":{"a":…0…}}`) or of arrays.
fn deep_objects(n: usize) -> String {
    format!("{}0{}", r#"{"a":"#.repeat(n), "}".repeat(n))
}

fn deep_arrays(n: usize) -> String {
    format!("{}0{}", "[".repeat(n), "]".repeat(n))
}

#[test]
fn the_serde_json_deep_input_advisory_never_reaches_the_facts() {
    // Arrange: RUSTSEC-2026-0650 overflows the stack parsing a
    // `serde_json::Value` from deeply nested input. The facts never build
    // one: this sends 100,000 levels, of objects and of arrays, in each
    // place a client controls, on a test thread's small stack.
    let place = |deep: &str| {
        [
            ("the whole body", deep.to_owned()),
            ("an unknown field", format!(r#"{{"model":"m","x":{deep}}}"#)),
            (
                "message content",
                format!(r#"{{"model":"m","messages":[{{"role":"user","content":{deep}}}]}}"#),
            ),
            ("tools", format!(r#"{{"model":"m","tools":{deep}}}"#)),
            (
                "stream_options",
                format!(r#"{{"model":"m","stream":true,"stream_options":{deep}}}"#),
            ),
        ]
    };
    let objects = deep_objects(100_000);
    let arrays = deep_arrays(100_000);

    // Act
    let outcome = |body: &str| parse(body).map(|_| ());
    let from_objects: Vec<_> = place(&objects)
        .map(|(at, body)| (at, outcome(&body)))
        .into();
    let from_arrays: Vec<_> = place(&arrays).map(|(at, body)| (at, outcome(&body))).into();

    // Assert: each is answered (a 400 or read past), none recursed.
    assert_eq!(
        from_objects,
        [
            ("the whole body", Ok(())),
            ("an unknown field", Ok(())),
            ("message content", Ok(())),
            ("tools", Err(ChatFactsError::Tools)),
            ("stream_options", Ok(())),
        ]
    );
    assert_eq!(
        from_arrays,
        [
            ("the whole body", Err(ChatFactsError::NotJson)),
            ("an unknown field", Ok(())),
            ("message content", Ok(())),
            ("tools", Err(ChatFactsError::Tools)),
            ("stream_options", Err(ChatFactsError::StreamOptions)),
        ]
    );
}

#[test]
fn facts_aimed_at_an_alias_target_change_only_the_model() {
    // Arrange
    let sent = ok(r#"{"model":"chat","max_tokens":7,"n":2,"stream":true}"#);

    // Act
    let aimed = sent.aimed_at("llama3.1:latest");

    // Assert: the target is the exact name and the label; every other fact
    // is the client's.
    let model = aimed.model().expect("a model");
    assert_eq!(model.exact(), Some("llama3.1:latest"));
    assert_eq!(model.label(), "llama3.1:latest");
    assert_eq!(aimed.max_tokens(), Some(7));
    assert_eq!(aimed.n(), 2);
    assert!(aimed.stream());
    assert_eq!(aimed.stream_options(), sent.stream_options());
}

#[test]
fn the_deep_input_advisory_s_own_shape_never_reaches_the_facts() {
    // Arrange: RUSTSEC-2026-0650's shape (the reserved key chained through
    // strings, which restarted serde_json's 128-level limit when building
    // a `Value`), 12 links, in each place a client controls.
    let chain = crate::provider::json::reserved_key_chain(12);
    let bodies = [
        ("the whole body", chain.clone()),
        (
            "an unknown field",
            format!(r#"{{"model":"m","x":{chain}}}"#),
        ),
        (
            "message content",
            format!(r#"{{"model":"m","messages":[{{"role":"user","content":{chain}}}]}}"#),
        ),
        (
            "stream_options",
            format!(r#"{{"model":"m","stream":true,"stream_options":{chain}}}"#),
        ),
    ];

    // Act
    let outcomes: Vec<_> = bodies
        .iter()
        .map(|(at, body)| (*at, parse(body).map(|_| ())))
        .collect();

    // Assert: each answered without following a link.
    assert_eq!(
        outcomes,
        [
            ("the whole body", Err(ChatFactsError::NotJson)),
            ("an unknown field", Ok(())),
            ("message content", Ok(())),
            ("stream_options", Err(ChatFactsError::StreamOptions)),
        ]
    );
}
