//! `[[mcp_servers]]` configuration parsing and validation.

use std::{collections::BTreeMap, time::Duration};

use url::Url;

use crate::{
    config::{
        Config, ConfigError, McpServerConfig, Secret,
        tests::{TempFile, assert_invalid, config_toml, env_with_secrets},
    },
    money::Micros,
};

const SEARCH_TOKEN_ENV: &str = "SEARCH_MCP_TOKEN";
const SEARCH_TOKEN: &str = "mcp-secret-search-token";
const FILES_TOKEN_ENV: &str = "FILES_MCP_TOKEN";
const FILES_TOKEN: &str = "mcp-secret-files-token";

fn env_with_mcp_tokens(name: &str) -> Option<String> {
    match name {
        SEARCH_TOKEN_ENV => Some(SEARCH_TOKEN.to_string()),
        FILES_TOKEN_ENV => Some(FILES_TOKEN.to_string()),
        other => env_with_secrets(other),
    }
}

fn server(slug: &str, base_url: &str, extra: &str) -> String {
    format!("[[mcp_servers]]\nslug = \"{slug}\"\nbase_url = \"{base_url}\"\n{extra}\n")
}

#[test]
fn a_declared_mcp_server_is_read_with_its_credential_and_defaults() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        server(
            "search",
            "https://mcp.example.internal/search",
            "credential_env = \"SEARCH_MCP_TOKEN\"",
        ),
        server(
            "files",
            "http://127.0.0.1:9001/mcp",
            "trusted = true\nconnect_timeout_secs = 5\nread_timeout_secs = 30",
        ),
    ));

    // Act
    let config = Config::parse(&source, env_with_mcp_tokens).unwrap();

    // Assert
    let [search, files] = config.mcp_servers.as_slice() else {
        panic!("{:?}", config.mcp_servers);
    };
    assert_eq!(search.slug, "search");
    assert_eq!(
        search.base_url.as_str(),
        "https://mcp.example.internal/search"
    );
    assert_eq!(
        search.credential.as_ref().map(Secret::expose),
        Some(SEARCH_TOKEN)
    );
    assert!(!search.trusted);
    assert_eq!(search.connect_timeout, Duration::from_secs(10));
    assert_eq!(search.read_timeout, Duration::from_secs(600));

    assert_eq!(files.slug, "files");
    assert_eq!(files.base_url.as_str(), "http://127.0.0.1:9001/mcp");
    assert!(files.credential.is_none());
    assert!(files.trusted);
    assert_eq!(files.connect_timeout, Duration::from_secs(5));
    assert_eq!(files.read_timeout, Duration::from_secs(30));
}

#[test]
fn a_server_credential_can_come_from_a_file_variable() {
    // Arrange
    let file = TempFile::with("mcp-token", b"  file-mcp-token-secret\n");
    let source = config_toml(&server(
        "search",
        "https://mcp.example.internal/search",
        "credential_env = \"SEARCH_MCP_TOKEN\"",
    ));
    let env = |name: &str| match name {
        "SEARCH_MCP_TOKEN_FILE" => Some(file.path()),
        other => env_with_secrets(other),
    };

    // Act
    let config = Config::parse(&source, env).unwrap();

    // Assert
    assert_eq!(
        config.mcp_servers[0]
            .credential
            .as_ref()
            .map(Secret::expose),
        Some("file-mcp-token-secret")
    );
}

#[test]
fn an_unknown_field_in_mcp_servers_is_refused_without_echoing_its_value() {
    // Arrange
    let source = config_toml(&server(
        "search",
        "https://mcp.example.internal/search",
        "api_token = \"super-secret-pasted-token\"",
    ));

    // Act
    let result = Config::parse(&source, env_with_secrets);

    // Assert
    let Err(error @ ConfigError::Parse { .. }) = result else {
        panic!("expected Parse, got {result:?}");
    };
    let text = error.to_string();
    assert!(!text.contains("super-secret-pasted-token"), "{text}");
}

#[test]
fn invalid_mcp_server_slugs_are_refused_without_echoing_the_slug() {
    let long = "a".repeat(33);
    for bad in ["", "Search", "9lives", "a b", "bad/slug", long.as_str()] {
        // Arrange
        let source = config_toml(&server(bad, "https://mcp.example.internal/mcp", ""));

        // Act
        let error = assert_invalid(&source);

        // Assert
        assert!(error.contains("mcp_servers[0]: slug must be"), "{error}");
        if !bad.is_empty() {
            assert!(!error.contains(bad), "echoed bad slug {bad}: {error}");
        }
    }
}

#[test]
fn reserved_metric_slugs_are_refused_for_mcp_servers() {
    for reserved in ["other", "none"] {
        // Arrange
        let source = config_toml(&server(reserved, "https://mcp.example.internal/mcp", ""));

        // Act
        let error = assert_invalid(&source);

        // Assert
        assert!(error.contains("reserved"), "{reserved}: {error}");
    }
}

#[test]
fn duplicate_mcp_server_slugs_are_refused() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        server("search", "https://one.internal/mcp", ""),
        server("search", "https://two.internal/mcp", ""),
    ));

    // Act
    let error = assert_invalid(&source);

    // Assert
    assert!(
        error.contains("mcp_servers[1] (search): the slug is already used"),
        "{error}"
    );
}

#[test]
fn an_mcp_server_slug_cannot_collide_with_a_configured_provider_slug() {
    // Arrange: anthropic is configured via ANTHROPIC_API_KEY in env_with_secrets,
    // and openai is configured via [[providers]].
    let collides_anthropic =
        config_toml(&server("anthropic", "https://mcp.example.internal/mcp", ""));
    let collides_provider = config_toml(&format!(
        "[[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\n\
         {}",
        server("openai", "https://mcp.example.internal/mcp", ""),
    ));

    // Act
    let err_anthropic = assert_invalid(&collides_anthropic);
    let err_provider = assert_invalid(&collides_provider);

    // Assert
    assert!(
        err_anthropic.contains("already used by a provider"),
        "{err_anthropic}"
    );
    assert!(
        err_provider.contains("already used by a provider"),
        "{err_provider}"
    );
}

#[test]
fn base_url_refuses_bad_schemes_userinfo_queries_and_fragments_without_echoing_the_url() {
    let cases = [
        ("not a url", "not-a-url"),
        ("stdio://local/mcp", "stdio://local/mcp"),
        ("ftp://mcp.internal/mcp", "ftp://mcp.internal/mcp"),
        (
            "https://secret-user:secret-pass@mcp.internal/mcp",
            "secret-pass",
        ),
        (
            "https://mcp.internal/mcp?token=query-secret",
            "query-secret",
        ),
        ("https://mcp.internal/mcp#frag-secret", "frag-secret"),
    ];

    for (raw_url, secret_fragment) in cases {
        // Arrange
        let source = config_toml(&server("search", raw_url, ""));

        // Act
        let error = assert_invalid(&source);

        // Assert
        assert!(error.contains("base_url"), "{raw_url}: {error}");
        assert!(
            !error.contains(secret_fragment),
            "echoed {secret_fragment}: {error}"
        );
        assert!(!error.contains("mcp.internal"), "echoed host: {error}");
    }
}

#[test]
fn plain_http_beyond_loopback_requires_allow_cleartext() {
    // Arrange
    let refused = config_toml(&server("search", "http://mcp.internal:8080/mcp", ""));
    let allowed = config_toml(&server(
        "search",
        "http://mcp.internal:8080/mcp",
        "allow_cleartext = true",
    ));
    let loopback = config_toml(&server("search", "http://localhost:8080/mcp", ""));

    // Act
    let error = assert_invalid(&refused);
    let allowed_cfg = Config::parse(&allowed, env_with_secrets).unwrap();
    let loopback_cfg = Config::parse(&loopback, env_with_secrets).unwrap();

    // Assert
    assert!(error.contains("allow_cleartext"), "{error}");
    assert!(!error.contains("mcp.internal"), "{error}");
    assert!(allowed_cfg.mcp_servers[0].is_cleartext_remote());
    assert!(!loopback_cfg.mcp_servers[0].is_cleartext_remote());
}

#[test]
fn credential_env_follows_provider_secret_variable_rules() {
    // Arrange + Act + Assert: lowercase / token-shaped value is never echoed.
    let pasted = config_toml(&server(
        "search",
        "https://mcp.internal/mcp",
        "credential_env = \"sk-pasted-secret-token\"",
    ));
    let error = assert_invalid(&pasted);
    assert!(
        error.contains("credential_env must be an environment variable"),
        "{error}"
    );
    assert!(!error.contains("sk-pasted-secret-token"), "{error}");

    // _FILE suffix is refused.
    let file_suffix = config_toml(&server(
        "search",
        "https://mcp.internal/mcp",
        "credential_env = \"SEARCH_MCP_TOKEN_FILE\"",
    ));
    let error = assert_invalid(&file_suffix);
    assert!(error.contains("_FILE"), "{error}");

    // Garmr's own secrets and GARMR_* prefix are refused.
    for forbidden in [
        "ANTHROPIC_API_KEY",
        "DATABASE_URL",
        "GARMR_ADMIN_TOKEN",
        "GARMR_METRICS_TOKEN",
        "GARMR_CUSTOM_SECRET",
    ] {
        let source = config_toml(&server(
            "search",
            "https://mcp.internal/mcp",
            &format!("credential_env = \"{forbidden}\""),
        ));
        let error = assert_invalid(&source);
        assert!(
            error.contains("Garmr's own secrets"),
            "{forbidden}: {error}"
        );
    }

    // Missing env variable returns MissingEnv.
    let missing = config_toml(&server(
        "search",
        "https://mcp.internal/mcp",
        "credential_env = \"UNSET_MCP_TOKEN\"",
    ));
    assert!(matches!(
        Config::parse(&missing, env_with_secrets),
        Err(ConfigError::MissingEnv(name)) if name == "UNSET_MCP_TOKEN"
    ));
}

#[test]
fn credential_env_cannot_be_shared_between_servers_or_with_a_provider() {
    // Arrange: two MCP servers sharing a credential env var.
    let two_servers = config_toml(&format!(
        "{}{}",
        server(
            "search",
            "https://one.internal/mcp",
            "credential_env = \"SEARCH_MCP_TOKEN\"",
        ),
        server(
            "files",
            "https://two.internal/mcp",
            "credential_env = \"SEARCH_MCP_TOKEN\"",
        ),
    ));
    // Arrange: an MCP server reusing a provider's api_key_env.
    let with_provider = config_toml(&format!(
        "[[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\n\
         {}",
        server(
            "search",
            "https://one.internal/mcp",
            "credential_env = \"OPENAI_API_KEY\"",
        ),
    ));

    // Act
    let err_servers = Config::parse(&two_servers, env_with_mcp_tokens)
        .unwrap_err()
        .to_string();
    let err_provider = Config::parse(&with_provider, |name| match name {
        "OPENAI_API_KEY" => Some("sk-openai-test".to_string()),
        other => env_with_secrets(other),
    })
    .unwrap_err()
    .to_string();

    // Assert
    assert!(
        err_servers.contains("already used by mcp_servers[0] (search)"),
        "{err_servers}"
    );
    assert!(!err_servers.contains(SEARCH_TOKEN_ENV), "{err_servers}");
    assert!(
        err_provider.contains("already used by providers[0] (openai)"),
        "{err_provider}"
    );
    assert!(!err_provider.contains("OPENAI_API_KEY"), "{err_provider}");
}

#[test]
fn server_default_and_per_tool_prices_parse_as_exact_micros_and_resolve_by_tool() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}{}{}",
        server("unpriced", "https://unpriced.internal/mcp", ""),
        server(
            "flat",
            "https://flat.internal/mcp",
            "price_per_call = \"0.01\"",
        ),
        server(
            "per_tool",
            "https://per-tool.internal/mcp",
            "[mcp_servers.prices]\nweb = \"0.000001\"\nmax = \"1000.000000\"",
        ),
        server(
            "combined",
            "https://combined.internal/mcp",
            "price_per_call = \"0.01\"\n[mcp_servers.prices]\nweb = \"0.025\"\nfree = \"0\"",
        ),
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    let [unpriced, flat, per_tool, combined] = config.mcp_servers.as_slice() else {
        panic!("{:?}", config.mcp_servers);
    };

    assert_eq!(unpriced.price_per_call, None);
    assert!(unpriced.prices.is_empty());
    assert_eq!(unpriced.price_for_tool("anything"), None);

    assert_eq!(flat.price_per_call, Some(Micros::new(10_000)));
    assert!(flat.prices.is_empty());
    assert_eq!(flat.price_for_tool("anything"), Some(Micros::new(10_000)));

    assert_eq!(per_tool.price_per_call, None);
    assert_eq!(per_tool.price_for_tool("web"), Some(Micros::new(1)));
    assert_eq!(
        per_tool.price_for_tool("max"),
        Some(Micros::new(1_000_000_000))
    );
    assert_eq!(per_tool.price_for_tool("other"), None);

    assert_eq!(combined.price_per_call, Some(Micros::new(10_000)));
    assert_eq!(combined.price_for_tool("web"), Some(Micros::new(25_000)));
    assert_eq!(combined.price_for_tool("free"), Some(Micros::ZERO));
    assert_eq!(combined.price_for_tool("other"), Some(Micros::new(10_000)));
    // Tool names are matched case-sensitively.
    assert_eq!(combined.price_for_tool("WEB"), Some(Micros::new(10_000)));
}

#[test]
fn zero_prices_are_allowed_and_distinct_from_unpriced() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        server(
            "free_server",
            "https://free.internal/mcp",
            "price_per_call = \"0.00\"",
        ),
        server(
            "free_tools",
            "https://tools.internal/mcp",
            "[mcp_servers.prices]\na = \"0\"\nb = \"0.000000\"",
        ),
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    let [free_server, free_tools] = config.mcp_servers.as_slice() else {
        panic!("{:?}", config.mcp_servers);
    };
    assert_eq!(free_server.price_per_call, Some(Micros::ZERO));
    assert_eq!(free_server.price_for_tool("any"), Some(Micros::ZERO));
    assert_eq!(free_tools.price_for_tool("a"), Some(Micros::ZERO));
    assert_eq!(free_tools.price_for_tool("b"), Some(Micros::ZERO));
    assert_eq!(free_tools.price_for_tool("unlisted"), None);
}

#[test]
fn invalid_price_strings_are_refused_without_echoing_raw_values() {
    let cases = [
        ("", "empty"),
        ("-0.01", "-0.01"),
        ("+0.01", "+0.01"),
        ("NaN", "NaN"),
        ("inf", "inf"),
        ("1e-2", "1e-2"),
        ("$0.01", "$0.01"),
        ("0.0000001", "0.0000001"),
        (" 0.01", "0.01"),
        ("1,000", "1,000"),
        ("secret-price-value-999", "secret-price-value-999"),
    ];

    for (raw_price, forbidden) in cases {
        // Arrange
        let server_default = config_toml(&server(
            "search",
            "https://mcp.internal/mcp",
            &format!("price_per_call = \"{raw_price}\""),
        ));
        let tool_entry = config_toml(&server(
            "search",
            "https://mcp.internal/mcp",
            &format!("[mcp_servers.prices]\nweb = \"{raw_price}\""),
        ));

        // Act
        let err_default = assert_invalid(&server_default);
        let err_tool = assert_invalid(&tool_entry);

        // Assert
        assert!(
            err_default.contains("price_per_call:"),
            "{raw_price}: {err_default}"
        );
        assert!(
            err_tool.contains("prices[\"web\"]:"),
            "{raw_price}: {err_tool}"
        );
        if forbidden != "empty" {
            assert!(
                !err_default.contains(forbidden),
                "echoed {forbidden}: {err_default}"
            );
            assert!(
                !err_tool.contains(forbidden),
                "echoed {forbidden}: {err_tool}"
            );
        }
    }
}

#[test]
fn non_string_toml_prices_are_refused_without_echoing_values() {
    // Arrange: float and integer literals must be refused to prevent float rounding.
    let cases = [
        (
            config_toml(&server(
                "search",
                "https://mcp.internal/mcp",
                "price_per_call = 123.45",
            )),
            "123.45",
        ),
        (
            config_toml(&server(
                "search",
                "https://mcp.internal/mcp",
                "[mcp_servers.prices]\nweb = 6789",
            )),
            "6789",
        ),
    ];

    for (source, forbidden) in cases {
        // Act
        let result = Config::parse(&source, env_with_secrets);

        // Assert
        let Err(error @ ConfigError::Parse { .. }) = result else {
            panic!("expected Parse, got {result:?}");
        };
        let text = error.to_string();
        assert!(!text.contains(forbidden), "echoed {forbidden}: {text}");
    }
}

#[test]
fn prices_above_the_model_rate_bound_are_refused_without_echoing_values() {
    for over in ["1000.000001", "1000.01", "999999"] {
        // Arrange
        let server_default = config_toml(&server(
            "search",
            "https://mcp.internal/mcp",
            &format!("price_per_call = \"{over}\""),
        ));
        let tool_entry = config_toml(&server(
            "search",
            "https://mcp.internal/mcp",
            &format!("[mcp_servers.prices]\nweb = \"{over}\""),
        ));

        // Act
        let err_default = assert_invalid(&server_default);
        let err_tool = assert_invalid(&tool_entry);

        // Assert
        assert!(
            err_default.contains("price_per_call must be at most $1,000 per call"),
            "{over}: {err_default}"
        );
        assert!(
            err_tool.contains("prices[\"web\"] must be at most $1,000 per call"),
            "{over}: {err_tool}"
        );
        assert!(!err_default.contains(over), "{err_default}");
        assert!(!err_tool.contains(over), "{err_tool}");
    }
}

#[test]
fn invalid_tool_names_in_prices_are_refused_without_echoing_the_key() {
    let overlong = "t".repeat(2049);
    let cases = [
        ("", "empty"),
        (" web", "web"),
        ("web ", "web"),
        ("web\\u0000secret", "secret"),
        ("web\\nsecret", "secret"),
        ("web\\tsecret", "secret"),
        ("web\\u007fsecret", "secret"),
        (overlong.as_str(), "tttttttt"),
    ];

    for (raw_key, forbidden) in cases {
        // Arrange
        let source = config_toml(&server(
            "search",
            "https://mcp.internal/mcp",
            &format!("[mcp_servers.prices]\n\"{raw_key}\" = \"0.01\""),
        ));

        // Act
        let error = assert_invalid(&source);

        // Assert
        assert!(
            error.contains("prices tool name must be"),
            "{raw_key}: {error}"
        );
        if forbidden != "empty" {
            assert!(!error.contains(forbidden), "echoed {forbidden}: {error}");
        }
    }

    // Wildcard "*" is refused with a pointer to price_per_call.
    let wildcard = config_toml(&server(
        "search",
        "https://mcp.internal/mcp",
        "[mcp_servers.prices]\n\"*\" = \"0.01\"",
    ));
    let err_wildcard = assert_invalid(&wildcard);
    assert!(
        err_wildcard.contains("use price_per_call"),
        "{err_wildcard}"
    );
}

#[test]
fn mcp_server_config_debug_hides_credentials_and_url_userinfo() {
    // Arrange
    let config = McpServerConfig {
        slug: "search".to_owned(),
        base_url: Url::parse("https://user:pass@mcp.internal/search").unwrap(),
        credential: Some(Secret::new("top-secret-bearer")),
        trusted: false,
        allowed_origins: Vec::new(),
        connect_timeout: Duration::from_secs(10),
        read_timeout: Duration::from_secs(600),
        price_per_call: Some(Micros::new(10_000)),
        prices: BTreeMap::from([("web".to_owned(), Micros::new(25_000))]),
    };

    // Act
    let debug = format!("{config:?}");

    // Assert
    assert!(!debug.contains("top-secret-bearer"), "{debug}");
    assert!(!debug.contains("user"), "{debug}");
    assert!(!debug.contains("pass"), "{debug}");
    assert!(debug.contains("Secret(***)"), "{debug}");
    assert!(debug.contains("https://***@mcp.internal/search"), "{debug}");
}

#[test]
fn invalid_mcp_server_timeouts_are_refused() {
    // Arrange
    let zero = config_toml(&server(
        "search",
        "https://mcp.internal/mcp",
        "connect_timeout_secs = 0",
    ));
    let inverted = config_toml(&server(
        "search",
        "https://mcp.internal/mcp",
        "connect_timeout_secs = 60\nread_timeout_secs = 10",
    ));

    // Act + Assert
    assert!(assert_invalid(&zero).contains("timeouts must be greater than 0"));
    assert!(
        assert_invalid(&inverted)
            .contains("connect_timeout_secs must not exceed read_timeout_secs")
    );
}

#[test]
fn allowed_origins_defaults_to_empty_and_normalises_valid_origins() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        server("search", "https://mcp.example.internal/search", ""),
        server(
            "files",
            "https://mcp.example.internal/files",
            "allowed_origins = [\"https://App.Example:443\", \"http://localhost:3000\"]",
        ),
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert!(config.mcp_servers[0].allowed_origins.is_empty());
    assert_eq!(
        config.mcp_servers[1].allowed_origins,
        vec![
            "https://app.example".to_owned(),
            "http://localhost:3000".to_owned(),
        ]
    );
}

#[test]
fn invalid_allowed_origins_are_refused_without_echoing_the_value() {
    let cases = [
        ("", "empty"),
        ("*", "*"),
        ("null", "null"),
        ("ftp://app.internal", "app.internal"),
        ("ws://app.internal:8080", "app.internal"),
        ("https://app.internal/path", "app.internal"),
        ("https://app.internal/", "app.internal"),
        ("https://app.internal?token=secret-tok", "secret-tok"),
        ("https://app.internal#secret-frag", "secret-frag"),
        ("https://user:secret-pw@app.internal", "secret-pw"),
    ];

    for (raw_origin, forbidden) in cases {
        // Arrange
        let source = config_toml(&server(
            "search",
            "https://mcp.example.internal/search",
            &format!("allowed_origins = [\"{raw_origin}\"]"),
        ));

        // Act
        let error = assert_invalid(&source);

        // Assert
        assert!(error.contains("allowed_origins"), "{raw_origin}: {error}");
        if forbidden != "empty" {
            assert!(
                !error.contains(forbidden),
                "echoed {forbidden} for {raw_origin}: {error}"
            );
        }
    }
}

#[test]
fn duplicate_allowed_origins_are_refused_without_echoing_the_origin() {
    // Arrange
    let source = config_toml(&server(
        "search",
        "https://mcp.example.internal/search",
        "allowed_origins = [\"https://App.Example:443\", \"https://app.example\"]",
    ));

    // Act
    let error = assert_invalid(&source);

    // Assert
    assert!(error.contains("allowed_origins"), "{error}");
    assert!(error.contains("listed more than once"), "{error}");
    assert!(!error.contains("app.example"), "{error}");
    assert!(!error.contains("App.Example"), "{error}");
}
