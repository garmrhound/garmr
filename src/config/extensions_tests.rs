//! `[[extensions]]` parsing and every load-time refusal (5c task 2).

use std::{path::PathBuf, time::Duration};

use crate::config::{
    Capabilities, ClientTls, Config, ConfigError, DataClassification, ExtensionSlot, OnFailure,
    Secret,
    extensions::NOT_CALLED_YET,
    tests::{config_toml, env_with_secrets},
};

const SIGNING_ENV: &str = "OFFICE_HOURS_SIGNING_SECRET";
const SIGNING_SECRET: &str = "0123456789abcdef0123456789abcdef-signing";
const SHORT_ENV: &str = "SHORT_SIGNING_SECRET";

fn env(name: &str) -> Option<String> {
    match name {
        SIGNING_ENV => Some(SIGNING_SECRET.to_owned()),
        SHORT_ENV => Some("too-short".to_owned()),
        "OPENAI_KEY" => Some("sk-openai".to_owned()),
        other => env_with_secrets(other),
    }
}

/// One entry: `name`, `url` and the lines after them. `slot` and
/// `timeout_ms` are added unless `extra` sets them.
fn entry(name: &str, url: &str, extra: &str) -> String {
    let slot = if extra.contains("slot =") {
        ""
    } else {
        "slot = \"policy\"\n"
    };
    let timeout = if extra.contains("timeout_ms") {
        ""
    } else {
        "timeout_ms = 50\n"
    };
    format!("[[extensions]]\nname = \"{name}\"\nurl = \"{url}\"\n{slot}{timeout}{extra}\n")
}

fn parse(entries: &str) -> Result<Config, ConfigError> {
    Config::parse(&config_toml(entries), env)
}

fn refusal(entries: &str) -> String {
    match parse(entries) {
        Err(error @ ConfigError::Invalid(_)) => error.to_string(),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

const SIGNED: &str = "signing_secret_env = \"OFFICE_HOURS_SIGNING_SECRET\"";

#[test]
fn a_config_without_extensions_has_none() {
    // Act
    let config = parse("").unwrap();

    // Assert
    assert!(config.extensions.is_empty());
}

#[test]
fn the_adr_example_entry_is_read_with_every_field() {
    // Arrange
    let source = entry(
        "office-hours",
        "https://policy.internal:8443/v1/check",
        &format!(
            "on_failure = \"deny\"\ndata_classification = \"identity\"\n\
             capabilities = [\"read_identity\"]\n{SIGNED}"
        ),
    );

    // Act
    let config = parse(&source).unwrap();

    // Assert
    let [callout] = config.extensions.as_slice() else {
        panic!("{:?}", config.extensions);
    };
    assert_eq!(callout.name, "office-hours");
    assert_eq!(callout.slot, ExtensionSlot::Policy);
    assert_eq!(
        callout.url.as_str(),
        "https://policy.internal:8443/v1/check"
    );
    assert_eq!(callout.timeout, Duration::from_millis(50));
    assert_eq!(callout.on_failure, OnFailure::Deny);
    assert_eq!(callout.data_classification, DataClassification::Identity);
    assert_eq!(
        callout.capabilities,
        Capabilities {
            read_identity: true,
            read_prompt: false
        }
    );
    assert_eq!(
        callout.signing_secret.as_ref().map(Secret::expose),
        Some(SIGNING_SECRET)
    );
    assert_eq!(callout.authentication(), "signed");
    assert!(!callout.is_unauthenticated_remote());
}

#[test]
fn the_smallest_entry_defaults_to_metadata_deny_and_no_capabilities() {
    // Act
    let config = parse(&entry("ban", "http://127.0.0.1:9000/check", "")).unwrap();

    // Assert
    let callout = &config.extensions[0];
    assert_eq!(callout.on_failure, OnFailure::Deny);
    assert_eq!(callout.data_classification, DataClassification::Metadata);
    assert_eq!(callout.capabilities, Capabilities::default());
    assert_eq!(callout.authentication(), "none");
    assert!(!callout.is_unauthenticated_remote(), "loopback");
}

#[test]
fn entries_keep_their_file_order() {
    // Act
    let config = parse(&format!(
        "{}{}",
        entry("second-in-name", "http://localhost:9001/a", ""),
        entry(
            "a-first-in-name",
            "http://[::1]:9002/b",
            "on_failure = \"skip\""
        ),
    ))
    .unwrap();

    // Assert
    let names: Vec<&str> = config.extensions.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["second-in-name", "a-first-in-name"]);
    assert_eq!(config.extensions[1].on_failure, OnFailure::Skip);
}

#[test]
fn a_bad_name_is_refused_without_naming_it() {
    for name in ["", "Office", "1st", "has space", "dot.ted", &"a".repeat(65)] {
        // Act
        let message = refusal(&entry(name, "http://127.0.0.1:9000/", ""));

        // Assert
        assert!(message.contains("extensions[0]: name must be"), "{message}");
        if !name.is_empty() {
            assert!(!message.contains(name), "{message}");
        }
    }
}

#[test]
fn the_longest_name_is_accepted() {
    // Act
    let config = parse(&entry(&"a".repeat(64), "http://127.0.0.1:9000/", "")).unwrap();

    // Assert
    assert_eq!(config.extensions[0].name.len(), 64);
}

#[test]
fn a_name_used_twice_is_refused() {
    // Act
    let message = refusal(&format!(
        "{}{}",
        entry("ban", "http://127.0.0.1:9000/", ""),
        entry("ban", "http://127.0.0.1:9001/", ""),
    ));

    // Assert
    assert!(message.contains("extensions[1] (ban)"), "{message}");
    assert!(message.contains("already used"), "{message}");
}

#[test]
fn each_later_slot_is_refused_naming_its_milestone() {
    for (slot, milestone) in [
        ("guardrail", "milestone 10"),
        ("sink", "milestone 9"),
        ("router", "milestone 12"),
    ] {
        // Act
        let message = refusal(&entry(
            "x",
            "http://127.0.0.1:9000/",
            &format!("slot = \"{slot}\""),
        ));

        // Assert
        assert!(message.contains(milestone), "{slot}: {message}");
        assert!(message.contains("slot = \"policy\""), "{slot}: {message}");
    }
}

#[test]
fn an_unknown_slot_is_refused_without_echoing_it() {
    // Act
    let message = refusal(&entry(
        "x",
        "http://127.0.0.1:9000/",
        "slot = \"sk-ant-pasted-here\"",
    ));

    // Assert
    assert!(message.contains("slot must be \"policy\""), "{message}");
    assert!(!message.contains("sk-ant"), "{message}");
}

#[test]
fn timeout_ms_is_required_with_no_default() {
    // Arrange: `entry` adds a timeout unless the extra text names one.
    let source = "[[extensions]]\nname = \"x\"\nslot = \"policy\"\nurl = \"http://127.0.0.1:9/\"\n";

    // Act
    let message = refusal(source);

    // Assert
    assert!(message.contains("timeout_ms is required"), "{message}");
    assert!(message.contains("from 5 to 1000"), "{message}");
}

#[test]
fn timeout_ms_outside_5_to_1000_is_refused_and_the_bounds_are_accepted() {
    for ms in [0, 4, 1_001, 60_000] {
        let message = refusal(&entry(
            "x",
            "http://127.0.0.1:9000/",
            &format!("timeout_ms = {ms}"),
        ));
        assert!(
            message.contains("timeout_ms must be from 5 to 1000"),
            "{ms}: {message}"
        );
    }
    for ms in [5, 1_000] {
        let config = parse(&entry(
            "x",
            "http://127.0.0.1:9000/",
            &format!("timeout_ms = {ms}"),
        ))
        .unwrap();
        assert_eq!(config.extensions[0].timeout, Duration::from_millis(ms));
    }
}

#[test]
fn an_unknown_on_failure_is_refused() {
    // Act
    let message = refusal(&entry(
        "x",
        "http://127.0.0.1:9000/",
        "on_failure = \"allow\"",
    ));

    // Assert
    assert!(
        message.contains("on_failure must be \"deny\" or \"skip\""),
        "{message}"
    );
}

#[test]
fn an_unknown_classification_is_refused() {
    // Act
    let message = refusal(&entry(
        "x",
        "http://127.0.0.1:9000/",
        "data_classification = \"secret\"",
    ));

    // Assert
    assert!(message.contains("data_classification must be"), "{message}");
}

#[test]
fn a_capability_above_the_declared_class_is_refused_naming_the_class_it_needs() {
    for (class, capability, needs) in [
        ("metadata", "read_identity", "identity"),
        ("metadata", "read_prompt", "content"),
        ("identity", "read_prompt", "content"),
    ] {
        // Act
        let message = refusal(&entry(
            "x",
            "https://policy.internal/check",
            &format!(
                "data_classification = \"{class}\"\ncapabilities = [\"{capability}\"]\n{SIGNED}"
            ),
        ));

        // Assert
        assert!(
            message.contains(&format!(
                "{capability} needs data_classification = \"{needs}\""
            )),
            "{class} {capability}: {message}"
        );
    }
}

#[test]
fn the_default_class_refuses_read_identity() {
    // Act: no data_classification line, so `metadata`.
    let message = refusal(&entry(
        "x",
        "https://policy.internal/check",
        &format!("capabilities = [\"read_identity\"]\n{SIGNED}"),
    ));

    // Assert
    assert!(
        message.contains("read_identity needs data_classification = \"identity\""),
        "{message}"
    );
}

#[test]
fn a_content_entry_may_hold_both_capabilities() {
    // Act
    let config = parse(&entry(
        "x",
        "https://policy.internal/check",
        &format!(
            "data_classification = \"content\"\ncapabilities = [\"read_prompt\", \
             \"read_identity\"]\n{SIGNED}"
        ),
    ))
    .unwrap();

    // Assert
    assert_eq!(
        config.extensions[0].capabilities.names(),
        ["read_identity", "read_prompt"]
    );
}

#[test]
fn later_and_unknown_capabilities_and_repeats_are_refused() {
    for (capability, expected) in [
        ("\"redact_messages\"", "milestone 10"),
        ("\"read_tool_arguments\"", "milestone 17"),
        ("\"read_everything\"", "capabilities may hold"),
        ("\"read_prompt\", \"read_prompt\"", "more than once"),
    ] {
        let message = refusal(&entry(
            "x",
            "https://policy.internal/check",
            &format!("data_classification = \"content\"\ncapabilities = [{capability}]\n{SIGNED}"),
        ));
        assert!(message.contains(expected), "{capability}: {message}");
    }
}

#[test]
fn a_policy_callout_beyond_loopback_must_use_https() {
    // Act
    let message = refusal(&entry("x", "http://10.0.0.7:9000/secret-path", SIGNED));

    // Assert
    assert!(message.contains("must use https"), "{message}");
    assert!(!message.contains("secret-path"), "{message}");
    assert!(!message.contains("10.0.0.7"), "{message}");
}

#[test]
fn allow_cleartext_is_refused_on_a_policy_entry() {
    // Act
    let message = refusal(&entry(
        "x",
        "http://10.0.0.7:9000/",
        &format!("allow_cleartext = true\n{SIGNED}"),
    ));

    // Assert
    assert!(
        message.contains("allow_cleartext can't be set"),
        "{message}"
    );
}

#[test]
fn identity_and_content_entries_refuse_http_even_on_loopback() {
    for (class, capability) in [("identity", "read_identity"), ("content", "read_prompt")] {
        // Act
        let message = refusal(&entry(
            "x",
            "http://127.0.0.1:9000/",
            &format!("data_classification = \"{class}\"\ncapabilities = [\"{capability}\"]"),
        ));

        // Assert
        assert!(
            message.contains(&format!(
                "data_classification = \"{class}\" callout must use https, even on loopback"
            )),
            "{message}"
        );
    }
}

#[test]
fn a_url_with_userinfo_a_query_a_fragment_or_another_scheme_is_refused_unechoed() {
    for (url, expected) in [
        (
            "https://user:hunter2@policy.internal/",
            "user name or password",
        ),
        (
            "https://policy.internal/check?token=hunter2",
            "query or fragment",
        ),
        ("https://policy.internal/check#hunter2", "query or fragment"),
        (
            "ftp://policy.internal/hunter2",
            "url must use http or https",
        ),
        ("not a url hunter2", "url is not a valid URL"),
    ] {
        let message = refusal(&entry("x", url, SIGNED));
        assert!(message.contains(expected), "{url}: {message}");
        assert!(!message.contains("hunter2"), "{url}: {message}");
        assert!(!message.contains("base_url"), "{url}: {message}");
    }
}

#[test]
fn a_callout_beyond_loopback_with_no_authentication_is_refused() {
    // Act
    let message = refusal(&entry("x", "https://policy.internal/check", ""));

    // Assert
    assert!(
        message.contains("must prove the call came from Garmr"),
        "{message}"
    );
    assert!(
        message.contains("allow_unauthenticated = true"),
        "{message}"
    );
}

#[test]
fn allow_unauthenticated_lets_an_unsigned_remote_callout_load_and_marks_it() {
    // Act
    let config = parse(&entry(
        "x",
        "https://policy.internal/check",
        "allow_unauthenticated = true",
    ))
    .unwrap();

    // Assert
    let callout = &config.extensions[0];
    assert!(callout.allow_unauthenticated);
    assert!(callout.is_unauthenticated_remote());
    assert_eq!(callout.authentication(), "none");
}

#[test]
fn a_client_certificate_authenticates_a_remote_callout() {
    // Act
    let config = parse(&entry(
        "x",
        "https://policy.internal/check",
        "tls_client_cert_file = \"/run/secrets/garmr.crt\"\n\
         tls_client_key_file = \"/run/secrets/garmr.key\"\n\
         tls_ca_file = \"/run/secrets/policy-ca.pem\"",
    ))
    .unwrap();

    // Assert
    let callout = &config.extensions[0];
    assert_eq!(
        callout.client_tls,
        Some(ClientTls {
            cert_file: PathBuf::from("/run/secrets/garmr.crt"),
            key_file: PathBuf::from("/run/secrets/garmr.key"),
        })
    );
    assert_eq!(
        callout.tls_ca_file,
        Some(PathBuf::from("/run/secrets/policy-ca.pem"))
    );
    assert_eq!(callout.authentication(), "mtls");
    assert!(!callout.is_unauthenticated_remote());
}

#[test]
fn a_certificate_without_its_key_or_the_other_way_round_is_refused() {
    for extra in [
        "tls_client_cert_file = \"/c.crt\"",
        "tls_client_key_file = \"/c.key\"",
    ] {
        let message = refusal(&entry(
            "x",
            "https://policy.internal/check",
            &format!("{extra}\n{SIGNED}"),
        ));
        assert!(
            message.contains("must be set together"),
            "{extra}: {message}"
        );
    }
}

#[test]
fn an_empty_or_blank_tls_path_is_refused() {
    for path in ["", "   "] {
        // Act
        let message = refusal(&entry(
            "x",
            "https://policy.internal/check",
            &format!("tls_ca_file = \"{path}\"\n{SIGNED}"),
        ));

        // Assert
        assert!(
            message.contains("tls_ca_file must not be empty"),
            "{path:?}: {message}"
        );
    }
}

#[test]
fn tls_fields_on_an_http_url_are_refused() {
    // Act
    let message = refusal(&entry(
        "x",
        "http://127.0.0.1:9000/",
        "tls_ca_file = \"/ca.pem\"",
    ));

    // Assert
    assert!(
        message.contains("the tls_ fields need an https url"),
        "{message}"
    );
}

#[test]
fn a_missing_signing_secret_is_refused_naming_the_variable() {
    // Act
    let result = parse(&entry(
        "x",
        "https://policy.internal/check",
        "signing_secret_env = \"UNSET_SIGNING_SECRET\"",
    ));

    // Assert
    match result {
        Err(ConfigError::MissingEnv(name)) => assert_eq!(name, "UNSET_SIGNING_SECRET"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_short_signing_secret_is_refused_without_echoing_it() {
    // Act
    let message = refusal(&entry(
        "x",
        "https://policy.internal/check",
        "signing_secret_env = \"SHORT_SIGNING_SECRET\"",
    ));

    // Assert
    assert!(message.contains("at least 32 bytes"), "{message}");
    assert!(!message.contains("too-short"), "{message}");
}

#[test]
fn a_secret_pasted_as_the_variable_name_is_refused_unechoed() {
    // Act
    let message = refusal(&entry(
        "x",
        "https://policy.internal/check",
        "signing_secret_env = \"whsec_abcdef0123456789\"",
    ));

    // Assert
    assert!(message.contains("signing_secret_env must be"), "{message}");
    assert!(!message.contains("whsec"), "{message}");
}

#[test]
fn a_signing_secret_may_not_be_one_of_garmrs_own_or_a_providers_key() {
    // Arrange
    let provider = "[[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
                    base_url = \"https://api.openai.com/v1\"\napi_key_env = \"OPENAI_KEY\"\n\
                    catalog = \"openai\"\n";

    // Act
    let garmrs = refusal(&entry(
        "x",
        "https://policy.internal/check",
        "signing_secret_env = \"GARMR_ADMIN_TOKEN\"",
    ));
    let providers = refusal(&format!(
        "{provider}{}",
        entry(
            "x",
            "https://policy.internal/check",
            "signing_secret_env = \"OPENAI_KEY\"",
        )
    ));
    let twice = refusal(&format!(
        "{}{}",
        entry("a", "https://policy.internal/a", SIGNED),
        entry("b", "https://policy.internal/b", SIGNED),
    ));

    // Assert
    assert!(garmrs.contains("one of Garmr's own secrets"), "{garmrs}");
    assert!(providers.contains("already used by"), "{providers}");
    assert!(twice.contains("extensions[1] (b)"), "{twice}");
    assert!(
        twice.contains("already used by extensions[0] (a)"),
        "{twice}"
    );
}

#[test]
fn an_unknown_field_is_refused() {
    // Act
    let result = parse(&entry("x", "http://127.0.0.1:9000/", "send_headers = true"));

    // Assert
    assert!(
        matches!(result, Err(ConfigError::Parse { .. })),
        "{result:?}"
    );
}

#[test]
fn debug_shows_the_host_but_never_the_path_or_the_secret() {
    // Arrange
    let config = parse(&entry(
        "x",
        "https://policy.internal/tenant-token-123/check",
        SIGNED,
    ))
    .unwrap();

    // Act
    let shown = format!("{:?}", config.extensions[0]);

    // Assert
    assert!(shown.contains("policy.internal"), "{shown}");
    assert!(!shown.contains("tenant-token-123"), "{shown}");
    assert!(!shown.contains(SIGNING_SECRET), "{shown}");
}

#[test]
fn the_summary_names_everything_but_the_url_and_the_secret() {
    // Arrange
    let config = parse(&entry(
        "office-hours",
        "https://policy.internal/tenant-token-123/check",
        &format!(
            "data_classification = \"identity\"\ncapabilities = [\"read_identity\"]\n{SIGNED}"
        ),
    ))
    .unwrap();

    // Act
    let summary = config.extensions[0].summary();

    // Assert
    assert_eq!(
        summary,
        "office-hours (policy, identity, read_identity, on_failure deny, 50 ms, auth signed)"
    );
}

#[test]
fn the_refusal_to_serve_says_how_to_start_and_that_check_still_validates() {
    assert!(NOT_CALLED_YET.contains("Remove the [[extensions]] entries to start"));
    assert!(NOT_CALLED_YET.contains("garmr check"));
}

#[test]
fn allow_unauthenticated_where_it_does_nothing_is_refused() {
    for (url, extra) in [
        ("http://127.0.0.1:9000/", ""),
        ("https://policy.internal/check", SIGNED),
        (
            "https://policy.internal/check",
            "tls_client_cert_file = \"/c.crt\"\ntls_client_key_file = \"/c.key\"",
        ),
    ] {
        let message = refusal(&entry(
            "x",
            url,
            &format!("allow_unauthenticated = true\n{extra}"),
        ));
        assert!(
            message.contains("allow_unauthenticated has no effect"),
            "{url} {extra}: {message}"
        );
    }
}

#[test]
fn allow_cleartext_is_refused_whatever_the_url() {
    for url in ["https://policy.internal/check", "http://127.0.0.1:9000/"] {
        let message = refusal(&entry(
            "x",
            url,
            &format!("allow_cleartext = true\n{SIGNED}"),
        ));
        assert!(
            message.contains("allow_cleartext can't be set"),
            "{url}: {message}"
        );
    }
}

#[test]
fn hosts_that_only_look_local_count_as_beyond_loopback() {
    for url in [
        "http://localhost.:9000/",
        "http://[::ffff:127.0.0.1]:9000/",
        "http://0.0.0.0:9000/",
        "http://foo.localhost:9000/",
    ] {
        let message = refusal(&entry("x", url, SIGNED));
        assert!(message.contains("must use https"), "{url}: {message}");
    }
}
