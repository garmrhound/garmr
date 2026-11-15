//! `[[providers]]`, and `[upstream]` as the `anthropic` provider.

use std::time::Duration;

use crate::{
    config::{
        Config, ConfigError,
        tests::{TempFile, assert_invalid, config_toml, env_with_secrets},
    },
    money::Micros,
    provider::{StreamUsage, UpstreamAuth, WireFormat},
};

const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";
const OPENAI_KEY: &str = "sk-openai-test";
const FREE_MODEL: &str = "input_usd_per_mtok = \"0\"\noutput_usd_per_mtok = \"0\"\n\
                          context_window = 131072\nmax_output_tokens = 8192\n";

/// The required secrets plus an OpenAI key.
fn env_with_openai_key(name: &str) -> Option<String> {
    match name {
        OPENAI_KEY_ENV => Some(OPENAI_KEY.to_string()),
        other => env_with_secrets(other),
    }
}

/// An `openai_chat` entry, with `extra` lines in its table.
fn provider(slug: &str, base_url: &str, extra: &str) -> String {
    format!(
        "[[providers]]\nslug = \"{slug}\"\nformat = \"openai_chat\"\n\
         base_url = \"{base_url}\"\n{extra}\n"
    )
}

/// An `anthropic` entry, with `extra` lines in its table.
fn anthropic(extra: &str) -> String {
    format!(
        "[[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
         base_url = \"https://proxy.internal/anthropic\"\n{extra}\n"
    )
}

/// A model of the provider above it.
fn model(name: &str, body: &str) -> String {
    format!("[providers.models.\"{name}\"]\n{body}")
}

/// A local Ollama with one free model, plus `extra` in its table.
fn ollama(extra: &str) -> String {
    format!(
        "{}{}",
        provider("ollama", "http://127.0.0.1:11434/v1", extra),
        model("llama3.1:latest", FREE_MODEL)
    )
}

fn bearer(auth: &UpstreamAuth) -> Option<&str> {
    match auth {
        UpstreamAuth::Bearer(key) => Some(key.expose()),
        _ => None,
    }
}

fn x_api_key(auth: &UpstreamAuth) -> Option<&str> {
    match auth {
        UpstreamAuth::XApiKey(key) => Some(key.expose()),
        _ => None,
    }
}

#[test]
fn an_openai_compatible_provider_is_read_with_its_key_models_and_defaults() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        provider(
            "openai",
            "https://api.openai.com/v1",
            "api_key_env = \"OPENAI_API_KEY\""
        ),
        model(
            "gpt-test",
            "input_usd_per_mtok = \"2.50\"\noutput_usd_per_mtok = \"10\"\n\
             context_window = 400000\nmax_output_tokens = 128000\n"
        ),
    ));

    // Act
    let config = Config::parse(&source, env_with_openai_key).unwrap();

    // Assert
    let [openai] = config.providers.as_slice() else {
        panic!("{:?}", config.providers);
    };
    assert_eq!(openai.slug, "openai");
    assert_eq!(openai.upstream.format, WireFormat::OpenAiChat);
    assert_eq!(
        openai.upstream.base_url.as_str(),
        "https://api.openai.com/v1"
    );
    assert_eq!(bearer(&openai.upstream.auth), Some(OPENAI_KEY));
    assert_eq!(openai.upstream.connect_timeout, Duration::from_secs(10));
    assert_eq!(openai.upstream.read_timeout, Duration::from_secs(600));
    assert_eq!(openai.quirks.stream_usage, StreamUsage::Inject);
    assert!(!openai.quirks.ollama_names);
    assert_eq!(openai.catalog, None);
    let gpt = &openai.models["gpt-test"];
    assert_eq!(gpt.input_usd_per_mtok, Micros::new(2_500_000));
    assert_eq!(gpt.output_usd_per_mtok, Micros::new(10_000_000));
    assert_eq!(gpt.context_window, 400_000);
    assert_eq!(gpt.max_output_tokens, 128_000);
    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "https://api.anthropic.com/"
    );
}

#[test]
fn a_self_hosted_provider_may_have_no_key_free_models_and_the_ollama_quirk() {
    // Arrange
    let source = config_toml(&ollama(
        "quirks = [\"ollama\"]\nstream_usage = \"always_sent\"",
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    let ollama = &config.providers[0];
    assert!(matches!(ollama.upstream.auth, UpstreamAuth::None));
    assert!(ollama.quirks.ollama_names);
    assert_eq!(ollama.quirks.stream_usage, StreamUsage::AlwaysSent);
    let llama = &ollama.models["llama3.1:latest"];
    assert_eq!(llama.input_usd_per_mtok, Micros::ZERO);
    assert_eq!(llama.output_usd_per_mtok, Micros::ZERO);
    assert_eq!(llama.context_window, 131_072);
    assert_eq!(llama.max_output_tokens, 8192);
}

#[test]
fn a_providers_key_can_come_from_the_file_its_variable_names() {
    // Arrange
    let file = TempFile::with("openai-key", b"sk-openai-from-file\n");
    let env = |name: &str| match name {
        "OPENAI_API_KEY_FILE" => Some(file.path()),
        other => env_with_secrets(other),
    };
    let source = config_toml(&provider(
        "openai",
        "https://api.openai.com/v1",
        "api_key_env = \"OPENAI_API_KEY\"",
    ));

    // Act
    let config = Config::parse(&source, env).unwrap();

    // Assert
    assert_eq!(
        bearer(&config.providers[0].upstream.auth),
        Some("sk-openai-from-file")
    );
}

#[test]
fn a_providers_missing_key_is_a_load_error_naming_the_variable() {
    // Arrange
    let source = config_toml(&provider(
        "openai",
        "https://api.openai.com/v1",
        "api_key_env = \"OPENAI_API_KEY\"",
    ));

    // Act
    let error = Config::parse(&source, env_with_secrets).unwrap_err();

    // Assert
    assert!(
        matches!(&error, ConfigError::MissingEnv(name) if name == OPENAI_KEY_ENV),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "environment variable OPENAI_API_KEY (or OPENAI_API_KEY_FILE) is missing or empty"
    );
}

#[test]
fn the_upstream_table_is_still_the_anthropic_provider() {
    // Arrange
    let source = config_toml(&format!(
        "[upstream]\nbase_url = \"http://localhost:9999\"\n{}",
        ollama("")
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        config.upstream.as_ref().unwrap().format,
        WireFormat::AnthropicMessages
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "http://localhost:9999/"
    );
    assert_eq!(
        x_api_key(&config.upstream.as_ref().unwrap().auth),
        Some("sk-ant-test")
    );
    assert_eq!(config.providers.len(), 1);
    assert_eq!(config.providers[0].slug, "ollama");
}

#[test]
fn the_upstream_table_keeps_allowing_cleartext_beyond_loopback() {
    // Arrange: as before milestone 4, `main` warns but starts.
    let source = config_toml("[upstream]\nbase_url = \"http://10.0.0.5:8080\"\n");

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "http://10.0.0.5:8080/"
    );
}

#[test]
fn an_anthropic_providers_entry_configures_the_anthropic_provider() {
    // Arrange
    let source = config_toml(&anthropic(
        "connect_timeout_secs = 3\nread_timeout_secs = 30\ncatalog = \"anthropic\"\n\
         stream_usage = \"always_sent\"",
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        config.upstream.as_ref().unwrap().format,
        WireFormat::AnthropicMessages
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "https://proxy.internal/anthropic"
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().connect_timeout,
        Duration::from_secs(3)
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().read_timeout,
        Duration::from_secs(30)
    );
    assert_eq!(
        x_api_key(&config.upstream.as_ref().unwrap().auth),
        Some("sk-ant-test")
    );
    assert!(config.providers.is_empty());
}

#[test]
fn an_upstream_table_is_deprecated_even_when_empty() {
    for table in [
        "[upstream]\n",
        "[upstream]\nbase_url = \"http://localhost:9999\"\n",
    ] {
        // Arrange
        let source = config_toml(table);

        // Act
        let config = Config::parse(&source, env_with_secrets).unwrap();

        // Assert
        let [notice] = config.deprecations.as_slice() else {
            panic!("{table}: {:?}", config.deprecations);
        };
        assert_eq!(notice.rename(), crate::alias::UPSTREAM_TABLE);
        assert!(config.upstream.is_some(), "{table}");
    }
}

#[test]
fn an_anthropic_entry_and_the_key_alone_are_not_deprecated() {
    // Arrange
    let entry = config_toml(&anthropic(""));
    let key_alone = config_toml("");

    // Act
    let entry = Config::parse(&entry, env_with_secrets).unwrap();
    let key_alone = Config::parse(&key_alone, env_with_secrets).unwrap();
    let no_file = Config::load_from(None, env_with_secrets).unwrap();

    // Assert
    for config in [&entry, &key_alone, &no_file] {
        assert!(config.upstream.is_some());
        assert!(config.deprecations.is_empty(), "{:?}", config.deprecations);
    }
}

#[test]
fn the_anthropic_providers_key_can_come_from_another_variable() {
    // Arrange: ANTHROPIC_API_KEY is not set at all.
    let env = |name: &str| match name {
        "ANTHROPIC_PROD_KEY" => Some("sk-ant-prod".to_string()),
        crate::config::ANTHROPIC_API_KEY_ENV => None,
        other => env_with_secrets(other),
    };
    let source = config_toml(&anthropic("api_key_env = \"ANTHROPIC_PROD_KEY\""));

    // Act
    let config = Config::parse(&source, env).unwrap();

    // Assert
    assert_eq!(
        x_api_key(&config.upstream.as_ref().unwrap().auth),
        Some("sk-ant-prod")
    );
}

#[test]
fn the_anthropic_provider_cannot_be_set_twice() {
    // Arrange
    let both = config_toml(&format!("[upstream]\n{}", anthropic("")));
    let twice = config_toml(&format!("{}{}", anthropic(""), anthropic("")));

    // Act
    let both = assert_invalid(&both);
    let twice = assert_invalid(&twice);

    // Assert
    assert_eq!(
        both,
        "invalid config: providers[0] (anthropic): the anthropic provider is also set by \
         [upstream] (deprecated); keep the [[providers]] entry"
    );
    assert_eq!(
        twice,
        "invalid config: providers[1] (anthropic): the slug is already used"
    );
}

#[test]
fn a_provider_slug_can_be_used_only_once() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        provider("ollama", "http://127.0.0.1:1/v1", ""),
        provider("ollama", "http://127.0.0.1:2/v1", "")
    ));

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: providers[1] (ollama): the slug is already used"
    );
}

#[test]
fn a_model_may_belong_to_only_one_provider_per_wire_format() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}{}",
        ollama(""),
        provider("vllm", "http://127.0.0.1:8000/v1", ""),
        model("llama3.1:latest", FREE_MODEL),
    ));

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: providers[1] (vllm): model \"llama3.1:latest\" already belongs to \
         ollama; a model may belong to only one provider per wire format"
    );
}

#[test]
fn a_bad_provider_slug_is_refused_without_echoing_it() {
    for slug in [
        "OpenAI",
        "sk-pasted-secret-0123456789abcdefghijkl",
        "9lives",
        "",
    ] {
        // Arrange
        let source = config_toml(&provider(slug, "http://127.0.0.1:1/v1", ""));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            "invalid config: providers[0]: slug must be a lowercase letter, then lowercase \
             letters, digits, _ or -, up to 32 characters",
            "{slug}"
        );
    }
}

#[test]
fn cleartext_beyond_loopback_is_refused_unless_explicitly_allowed() {
    // Arrange
    let remote = provider("vllm", "http://10.0.0.5:8000/v1", "");
    let allowed = provider("vllm", "http://10.0.0.5:8000/v1", "allow_cleartext = true");
    let anthropic_remote = "[[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
                            base_url = \"http://proxy.internal\"\n";

    // Act
    let refused = assert_invalid(&config_toml(&remote));
    let anthropic_refused = assert_invalid(&config_toml(anthropic_remote));

    // Assert
    assert_eq!(
        refused,
        "invalid config: providers[0] (vllm): base_url uses plain http beyond loopback; use \
         https, or set allow_cleartext = true on a private network"
    );
    assert!(
        anthropic_refused.contains("plain http"),
        "{anthropic_refused}"
    );
    for ok in [
        allowed,
        provider("ollama", "http://localhost:11434/v1", ""),
        provider("ollama", "http://[::1]:11434/v1", ""),
        provider("vllm", "https://vllm.internal/v1", ""),
    ] {
        assert!(
            Config::parse(&config_toml(&ok), env_with_secrets).is_ok(),
            "{ok}"
        );
    }
}

#[test]
fn unknown_or_missing_provider_settings_are_refused() {
    let cases = [
        provider("ollama", "http://127.0.0.1:1/v1", "base_ur = \"x\""),
        provider("ollama", "http://127.0.0.1:1/v1", "quirks = [\"groq\"]"),
        provider(
            "ollama",
            "http://127.0.0.1:1/v1",
            "stream_usage = \"sometimes\"",
        ),
        "[[providers]]\nslug = \"gemini\"\nformat = \"gemini\"\nbase_url = \"https://x\"\n".into(),
        "[[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n".into(),
        format!(
            "{}{}",
            provider("ollama", "http://127.0.0.1:1/v1", ""),
            model(
                "m",
                &format!("{FREE_MODEL}cache_read_usd_per_mtok = \"1\"\n")
            )
        ),
        format!(
            "{}{}",
            provider("ollama", "http://127.0.0.1:1/v1", ""),
            model("m", "input_usd_per_mtok = \"0\"\n")
        ),
        format!(
            "{}{}",
            provider("ollama", "http://127.0.0.1:1/v1", ""),
            model("m", &FREE_MODEL.replace("\"0\"", "0"))
        ),
    ];
    for case in cases {
        // Act
        let result = Config::parse(&config_toml(&case), env_with_secrets);

        // Assert
        assert!(
            matches!(result, Err(ConfigError::Parse { .. })),
            "{case}: {result:?}"
        );
    }
}

#[test]
fn a_providers_slug_and_format_must_agree() {
    // Arrange
    let openai_anthropic = "[[providers]]\nslug = \"anthropic\"\nformat = \"openai_chat\"\n\
                            base_url = \"https://api.anthropic.com\"\n";
    let messages_elsewhere = "[[providers]]\nslug = \"claude-proxy\"\n\
                              format = \"anthropic_messages\"\nbase_url = \"https://x\"\n";

    // Act
    let openai_anthropic = assert_invalid(&config_toml(openai_anthropic));
    let messages_elsewhere = assert_invalid(&config_toml(messages_elsewhere));

    // Assert
    assert_eq!(
        openai_anthropic,
        "invalid config: providers[0] (anthropic): the anthropic provider's format is \
         anthropic_messages"
    );
    assert_eq!(
        messages_elsewhere,
        "invalid config: providers[0] (claude-proxy): only the anthropic provider uses \
         anthropic_messages"
    );
}

#[test]
fn the_anthropic_provider_has_its_catalog_models_and_no_openai_settings() {
    let cases = [
        (
            "quirks = [\"ollama\"]",
            "the ollama quirk is for openai_chat",
        ),
        (
            "stream_usage = \"inject\"",
            "stream_usage = \"inject\" is for openai_chat",
        ),
        (
            "[providers.models.\"claude-x\"]\ninput_usd_per_mtok = \"1\"\n\
             output_usd_per_mtok = \"1\"\ncontext_window = 10\nmax_output_tokens = 1",
            "the anthropic provider's models and prices come from its catalog",
        ),
        (
            "catalog = \"nonexistent\"",
            "catalog is not a built-in catalog for anthropic_messages",
        ),
        (
            "api_key_env = \"DATABASE_URL\"",
            "api_key_env names one of Garmr's own secrets",
        ),
    ];
    for (extra, problem) in cases {
        // Act
        let message = assert_invalid(&config_toml(&anthropic(extra)));

        // Assert
        assert_eq!(
            message,
            format!("invalid config: providers[0] (anthropic): {problem}"),
            "{extra}"
        );
    }
}

#[test]
fn a_catalog_must_be_built_in_for_the_providers_format() {
    for catalog in ["anthropic", "nonexistent"] {
        // Arrange
        let source = config_toml(&provider(
            "vllm",
            "https://vllm.internal/v1",
            &format!("catalog = \"{catalog}\""),
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            "invalid config: providers[0] (vllm): catalog is not a built-in catalog for \
             openai_chat",
            "{catalog}"
        );
    }
}

#[test]
fn model_prices_are_exact_and_a_bad_one_names_the_field_not_the_value() {
    let cases = [
        ("1.2345678", "amount has more than 6 decimal places"),
        (
            "-1",
            "amount must be digits with an optional decimal point, such as 12.50",
        ),
        (
            "1e3",
            "amount must be digits with an optional decimal point, such as 12.50",
        ),
    ];
    for (price, problem) in cases {
        // Arrange
        let body = FREE_MODEL.replace(
            "output_usd_per_mtok = \"0\"",
            &format!("output_usd_per_mtok = \"{price}\""),
        );
        let source = config_toml(&format!(
            "{}{}",
            provider("ollama", "http://127.0.0.1:1/v1", ""),
            model("m", &body)
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            format!(
                "invalid config: providers[0] (ollama): model \"m\": output_usd_per_mtok: \
                 {problem}"
            )
        );
        assert!(!message.contains(price), "{message}");
    }
}

#[test]
fn model_limits_must_be_above_zero_with_output_within_the_context_window() {
    for (context_window, max_output) in [(0, 0), (100, 0), (100, 101)] {
        // Arrange
        let body = format!(
            "input_usd_per_mtok = \"1\"\noutput_usd_per_mtok = \"1\"\n\
             context_window = {context_window}\nmax_output_tokens = {max_output}\n"
        );
        let source = config_toml(&format!(
            "{}{}",
            provider("ollama", "http://127.0.0.1:1/v1", ""),
            model("m", &body)
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            "invalid config: providers[0] (ollama): model \"m\": limits must be above 0, with \
             max_output_tokens within the context window"
        );
    }
}

#[test]
fn a_configured_model_name_must_be_a_model_label_and_is_not_echoed_otherwise() {
    let long = "m".repeat(129);
    for name in ["two words", "invalid", "é", long.as_str()] {
        // Arrange
        let source = config_toml(&format!(
            "{}{}",
            provider("ollama", "http://127.0.0.1:1/v1", ""),
            model(name, FREE_MODEL)
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            "invalid config: providers[0] (ollama): a model name must be 1 to 128 of A-Z a-z \
             0-9 . _ : @ / -, and not \"invalid\"",
            "{name}"
        );
    }
}

/// `secret()` reads `<NAME>_FILE` itself; naming it would send the path.
const FILE_FORM: &str =
    "api_key_env must name the variable itself, not its _FILE form: Garmr reads <NAME>_FILE";

#[test]
fn api_key_env_must_be_a_variable_name_that_is_not_one_of_garmrs_own_secrets() {
    let cases = [
        (
            "sk-pasted-Secret",
            "api_key_env must be an environment variable name (A-Z, 0-9 and _, up to 128 characters)",
        ),
        (
            "",
            "api_key_env must be an environment variable name (A-Z, 0-9 and _, up to 128 characters)",
        ),
        (
            "DATABASE_URL",
            "api_key_env names one of Garmr's own secrets",
        ),
        (
            "GARMR_ADMIN_TOKEN",
            "api_key_env names one of Garmr's own secrets",
        ),
        (
            "GARMR_METRICS_TOKEN",
            "api_key_env names one of Garmr's own secrets",
        ),
        (
            "ANTHROPIC_API_KEY",
            "api_key_env names one of Garmr's own secrets",
        ),
        (
            "GARMR_OPENAI_KEY",
            "api_key_env names one of Garmr's own secrets",
        ),
        ("DATABASE_URL_FILE", FILE_FORM),
        ("GARMR_ADMIN_TOKEN_FILE", FILE_FORM),
        ("GARMR_METRICS_TOKEN_FILE", FILE_FORM),
        ("ANTHROPIC_API_KEY_FILE", FILE_FORM),
        ("OPENAI_API_KEY_FILE", FILE_FORM),
    ];
    for (name, problem) in cases {
        // Arrange
        let source = config_toml(&provider(
            "openai",
            "https://api.openai.com/v1",
            &format!("api_key_env = \"{name}\""),
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            format!("invalid config: providers[0] (openai): {problem}"),
            "{name}"
        );
        assert!(
            name.is_empty() || !message.contains("sk-pasted"),
            "{message}"
        );
    }
}

#[test]
fn a_providers_base_url_is_checked_without_echoing_it() {
    let cases = [
        (
            "ftp://user:hunter2@example.com/v1",
            "base_url must use http or https",
        ),
        ("hunter2 is not a url", "base_url is not a valid URL"),
        (
            "https://example.com/v1?key=hunter2",
            "base_url cannot carry a query or fragment",
        ),
        (
            "https://example.com/v1#hunter2",
            "base_url cannot carry a query or fragment",
        ),
    ];
    for (base_url, problem) in cases {
        // Arrange
        let source = config_toml(&provider("vllm", base_url, ""));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert!(
            message.starts_with(&format!("invalid config: providers[0] (vllm): {problem}")),
            "{message}"
        );
        assert!(!message.contains("hunter2"), "{message}");
    }
}

#[test]
fn provider_timeouts_are_checked_as_upstream_ones_are() {
    // Arrange
    let set = provider(
        "ollama",
        "http://127.0.0.1:1/v1",
        "connect_timeout_secs = 2\nread_timeout_secs = 5",
    );
    let cases = [
        (
            "connect_timeout_secs = 0",
            "timeouts must be greater than 0",
        ),
        ("read_timeout_secs = 0", "timeouts must be greater than 0"),
        (
            "connect_timeout_secs = 30\nread_timeout_secs = 5",
            "connect_timeout_secs must not exceed read_timeout_secs",
        ),
    ];

    // Act
    let config = Config::parse(&config_toml(&set), env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        config.providers[0].upstream.connect_timeout,
        Duration::from_secs(2)
    );
    assert_eq!(
        config.providers[0].upstream.read_timeout,
        Duration::from_secs(5)
    );
    for (extra, problem) in cases {
        let message = assert_invalid(&config_toml(&provider(
            "ollama",
            "http://127.0.0.1:1/v1",
            extra,
        )));
        assert_eq!(
            message,
            format!("invalid config: providers[0] (ollama): {problem}"),
            "{extra}"
        );
    }
}

#[test]
fn provider_keys_are_redacted_from_debug_output() {
    // Arrange
    let source = config_toml(&provider(
        "openai",
        "https://api.openai.com/v1",
        "api_key_env = \"OPENAI_API_KEY\"",
    ));

    // Act
    let config = Config::parse(&source, env_with_openai_key).unwrap();

    // Assert
    let debug = format!("{config:?}");
    assert!(!debug.contains(OPENAI_KEY), "{debug}");
    assert!(debug.contains("Bearer(Secret(***))"), "{debug}");
}

#[test]
fn the_anthropic_entry_may_not_name_a_file_form_or_a_garmr_variable() {
    for (name, problem) in [
        ("ANTHROPIC_API_KEY_FILE", FILE_FORM),
        (
            "GARMR_ANTHROPIC_KEY",
            "api_key_env names one of Garmr's own secrets",
        ),
    ] {
        // Act
        let message = assert_invalid(&config_toml(&anthropic(&format!(
            "api_key_env = \"{name}\""
        ))));

        // Assert
        assert_eq!(
            message,
            format!("invalid config: providers[0] (anthropic): {problem}"),
            "{name}"
        );
    }
}

#[test]
fn two_providers_may_not_share_a_key_variable() {
    // Arrange
    let shared = |slug: &str| {
        provider(
            slug,
            "https://api.example.com/v1",
            "api_key_env = \"SHARED_KEY\"",
        )
    };
    let anthropic_too = anthropic("api_key_env = \"SHARED_KEY\"");
    let cases = [
        (
            format!("{}{}", shared("openai"), shared("vllm")),
            "providers[1] (vllm): api_key_env is already used by providers[0] (openai)",
        ),
        (
            format!("{anthropic_too}{}", shared("vllm")),
            "providers[1] (vllm): api_key_env is already used by providers[0] (anthropic)",
        ),
        (
            format!("{}{anthropic_too}", shared("vllm")),
            "providers[1] (anthropic): api_key_env is already used by providers[0] (vllm)",
        ),
    ];
    // The shared variable is set: the danger is one key reaching two hosts.
    let env = |name: &str| match name {
        "SHARED_KEY" => Some("sk-shared".to_string()),
        other => env_with_secrets(other),
    };
    for (source, problem) in cases {
        // Act
        let error = Config::parse(&config_toml(&source), env).unwrap_err();

        // Assert
        assert_eq!(
            error.to_string(),
            format!("invalid config: {problem}; give each provider its own key")
        );
    }
}

#[test]
fn a_providers_base_url_may_not_carry_credentials_but_upstream_still_may() {
    // Arrange
    let provider_creds = provider("vllm", "https://user:hunter2@vllm.internal/v1", "");
    let anthropic_creds = "[[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
                           base_url = \"https://user@proxy.internal\"\n";
    let upstream_creds = "[upstream]\nbase_url = \"https://user:hunter2@proxy.internal\"\n";

    // Act
    let refused = assert_invalid(&config_toml(&provider_creds));
    let anthropic_refused = assert_invalid(&config_toml(anthropic_creds));
    let upstream = Config::parse(&config_toml(upstream_creds), env_with_secrets);

    // Assert
    assert_eq!(
        refused,
        "invalid config: providers[0] (vllm): base_url cannot carry a user name or password; \
         put the key in api_key_env"
    );
    assert!(!refused.contains("hunter2"), "{refused}");
    assert!(
        anthropic_refused.contains("cannot carry a user name"),
        "{anthropic_refused}"
    );
    assert!(upstream.is_ok(), "{upstream:?}");
}

#[test]
fn base_url_credentials_are_redacted_from_debug_output() {
    // Arrange
    let source = config_toml(&format!(
        "[upstream]\nbase_url = \"https://alice:hunter2@proxy.internal/anthropic\"\n{}",
        ollama("")
    ));
    let mut config = Config::parse(&source, env_with_secrets).unwrap();
    // A hand-built provider config can carry them too.
    config.providers[0].upstream.base_url =
        url::Url::parse("http://bob:swordfish@127.0.0.1/v1").unwrap();

    // Act
    let debug = format!("{config:?}");

    // Assert
    for leaked in ["alice", "hunter2", "bob", "swordfish"] {
        assert!(!debug.contains(leaked), "{leaked}: {debug}");
    }
    assert!(debug.contains("proxy.internal/anthropic"), "{debug}");
}

#[test]
fn an_anthropic_entry_may_allow_cleartext_beyond_loopback() {
    // Arrange
    let source = config_toml(
        "[[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
         base_url = \"http://proxy.internal\"\nallow_cleartext = true\n",
    );

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "http://proxy.internal/"
    );
    assert!(crate::provider::is_cleartext_remote(
        &config.upstream.as_ref().unwrap().base_url
    ));
}

#[test]
fn an_openai_provider_may_use_the_built_in_openai_catalog() {
    // Arrange
    let source = config_toml(&provider(
        "openai",
        "https://api.openai.com/v1",
        "api_key_env = \"OPENAI_API_KEY\"\ncatalog = \"openai\"",
    ));

    // Act
    let config = Config::parse(&source, env_with_openai_key).unwrap();

    // Assert
    let openai = &config.providers[0];
    assert_eq!(openai.catalog.as_deref(), Some("openai"));
    assert!(openai.models.is_empty());
    assert_eq!(openai.default_model, None);
}

#[test]
fn a_provider_with_a_catalog_takes_no_models_or_default_model() {
    let default = "default_model = { input_usd_per_mtok = \"1\", output_usd_per_mtok = \"1\", \
                   context_window = 1000, max_output_tokens = 100 }";
    for extra in [
        format!("catalog = \"openai\"\n{default}"),
        format!("catalog = \"openai\"\n{}", model("my-model", FREE_MODEL)),
    ] {
        // Arrange
        let source = config_toml(&provider("openai", "https://api.openai.com/v1", &extra));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            "invalid config: providers[0] (openai): a provider with a catalog takes its models \
             and prices from it; drop models and default_model"
        );
    }
}

#[test]
fn the_ollama_quirk_is_refused_on_a_catalog_provider() {
    // Arrange: a catalog provider's body is never capped by Garmr.
    let source = config_toml(&provider(
        "openai",
        "https://api.openai.com/v1",
        "api_key_env = \"OPENAI_API_KEY\"\ncatalog = \"openai\"\nquirks = [\"ollama\"]",
    ));

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: providers[0] (openai): the ollama quirk is for a provider priced in \
         its config, not a catalog"
    );
}

#[test]
fn a_default_model_prices_every_model_and_may_be_free() {
    // Arrange
    let source = config_toml(&provider(
        "vllm",
        "http://127.0.0.1:8000/v1",
        "default_model = { input_usd_per_mtok = \"0\", output_usd_per_mtok = \"0.25\", \
         context_window = 32768, max_output_tokens = 4096 }",
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    let default = config.providers[0].default_model.unwrap();
    assert_eq!(default.input_usd_per_mtok, Micros::ZERO);
    assert_eq!(default.output_usd_per_mtok, Micros::new(250_000));
    assert_eq!(default.context_window, 32_768);
    assert_eq!(default.max_output_tokens, 4_096);
}

#[test]
fn a_bad_default_model_is_refused_naming_it() {
    let cases = [
        (
            "input_usd_per_mtok = \"0\", output_usd_per_mtok = \"0\", context_window = 10, \
             max_output_tokens = 11",
            "default_model: limits must be above 0, with max_output_tokens within the context \
             window",
        ),
        (
            "input_usd_per_mtok = \"1000.01\", output_usd_per_mtok = \"0\", \
             context_window = 10, max_output_tokens = 1",
            "default_model: rates must be at most $1,000 per million tokens",
        ),
    ];
    for (body, problem) in cases {
        // Arrange
        let source = config_toml(&provider(
            "vllm",
            "http://127.0.0.1:8000/v1",
            &format!("default_model = {{ {body} }}"),
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            format!("invalid config: providers[0] (vllm): {problem}")
        );
    }
}

#[test]
fn a_configured_rate_above_a_thousand_dollars_is_refused() {
    // Arrange
    let body = FREE_MODEL.replace(
        "output_usd_per_mtok = \"0\"",
        "output_usd_per_mtok = \"1000.000001\"",
    );
    let source = config_toml(&format!(
        "{}{}",
        provider("ollama", "http://127.0.0.1:1/v1", ""),
        model("m", &body)
    ));

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: providers[0] (ollama): model \"m\": rates must be at most $1,000 per \
         million tokens"
    );
}

#[test]
fn catalog_models_count_toward_one_provider_per_model_per_format() {
    let openai = |slug: &str, key: &str| {
        provider(
            slug,
            "https://api.openai.com/v1",
            &format!("api_key_env = \"{key}\"\ncatalog = \"openai\""),
        )
    };
    let cases = [
        // Two providers on the same catalog.
        (
            format!(
                "{}{}",
                openai("openai", "OPENAI_API_KEY"),
                openai("openai-eu", "OPENAI_EU_KEY")
            ),
            "providers[1] (openai-eu): model \"gpt-6-astra\" already belongs to openai",
        ),
        // A configured model that a catalog lists.
        (
            format!(
                "{}{}{}",
                provider("vllm", "http://127.0.0.1:8000/v1", ""),
                model("gpt-6-luna", FREE_MODEL),
                openai("openai", "OPENAI_API_KEY"),
            ),
            "providers[1] (openai): model \"gpt-6-luna\" already belongs to vllm",
        ),
    ];
    for (entries, problem) in cases {
        // Arrange
        let source = config_toml(&entries);

        // Act
        let error = Config::parse(&source, |name| match name {
            "OPENAI_EU_KEY" => Some("sk-eu".to_owned()),
            other => env_with_openai_key(other),
        })
        .err()
        .unwrap();

        // Assert
        assert_eq!(
            error.to_string(),
            format!(
                "invalid config: {problem}; a model may belong to only one provider per wire \
                 format"
            )
        );
    }
}

#[test]
fn the_metrics_sentinels_are_not_provider_slugs() {
    for (index, slug) in ["other", "none"].into_iter().enumerate() {
        // Arrange
        let source = config_toml(&provider(slug, "http://127.0.0.1:1/v1", ""));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            format!(
                "invalid config: providers[0] ({slug}): the slug is reserved: the metrics use \
                 `other` and `none` as provider labels"
            ),
            "case {index}"
        );
    }
}
