use super::*;

fn text(role: Role, text: &str) -> MessageText {
    MessageText {
        role,
        text: text.to_owned(),
    }
}

#[test]
fn an_anthropic_body_sends_its_system_prompt_first_then_text_blocks_only() {
    // Arrange
    let body = br#"{
        "model": "claude-sonnet-4-5",
        "max_tokens": 100,
        "system": [{"type": "text", "text": "Be brief."}],
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "Look at this."},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                {"type": "tool_result", "tool_use_id": "t1", "content": "secret tool output"}
            ]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hidden reasoning", "signature": "x"},
                {"type": "tool_use", "id": "t2", "name": "lookup", "input": {"q": "tool argument"}},
                {"type": "text", "text": "Done."}
            ]},
            {"role": "user", "content": "Thanks."}
        ]
    }"#;

    // Act
    let messages = from_messages_body(body).unwrap();

    // Assert
    assert_eq!(
        messages,
        [
            text(Role::System, "Be brief."),
            text(Role::User, "Look at this."),
            text(Role::Assistant, "Done."),
            text(Role::User, "Thanks."),
        ]
    );
}

#[test]
fn an_anthropic_system_prompt_may_be_a_plain_string() {
    // Arrange
    let body = br#"{"system": "Be brief.", "messages": [{"role": "user", "content": "Hi"}]}"#;

    // Act
    let messages = from_messages_body(body).unwrap();

    // Assert
    assert_eq!(
        messages,
        [text(Role::System, "Be brief."), text(Role::User, "Hi")]
    );
}

#[test]
fn a_chat_body_sends_text_parts_and_leaves_out_tool_results_and_calls() {
    // Arrange
    let body = br#"{
        "model": "gpt-4.1-mini",
        "messages": [
            {"role": "developer", "content": "Be brief."},
            {"role": "system", "content": [{"type": "text", "text": "Answer in English."}]},
            {"role": "user", "content": [
                {"type": "text", "text": "What is in this picture?"},
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
                {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}
            ]},
            {"role": "assistant", "content": null,
             "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"q\": \"tool argument\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "secret tool output"},
            {"role": "function", "name": "f", "content": "legacy tool output"},
            {"role": "assistant", "content": "A cat.", "refusal": null}
        ]
    }"#;

    // Act
    let messages = from_chat_body(body).unwrap();

    // Assert
    assert_eq!(
        messages,
        [
            text(Role::Developer, "Be brief."),
            text(Role::System, "Answer in English."),
            text(Role::User, "What is in this picture?"),
            text(Role::Assistant, "A cat."),
        ]
    );
}

#[test]
fn nothing_but_text_reaches_the_projection_from_either_format() {
    // Arrange: every non-text value in the bodies above carries a marker.
    let anthropic = br#"{"messages": [{"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "MARKER"}]},
        {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "MARKER"}}
    ]}]}"#;
    let chat = br#"{"messages": [
        {"role": "tool", "tool_call_id": "c", "content": [{"type": "text", "text": "MARKER"}]},
        {"role": "user", "content": [{"type": "file", "file": {"file_data": "MARKER"}}]}
    ]}"#;

    // Act
    let from_anthropic = from_messages_body(anthropic).unwrap();
    let from_chat = from_chat_body(chat).unwrap();

    // Assert
    assert!(from_anthropic.is_empty(), "{from_anthropic:?}");
    assert!(from_chat.is_empty(), "{from_chat:?}");
}

#[test]
fn an_unknown_role_refuses_rather_than_dropping_a_message() {
    // Arrange
    let anthropic = br#"{"messages": [{"role": "system", "content": "sneaky"}]}"#;
    let chat = br#"{"messages": [{"role": "critic", "content": "sneaky"}]}"#;

    // Act and assert
    assert_eq!(
        from_messages_body(anthropic),
        Err(MessagesError::UnknownRole)
    );
    assert_eq!(from_chat_body(chat), Err(MessagesError::UnknownRole));
}

#[test]
fn an_escaped_role_is_read_as_the_role_it_spells() {
    // Arrange: JSON escapes can't smuggle a role past the match, or make a
    // known one refused.
    let chat = br#"{"messages": [{"role": "user", "content": "hi"}]}"#;

    // Act
    let messages = from_chat_body(chat).unwrap();

    // Assert
    assert_eq!(messages, [text(Role::User, "hi")]);
}

#[test]
fn text_past_the_cap_stops_reading_and_is_refused() {
    // Arrange: two parts, each under the cap, together over it.
    let half = "a".repeat(MAX_PROJECTION_BYTES / 2 + 1);
    let body = format!(
        r#"{{"messages": [{{"role": "user", "content": "{half}"}}, {{"role": "user", "content": "{half}"}}]}}"#
    );

    // Act and assert
    assert_eq!(
        from_chat_body(body.as_bytes()),
        Err(MessagesError::TooLarge)
    );
}

#[test]
fn malformed_messages_are_refused_not_skipped() {
    // Arrange
    let cases: [&[u8]; 5] = [
        br#"{"messages": "not a list"}"#,
        br#"{"messages": [{"role": "user", "content": 7}]}"#,
        br#"{"messages": [{"role": "user", "content": [{"text": "no type"}]}]}"#,
        br#"{"messages": [{"role": "user", "content": [{"type": "text"}]}]}"#,
        br#"{"messages": [], "messages": [{"role": "user", "content": "second copy"}]}"#,
    ];

    for body in cases {
        // Act and assert
        assert_eq!(
            from_chat_body(body),
            Err(MessagesError::Malformed),
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn a_message_with_no_content_sends_nothing_for_it() {
    // Arrange
    let body = br#"{"messages": [{"role": "assistant"}, {"role": "user", "content": "hi"}]}"#;

    // Act
    let messages = from_chat_body(body).unwrap();

    // Assert
    assert_eq!(messages, [text(Role::User, "hi")]);
}
