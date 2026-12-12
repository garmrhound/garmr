//! `GET /v1/models`: the models a gateway key can route, in the list shape
//! its client's SDK parses.
//!
//! - With `anthropic-version` (every Anthropic SDK sends it), Anthropic's
//!   list: the models `/v1/messages` serves, which is `anthropic`'s built-in
//!   catalog when that provider is configured, else none.
//!   <https://platform.claude.com/docs/en/api/models/list>
//! - Otherwise OpenAI's: every model `/v1/chat/completions` routes by name,
//!   each `owned_by` its provider's slug.
//!   <https://developers.openai.com/api/reference/resources/models/methods/list>
//!
//! Only listed names appear: configured models and catalog models. A
//! provider forwarding unlisted models shows its listed ones only (what it
//! forwards is open-ended), and dated snapshots and Ollama spellings that
//! also route are left out. An `[aliases]` name is listed too, owned by
//! its first target's provider, the one tried first. One page, sorted by
//! ID, the same every time;
//! pagination parameters are ignored and `has_more` is always false.
//!
//! The list comes from configuration alone: it never reaches a provider,
//! records no usage, holds no budget and shows no base URL or key.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    Json,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{
    AppState,
    error::ErrorShape,
    provider::{Providers, WireFormat},
};

/// `created_at` for every model in Anthropic's shape: Garmr doesn't know
/// release dates, and Anthropic documents the epoch for an unknown one.
const UNKNOWN_RELEASE: &str = "1970-01-01T00:00:00Z";
/// `created` for every model in OpenAI's shape, for the same reason.
const UNKNOWN_CREATED: u64 = 0;

/// `GET /v1/models`, behind [`crate::auth::require_identity_by_client`].
pub async fn list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match ErrorShape::of_client(&headers) {
        ErrorShape::Anthropic => Json(anthropic_list(&state.providers)).into_response(),
        ErrorShape::OpenAi => Json(openai_list(&state.providers)).into_response(),
    }
}

/// Anthropic's `ModelInfo`, with the fields its SDKs require.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct AnthropicModel<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    display_name: &'a str,
    created_at: &'static str,
}

/// Anthropic's list page.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct AnthropicList<'a> {
    data: Vec<AnthropicModel<'a>>,
    has_more: bool,
    first_id: Option<&'a str>,
    last_id: Option<&'a str>,
}

/// OpenAI's `Model`.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct OpenAiModel<'a> {
    id: &'a str,
    object: &'static str,
    created: u64,
    owned_by: &'a str,
}

/// OpenAI's list.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct OpenAiList<'a> {
    object: &'static str,
    data: Vec<OpenAiModel<'a>>,
}

/// The models `/v1/messages` serves, by ID, each named as its catalog
/// names it (else by its ID).
fn anthropic_list(providers: &Providers) -> AnthropicList<'_> {
    let Some(anthropic) = providers.anthropic() else {
        return AnthropicList {
            data: Vec::new(),
            has_more: false,
            first_id: None,
            last_id: None,
        };
    };
    let ids: BTreeSet<&str> = anthropic.model_names().collect();
    let data: Vec<AnthropicModel<'_>> = ids
        .into_iter()
        .map(|id| AnthropicModel {
            kind: "model",
            id,
            display_name: anthropic
                .prices()
                .and_then(|prices| prices.display_name(id))
                .unwrap_or(id),
            created_at: UNKNOWN_RELEASE,
        })
        .collect();
    AnthropicList {
        first_id: data.first().map(|model| model.id),
        last_id: data.last().map(|model| model.id),
        has_more: false,
        data,
    }
}

/// The models `/v1/chat/completions` routes by name, by ID. A model
/// belongs to one provider per format (the registry refuses otherwise),
/// so each ID has one owner. An alias never reuses a listed name (refused
/// at load) and is owned by its first target's provider.
fn openai_list(providers: &Providers) -> OpenAiList<'_> {
    let mut owners: BTreeMap<&str, &str> = providers
        .iter()
        .filter(|provider| provider.format() == WireFormat::OpenAiChat)
        .flat_map(|provider| provider.model_names().map(move |id| (id, provider.slug())))
        .collect();
    for name in providers.alias_names() {
        let first = providers
            .alias(name)
            .and_then(|targets| targets.first().map(|target| target.provider.slug()));
        if let Some(owner) = first {
            owners.entry(name).or_insert(owner);
        }
    }
    OpenAiList {
        object: "list",
        data: owners
            .into_iter()
            .map(|(id, owned_by)| OpenAiModel {
                id,
                object: "model",
                created: UNKNOWN_CREATED,
                owned_by,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {

    use axum::http::HeaderValue;

    use super::*;
    use crate::proxy::test_support::unused_upstream;

    #[test]
    fn the_anthropic_list_is_one_page_from_the_catalog() {
        // Arrange
        let providers = Providers::anthropic_only(unused_upstream()).unwrap();

        // Act
        let list = anthropic_list(&providers);

        // Assert
        assert!(!list.has_more);
        assert_eq!(list.first_id, list.data.first().map(|model| model.id));
        assert_eq!(list.last_id, list.data.last().map(|model| model.id));
        let fable = list
            .data
            .iter()
            .find(|model| model.id == "claude-fable-5-1")
            .unwrap();
        assert_eq!(fable.display_name, "Claude Fable 5.1");
        assert_eq!(fable.created_at, UNKNOWN_RELEASE);
    }

    #[test]
    fn anthropic_alone_has_an_empty_openai_list() {
        // Arrange
        let providers = Providers::anthropic_only(unused_upstream()).unwrap();

        // Act
        let list = openai_list(&providers);

        // Assert
        assert_eq!(list.object, "list");
        assert!(list.data.is_empty());
    }

    #[test]
    fn no_provider_means_empty_lists() {
        // Arrange
        let providers = Providers::from_config(None, &[]).unwrap();

        // Act
        let anthropic = anthropic_list(&providers);

        // Assert
        assert!(anthropic.data.is_empty());
        assert_eq!((anthropic.first_id, anthropic.last_id), (None, None));
        assert!(openai_list(&providers).data.is_empty());
    }

    #[test]
    fn an_alias_is_listed_owned_by_its_first_target_s_provider() {
        // Arrange
        let source = r#"
[server]
listen_addr = "127.0.0.1:0"
[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[providers.models."qwen3"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 1000
max_output_tokens = 100
[[providers]]
slug = "local"
format = "openai_chat"
base_url = "http://127.0.0.1:8/v1"
[providers.models."llama"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 1000
max_output_tokens = 100
[aliases]
chat = ["local:llama", "vllm:qwen3"]
"#;
        let config = crate::config::Config::parse(source, |name| {
            (name == crate::config::DATABASE_URL_ENV).then(|| "postgres://localhost/x".to_owned())
        })
        .expect("config");
        let providers = Providers::from_config(None, &config.providers)
            .and_then(|providers| providers.with_aliases(&config.aliases))
            .expect("providers");

        // Act
        let list = openai_list(&providers);

        // Assert
        let listed: Vec<_> = list.data.iter().map(|m| (m.id, m.owned_by)).collect();
        assert_eq!(
            listed,
            [("chat", "local"), ("llama", "local"), ("qwen3", "vllm")]
        );
    }

    #[test]
    fn the_anthropic_shape_lists_no_alias() {
        // Arrange: Anthropic configured beside an OpenAI Chat alias whose
        // name could pass for a Claude model.
        let source = r#"
[server]
listen_addr = "127.0.0.1:0"
[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "http://127.0.0.1:7"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"
[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[providers.models."qwen3"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 1000
max_output_tokens = 100
[aliases]
claude-house = ["vllm:qwen3"]
"#;
        let config = crate::config::Config::parse(source, |name| match name {
            crate::config::DATABASE_URL_ENV => Some("postgres://localhost/x".to_owned()),
            crate::config::ANTHROPIC_API_KEY_ENV => Some("sk-ant-unused".to_owned()),
            _ => None,
        })
        .expect("config");
        let providers = Providers::from_config(config.upstream.as_ref(), &config.providers)
            .and_then(|providers| providers.with_aliases(&config.aliases))
            .expect("providers");

        // Act
        let anthropic = anthropic_list(&providers);

        // Assert: Claude's catalog only; the alias is a Chat name.
        assert!(!anthropic.data.is_empty());
        assert!(
            anthropic
                .data
                .iter()
                .all(|model| model.id != "claude-house"),
            "no alias in Anthropic's shape"
        );
        assert!(
            openai_list(&providers)
                .data
                .iter()
                .any(|model| model.id == "claude-house")
        );
    }

    #[test]
    fn only_the_presence_of_anthropic_version_picks_anthropic_s_shape() {
        // Arrange
        let mut anthropic = HeaderMap::new();
        anthropic.insert("anthropic-version", HeaderValue::from_static(""));

        // Act + Assert
        assert_eq!(ErrorShape::of_client(&anthropic), ErrorShape::Anthropic);
        assert_eq!(ErrorShape::of_client(&HeaderMap::new()), ErrorShape::OpenAi);
    }
}
