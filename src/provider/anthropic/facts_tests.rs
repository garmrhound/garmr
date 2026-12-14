//! Tests for [`super::facts`].

use super::facts::*;

fn parse(json: &str) -> Result<RequestFacts, FactsError> {
    RequestFacts::parse(json.as_bytes())
}

#[test]
fn reads_the_model_and_max_tokens() {
    // Act
    let facts = parse(r#"{"model":"claude-sonnet-5-5","max_tokens":1024,"messages":[]}"#);

    // Assert
    let expected = RequestFacts {
        model: Some("claude-sonnet-5-5".into()),
        max_tokens: 1024,
        web_searches: ToolUses::None,
        web_fetches: ToolUses::None,
        other_server_tools: false,
        external_input: false,
        beta: false,
    };
    assert_eq!(facts, Ok(expected));
}

#[test]
fn the_model_is_only_a_label() {
    // Act
    let odd = parse(r#"{"model":"bad model\n","max_tokens":1}"#).unwrap();
    let number = parse(r#"{"model":7,"max_tokens":1}"#).unwrap();
    let null = parse(r#"{"model":null,"max_tokens":1}"#).unwrap();
    let missing = parse(r#"{"max_tokens":1}"#).unwrap();

    // Assert
    assert_eq!(odd.model.as_deref(), Some("invalid"));
    assert_eq!(number.model.as_deref(), Some("invalid"));
    assert_eq!(null.model, None);
    assert_eq!(missing.model, None);
}

#[test]
fn max_tokens_must_be_a_positive_integer() {
    for body in [
        r#"{"model":"m"}"#,
        r#"{"max_tokens":0}"#,
        r#"{"max_tokens":-5}"#,
        r#"{"max_tokens":1.5}"#,
        r#"{"max_tokens":"10"}"#,
        r#"{"max_tokens":null}"#,
        r#"{"max_tokens":[1]}"#,
        r#"{"max_tokens":18446744073709551616}"#,
    ] {
        assert_eq!(parse(body), Err(FactsError::MaxTokens), "{body}");
    }
}

#[test]
fn anything_but_one_json_object_is_refused() {
    let bom = "\u{feff}{\"max_tokens\":1}";
    for body in [
        "",
        "not json",
        "[1,2]",
        "\"text\"",
        "{\"max_tokens\":1",
        "null",
        "{} {}",
        bom,
    ] {
        assert_eq!(parse(body), Err(FactsError::NotJson), "{body:?}");
    }
    assert!(
        parse(" \n {\"max_tokens\":1} \n").is_ok(),
        "whitespace is fine"
    );
}

#[test]
fn a_repeated_field_is_refused_rather_than_guessed() {
    // Garmr and Anthropic might each read a different copy.
    for body in [
        r#"{"max_tokens":1,"max_tokens":2}"#,
        r#"{"max_tokens":1,"model":"a","model":"b"}"#,
        r#"{"max_tokens":1,"tools":[],"tools":[]}"#,
        r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":100,"max_uses":1}]}"#,
        r#"{"max_tokens":1,"tools":[{"type":"custom","type":"web_search_1"}]}"#,
    ] {
        assert_eq!(parse(body), Err(FactsError::RepeatedField), "{body}");
    }
}

#[test]
fn server_tool_limits_are_summed_by_kind() {
    // Arrange
    let body = r#"{"max_tokens":1,"tools":[
        {"type":"web_search_20260209","name":"web_search","max_uses":3},
        {"type":"web_search_20250305","name":"search_two","max_uses":2},
        {"type":"web_fetch_20260209","name":"web_fetch"},
        {"name":"get_weather","input_schema":{"type":"object"}}
    ]}"#;

    // Act
    let facts = parse(body).unwrap();

    // Assert
    assert_eq!(facts.web_searches, ToolUses::AtMost(5));
    assert_eq!(facts.web_fetches, ToolUses::Unlimited);
    assert!(!facts.other_server_tools);
    assert!(facts.external_input, "search and fetch results add input");
}

#[test]
fn one_unlimited_tool_makes_the_kind_unlimited() {
    // Arrange
    let body = r#"{"max_tokens":1,"tools":[
        {"type":"web_search_20260209","max_uses":3},
        {"type":"web_search_20250305"}
    ]}"#;

    // Act + Assert
    assert_eq!(parse(body).unwrap().web_searches, ToolUses::Unlimited);
}

#[test]
fn malformed_max_uses_count_as_unlimited_and_huge_ones_are_refused() {
    // Act
    let malformed =
        parse(r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":"lots"}]}"#);
    let huge = parse(
        r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":18000000000000000000}]}"#,
    );
    let summed = parse(
        r#"{"max_tokens":1,"tools":[{"type":"web_fetch_1","max_uses":600},{"type":"web_fetch_2","max_uses":600}]}"#,
    );
    let at_limit = parse(r#"{"max_tokens":1,"tools":[{"type":"web_fetch_1","max_uses":1000}]}"#);

    // Assert
    assert_eq!(malformed.unwrap().web_searches, ToolUses::Unlimited);
    assert_eq!(huge, Err(FactsError::TooManyToolUses));
    assert_eq!(summed, Err(FactsError::TooManyToolUses));
    assert_eq!(at_limit.unwrap().web_fetches, ToolUses::AtMost(1000));
}

#[test]
fn tool_kinds_are_told_apart() {
    // Arrange
    let with = |kind: &str| format!(r#"{{"max_tokens":1,"tools":[{{"type":"{kind}"}}]}}"#);

    for kind in [
        "custom",
        "bash_20250124",
        "text_editor_20250728",
        "computer_20251124",
        "memory_20250818",
    ] {
        // Act
        let facts = parse(&with(kind)).unwrap();

        // Assert
        assert!(
            !facts.other_server_tools && !facts.external_input,
            "{kind} is client-run"
        );
    }
    for kind in [
        "code_execution_20250825",
        "tool_search_tool_regex_20251119",
        "mcp_toolset",
        "brand_new_tool_20270101",
    ] {
        let facts = parse(&with(kind)).unwrap();

        assert!(
            facts.other_server_tools && facts.external_input,
            "{kind} is server-run"
        );
    }
}

#[test]
fn input_from_outside_the_body_is_noticed_however_it_is_spelled() {
    // Arrange
    let cases = [
        r#"{"type":"document","source":{"type":"file","file_id":"file_1"}}"#,
        r#"{"type":"image","source":{"type":"url","url":"https://x/y.png"}}"#,
        r#"{"type":"document","source":{"type":"url","url":"https://x"}}"#,
        r#"{"type":"tool_result","content":[{"type":"document","source":{"file_id":"f"}}]}"#,
    ];

    for block in cases {
        let body =
            format!(r#"{{"max_tokens":1,"messages":[{{"role":"user","content":[{block}]}}]}}"#);

        // Act + Assert
        assert!(parse(&body).unwrap().external_input, "{block}");
    }
    for body in [
        r#"{"max_tokens":1,"mcp_servers":[]}"#,
        r#"{"max_tokens":1,"container":"c"}"#,
        r#"{"max_tokens":1,"system":[{"type":"text","text":"x","citations":{"type":"url"}}]}"#,
    ] {
        assert!(parse(body).unwrap().external_input, "{body}");
    }
}

#[test]
fn inline_content_is_not_external() {
    // Arrange: base64 and text sources, and "url" as a mere value.
    let body = r#"{"max_tokens":1,"system":"see url","messages":[{"role":"user","content":[
        {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}},
        {"type":"document","source":{"type":"text","media_type":"text/plain","data":"hi"}},
        {"type":"text","text":"url file file_id"}
    ]}]}"#;

    // Act + Assert
    assert!(!parse(body).unwrap().external_input);
}

#[test]
fn a_wide_tools_array_is_summarised_without_keeping_it() {
    // Arrange: about 2 million non-tool elements.
    let body = format!(
        r#"{{"max_tokens":1,"tools":[{}0]}}"#,
        "0,".repeat(2_000_000)
    );

    // Act
    let facts = parse(&body).unwrap();

    // Assert
    assert_eq!(facts.web_searches, ToolUses::None);
    assert!(!facts.external_input);
}

#[test]
fn every_json_type_is_accepted_where_a_field_is_read() {
    // Arrange: odd but valid JSON in each position the parser reads.
    let values = [
        r#"true"#,
        r#"null"#,
        r#"1.5"#,
        r#"-3"#,
        r#""s""#,
        r#"[1,{"a":[]}]"#,
        r#"{"a":{"b":1}}"#,
        r#"7"#,
    ];

    for value in values {
        let bodies = [
            format!(r#"{{"max_tokens":1,"model":{value}}}"#),
            format!(r#"{{"max_tokens":1,"tools":{value}}}"#),
            format!(r#"{{"max_tokens":1,"tools":[{value}]}}"#),
            format!(r#"{{"max_tokens":1,"tools":[{{"type":{value},"max_uses":{value}}}]}}"#),
            format!(r#"{{"max_tokens":1,"messages":[{{"type":{value},"x":{value}}}]}}"#),
            format!(r#"{{"max_tokens":1,"system":{value}}}"#),
        ];
        for body in bodies {
            // Act
            let facts = parse(&body);

            // Assert: it parses (or is a clear 400), never panics.
            assert!(facts.is_ok(), "{body}: {facts:?}");
        }
    }
}

#[test]
fn a_tool_type_that_is_not_a_string_is_treated_as_server_side() {
    for kind in ["7", "true", "{}", "[]"] {
        // Act
        let facts = parse(&format!(
            r#"{{"max_tokens":1,"tools":[{{"type":{kind}}}]}}"#
        ))
        .unwrap();

        // Assert: never assumed free.
        assert!(facts.other_server_tools, "{kind}");
    }
}

#[test]
fn a_tool_call_input_is_not_mistaken_for_content() {
    // Arrange: an agent replays a call whose arguments look like a source.
    let body = r#"{"max_tokens":1,"messages":[{"role":"assistant","content":[
        {"type":"tool_use","id":"t1","name":"open","input":{"type":"file","file_id":"x"}}
    ]}]}"#;

    // Act + Assert
    assert!(!parse(body).unwrap().external_input);
}

#[test]
fn an_oversized_max_uses_is_refused_even_beside_an_unlimited_tool() {
    // Act
    let facts = parse(
        r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":5000},{"type":"web_search_2"}]}"#,
    );

    // Assert
    assert_eq!(facts, Err(FactsError::TooManyToolUses));
}

#[test]
fn nesting_past_the_limit_has_its_own_message() {
    // Arrange
    let deep = format!(
        r#"{{"max_tokens":1,"system":{}0{}}}"#,
        "[".repeat(200),
        "]".repeat(200)
    );

    // Act + Assert
    assert_eq!(parse(&deep), Err(FactsError::TooDeep));
}

#[test]
fn the_serde_json_deep_input_advisory_never_reaches_the_facts() {
    // Arrange: RUSTSEC-2026-0650 overflows the stack parsing a
    // `serde_json::Value` from deeply nested input. The facts never build
    // one: this sends 100,000 levels, of objects and of arrays, in each
    // place a client controls, on a test thread's small stack.
    let objects = format!("{}0{}", r#"{"a":"#.repeat(100_000), "}".repeat(100_000));
    let arrays = format!("{}0{}", "[".repeat(100_000), "]".repeat(100_000));
    let place = |deep: &str| {
        [
            ("the whole body", deep.to_owned()),
            (
                "an unknown field",
                format!(r#"{{"max_tokens":1,"x":{deep}}}"#),
            ),
            (
                "message content",
                format!(r#"{{"max_tokens":1,"messages":[{{"role":"user","content":{deep}}}]}}"#),
            ),
            ("tools", format!(r#"{{"max_tokens":1,"tools":{deep}}}"#)),
            ("system", format!(r#"{{"max_tokens":1,"system":{deep}}}"#)),
        ]
    };

    // Act
    let outcome = |body: &str| parse(body).map(|_| ());
    let from_objects: Vec<_> = place(&objects)
        .map(|(at, body)| (at, outcome(&body)))
        .into();
    let from_arrays: Vec<_> = place(&arrays).map(|(at, body)| (at, outcome(&body))).into();

    // Assert: each is answered (a 400 or read past), none recursed. Tools
    // that are not a list of objects hold no server tool, so they pass, and
    // Anthropic refuses them.
    let too_deep = Err(FactsError::TooDeep);
    assert_eq!(
        from_objects,
        [
            ("the whole body", too_deep),
            ("an unknown field", too_deep),
            ("message content", too_deep),
            ("tools", Ok(())),
            ("system", too_deep),
        ]
    );
    assert_eq!(
        from_arrays,
        [
            ("the whole body", Err(FactsError::NotJson)),
            ("an unknown field", too_deep),
            ("message content", too_deep),
            ("tools", Ok(())),
            ("system", too_deep),
        ]
    );
}

#[test]
fn the_deep_input_advisory_s_own_shape_never_reaches_the_facts() {
    // Arrange: RUSTSEC-2026-0650's shape (the reserved key chained through
    // strings, which restarted serde_json's 128-level limit when building
    // a `Value`, so our own depth check would not notice one being built),
    // 12 links, in each place a client controls.
    let chain = crate::provider::json::reserved_key_chain(12);
    let bodies = [
        ("the whole body", chain.clone()),
        (
            "an unknown field",
            format!(r#"{{"max_tokens":1,"x":{chain}}}"#),
        ),
        (
            "message content",
            format!(r#"{{"max_tokens":1,"messages":[{{"role":"user","content":{chain}}}]}}"#),
        ),
        ("system", format!(r#"{{"max_tokens":1,"system":{chain}}}"#)),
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
            ("the whole body", Err(FactsError::NotJson)),
            ("an unknown field", Ok(())),
            ("message content", Ok(())),
            ("system", Ok(())),
        ]
    );
}

#[test]
fn an_odd_case_spelling_of_a_top_level_field_garmr_reads_is_refused() {
    // Arrange: an upstream matching keys case-insensitively (Go's
    // encoding/json, last match wins) would read each odd spelling as the
    // field Garmr reads, so the two could see different values.
    let bodies = [
        r#"{"model":"m","Model":"n","max_tokens":1}"#,
        r#"{"max_tokens":1,"MAX_TOKENS":100000}"#,
        r#"{"max_tokens":1,"Max_Tokens":100000}"#,
        r#"{"max_tokens":1,"max_toKens":100000}"#,
        r#"{"max_tokens":1,"MAX_TOKENS":100000}"#,
        r#"{"max_tokens":1,"Tools":[{"type":"web_search_20260209"}]}"#,
        r#"{"max_tokens":1,"MCP_Servers":[]}"#,
        r#"{"max_tokens":1,"Container":"c"}"#,
    ];

    for body in bodies {
        // Act
        let facts = parse(body);

        // Assert
        assert_eq!(facts, Err(FactsError::OddCaseField), "{body}");
    }
}

#[test]
fn an_odd_case_spelling_of_a_tool_field_garmr_reads_is_refused() {
    let bodies = [
        r#"{"max_tokens":1,"tools":[{"type":"custom","Type":"web_search_20260209"}]}"#,
        r#"{"max_tokens":1,"tools":[{"type":"web_search_20260209","max_uses":1,"Max_Uses":900}]}"#,
        r#"{"max_tokens":1,"tools":[{"name":"t","ſype":"x"}]}"#,
    ];

    for body in bodies {
        // Act
        let facts = parse(body);

        // Assert
        assert_eq!(facts, Err(FactsError::OddCaseField), "{body}");
    }
}

#[test]
fn an_odd_case_source_field_in_content_is_assumed_external() {
    // Arrange: content is the client's own shape at any depth, so an odd
    // spelling there is sized as the worst case rather than refused.
    let bodies = [
        r#"{"max_tokens":1,"messages":[{"role":"user","content":[{"type":"text","Type":"url"}]}]}"#,
        r#"{"max_tokens":1,"messages":[{"role":"user","content":[{"type":"document","source":{"TYPE":"base64"}}]}]}"#,
        r#"{"max_tokens":1,"messages":[{"role":"user","content":[{"type":"image","source":{"File_Id":"f"}}]}]}"#,
        r#"{"max_tokens":1,"output_format":{"type":"json_schema","schema":{"properties":{"Type":{"type":"string"}}}}}"#,
    ];

    for body in bodies {
        // Act
        let facts = parse(body).unwrap();

        // Assert
        assert!(facts.external_input, "{body}");
    }
}

#[test]
fn an_odd_case_input_is_searched_like_any_other_field() {
    // Arrange: only an exact `input` is a tool call's own arguments.
    let body = r#"{"max_tokens":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","Input":{"source":{"type":"url"}}}]}]}"#;

    // Act
    let facts = parse(body).unwrap();

    // Assert
    assert!(facts.external_input);
}

#[test]
fn exact_spellings_and_unrelated_keys_still_pass() {
    // Arrange: same letters but a different length, or a different word.
    let body = r#"{"model":"m","max_tokens":1,"models":"x","max_token":5,"tool":[],"messages":[{"role":"user","content":[{"type":"text","text":"hi","types":"url"}]}]}"#;

    // Act
    let facts = parse(body).unwrap();

    // Assert
    assert_eq!(facts.max_tokens, 1);
    assert!(!facts.external_input);
}
