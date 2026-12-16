//! `[[providers]]`: the upstreams Garmr sends to. The `anthropic` entry is
//! the way to configure Anthropic; the old `[upstream]` table (deprecated)
//! is still read as that provider, and an `anthropic` entry here may not
//! join it. With neither, Anthropic exists only when `ANTHROPIC_API_KEY` is
//! set and not empty, with or without a config file, as it always has: no
//! provider is required.
//!
//! Errors name the entry (`providers[2] (ollama)`) once its slug is valid,
//! and never echo a URL or a value that failed to parse. `api_key_env` is
//! named (when its variable is missing) only after it passes the
//! variable-name check, so a key-shaped value is refused before any error
//! names it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
};

use serde::Deserialize;

use super::{
    ADMIN_TOKEN_ENV, ANTHROPIC_API_KEY_ENV, ConfigError, DATABASE_URL_ENV, FileUpstream,
    METRICS_TOKEN_ENV, UpstreamConfig, base_url, optional_secret, secret, timeouts,
    validate_upstream, without_empty,
};
use crate::{
    model_name,
    money::Micros,
    pricing::{BUILT_IN_CATALOGS, Catalog},
    provider::{
        self, ANTHROPIC, Quirks, StreamUsage, UnlistedModels, UpstreamAuth, WireFormat,
        has_query_or_fragment, is_cleartext_remote,
    },
};

/// The dearest configured rate accepted, as in the catalogs: $1,000 per
/// million tokens, to catch typos.
const MAX_MODEL_RATE: Micros = Micros::new(1_000 * 1_000_000);
/// Longest `api_key_env` accepted.
const MAX_ENV_NAME_LEN: usize = 128;
/// Garmr's own variables start with this.
const GARMR_PREFIX: &str = "GARMR_";
/// `secret()` reads `<NAME>_FILE` itself, so a name ending in this would
/// send the file's path as the key.
const FILE_SUFFIX: &str = "_FILE";
/// Garmr's own secrets: never sent to a provider as its key. (The
/// `anthropic` provider may use `ANTHROPIC_API_KEY`, its default.) Any
/// `GARMR_` variable is refused too.
const GARMR_SECRETS: [&str; 4] = [
    ANTHROPIC_API_KEY_ENV,
    DATABASE_URL_ENV,
    ADMIN_TOKEN_ENV,
    METRICS_TOKEN_ENV,
];

/// A provider other than Anthropic, validated.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub slug: String,
    pub upstream: UpstreamConfig,
    pub quirks: Quirks,
    /// A built-in price catalog for this provider's format. A provider
    /// with one has no `models` or `default_model`.
    pub catalog: Option<String>,
    /// Models served, by exact name, with their rates and limits.
    pub models: BTreeMap<String, ModelConfig>,
    /// The rates and limits of every model `models` doesn't list.
    pub default_model: Option<ModelConfig>,
    /// Whether a model no provider lists is sent here (`forward`, at most
    /// one provider) or refused (`refuse`, the default).
    pub unlisted_models: UnlistedModels,
    /// Shared per-provider tokens-per-minute ceiling (milestone 5b slice 1).
    pub tokens_per_minute: Option<u64>,
}

/// A model listed under `[providers.models."<name>"]`. Rates may be an
/// explicit zero: a self-hosted model can be free by policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelConfig {
    pub input_usd_per_mtok: Micros,
    pub output_usd_per_mtok: Micros,
    pub context_window: u64,
    pub max_output_tokens: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileProvider {
    slug: String,
    format: WireFormat,
    base_url: String,
    api_key_env: Option<String>,
    catalog: Option<String>,
    #[serde(default)]
    quirks: Vec<FileQuirk>,
    stream_usage: Option<StreamUsage>,
    connect_timeout_secs: Option<u64>,
    read_timeout_secs: Option<u64>,
    /// Plain `http://` beyond loopback, such as vLLM on a private network.
    #[serde(default)]
    allow_cleartext: bool,
    #[serde(default)]
    models: BTreeMap<String, FileModel>,
    default_model: Option<FileModel>,
    unlisted_models: Option<UnlistedModels>,
    /// Shared per-provider tokens-per-minute ceiling (milestone 5b slice 1).
    tokens_per_minute: Option<u64>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum FileQuirk {
    Ollama,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileModel {
    input_usd_per_mtok: String,
    output_usd_per_mtok: String,
    context_window: u64,
    max_output_tokens: u64,
}

/// Slugs the metrics use as labels (`metrics::OTHER` for an unconfigured
/// entry or overflow, `metrics::UNROUTED` for none): a provider or MCP
/// server with one of them would be indistinguishable.
pub(super) const RESERVED_SLUGS: [&str; 2] = [crate::metrics::OTHER, crate::metrics::UNROUTED];

pub(super) fn validate(
    upstream: Option<FileUpstream>,
    entries: Vec<FileProvider>,
    env: &impl Fn(&str) -> Option<String>,
    key_owners: &mut HashMap<String, String>,
) -> Result<(Option<UpstreamConfig>, Vec<ProviderConfig>), ConfigError> {
    let mut slugs = HashSet::new();
    let mut owners = HashMap::new();
    let mut anthropic = None;
    let mut forwarder: Option<String> = None;
    let mut others = Vec::new();
    for (index, raw) in entries.into_iter().enumerate() {
        let entry = entry_name(index, &raw.slug)?;
        if RESERVED_SLUGS.contains(&raw.slug.as_str()) {
            return Err(invalid(
                &entry,
                "the slug is reserved: the metrics use `other` and `none` as provider labels",
            ));
        }
        if !slugs.insert(raw.slug.clone()) {
            return Err(invalid(&entry, "the slug is already used"));
        }
        claim_key_env(&entry, &raw, key_owners)?;
        if raw.slug != ANTHROPIC {
            let provider = validate_other(&entry, raw, env)?;
            let catalog_ids = catalog_model_ids(&entry, provider.catalog.as_deref())?;
            let ids = provider
                .models
                .keys()
                .map(String::as_str)
                .chain(catalog_ids.iter().map(String::as_str));
            claim_models(&entry, &provider, ids, &mut owners)?;
            claim_forward(&entry, &provider, &mut forwarder)?;
            others.push(provider);
        } else if upstream.is_some() {
            return Err(invalid(
                &entry,
                "the anthropic provider is also set by [upstream] (deprecated); keep the \
                 [[providers]] entry",
            ));
        } else {
            anthropic = Some(validate_anthropic(&entry, raw, env)?);
        }
    }
    // `[upstream]` needs the key. Without it (or an `anthropic` entry),
    // Anthropic exists only when its key is set.
    let anthropic = match (anthropic, upstream) {
        (Some(anthropic), _) => Some(anthropic),
        (None, Some(raw)) => Some(validate_upstream(raw, secret(env, ANTHROPIC_API_KEY_ENV)?)?),
        (None, None) => optional_secret(&without_empty(env), ANTHROPIC_API_KEY_ENV)?
            .map(|key| validate_upstream(FileUpstream::default(), key))
            .transpose()?,
    };
    Ok((anthropic, others))
}

/// Records the one provider that forwards unlisted models, refusing a
/// second: an unlisted name must have one destination. A provider priced in
/// its config needs a `default_model` to forward: without one Garmr could
/// neither price an unlisted model nor cap its output (the body rewrite
/// clamps to the configured maximum), so it refuses at load rather than
/// fail every forwarded request.
fn claim_forward(
    entry: &str,
    provider: &ProviderConfig,
    forwarder: &mut Option<String>,
) -> Result<(), ConfigError> {
    if provider.unlisted_models != UnlistedModels::Forward {
        return Ok(());
    }
    if let Some(owner) = forwarder {
        return Err(invalid(
            entry,
            format!(
                "unlisted_models = \"forward\" is already set on {owner}; only one provider \
                 may take unlisted models"
            ),
        ));
    }
    if provider.catalog.is_none() && provider.default_model.is_none() {
        return Err(invalid(
            entry,
            "unlisted_models = \"forward\" on a provider priced in its config needs a \
             default_model, to price and cap the models it forwards",
        ));
    }
    *forwarder = Some(entry.to_owned());
    Ok(())
}

/// `providers[<index>] (<slug>)`, once the slug is known to be safe to show.
fn entry_name(index: usize, slug: &str) -> Result<String, ConfigError> {
    if provider::is_valid(slug) {
        Ok(format!("providers[{index}] ({slug})"))
    } else {
        Err(invalid(
            &format!("providers[{index}]"),
            "slug must be a lowercase letter, then lowercase letters, digits, _ or -, up to 32 \
             characters",
        ))
    }
}

fn invalid(entry: &str, problem: impl fmt::Display) -> ConfigError {
    ConfigError::Invalid(format!("{entry}: {problem}"))
}

/// The `anthropic` entry, as the upstream `[upstream]` gives: its key
/// is `x-api-key`, from `api_key_env` or `ANTHROPIC_API_KEY`.
fn validate_anthropic(
    entry: &str,
    raw: FileProvider,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<UpstreamConfig, ConfigError> {
    let fail = |problem| Err(invalid(entry, problem));
    if raw.format != WireFormat::AnthropicMessages {
        return fail("the anthropic provider's format is anthropic_messages");
    }
    if !raw.quirks.is_empty() {
        return fail("the ollama quirk is for openai_chat");
    }
    if raw.stream_usage == Some(StreamUsage::Inject) {
        return fail("stream_usage = \"inject\" is for openai_chat");
    }
    if !raw.models.is_empty() || raw.default_model.is_some() {
        return fail("the anthropic provider's models and prices come from its catalog");
    }
    if raw.unlisted_models.is_some() {
        return fail(
            "unlisted_models is for openai_chat providers; an unpriced Claude model follows the \
             org's on_unpriced_model",
        );
    }
    check_catalog(entry, raw.format, raw.catalog.as_deref())?;
    let key_env = raw.api_key_env.as_deref().unwrap_or(ANTHROPIC_API_KEY_ENV);
    check_key_env(entry, key_env, Some(ANTHROPIC_API_KEY_ENV))?;
    let connection = connection(entry, &raw)?;
    let key = secret(env, key_env)?;
    Ok(connection.with_auth(UpstreamAuth::XApiKey(key)))
}

/// An OpenAI-compatible provider.
fn validate_other(
    entry: &str,
    raw: FileProvider,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<ProviderConfig, ConfigError> {
    if raw.format == WireFormat::AnthropicMessages {
        return Err(invalid(
            entry,
            "only the anthropic provider uses anthropic_messages",
        ));
    }
    let catalog = check_catalog(entry, raw.format, raw.catalog.as_deref())?;
    if catalog.is_some() && (!raw.models.is_empty() || raw.default_model.is_some()) {
        return Err(invalid(
            entry,
            "a provider with a catalog takes its models and prices from it; drop models and \
             default_model",
        ));
    }
    if catalog.is_some() && raw.quirks.contains(&FileQuirk::Ollama) {
        return Err(invalid(
            entry,
            "the ollama quirk is for a provider priced in its config, not a catalog",
        ));
    }
    if let Some(name) = &raw.api_key_env {
        check_key_env(entry, name, None)?;
    }
    let connection = connection(entry, &raw)?;
    let quirks = Quirks {
        stream_usage: raw
            .stream_usage
            .unwrap_or_else(|| raw.format.default_stream_usage()),
        ollama_names: raw.quirks.contains(&FileQuirk::Ollama),
    };
    let models = raw
        .models
        .into_iter()
        .map(|(name, model)| validate_model(entry, name, &model))
        .collect::<Result<_, _>>()?;
    let default_model = raw
        .default_model
        .as_ref()
        .map(|model| model_config(&format!("{entry}: default_model"), model))
        .transpose()?;
    let auth = match &raw.api_key_env {
        Some(name) => UpstreamAuth::Bearer(secret(env, name)?),
        None => UpstreamAuth::None,
    };
    Ok(ProviderConfig {
        slug: raw.slug,
        upstream: connection.with_auth(auth),
        quirks,
        catalog,
        models,
        default_model,
        unlisted_models: raw.unlisted_models.unwrap_or_default(),
        tokens_per_minute: raw.tokens_per_minute,
    })
}

/// Records which entry reads each key variable, refusing one already read
/// by another: the same key must never go to two hosts. The `anthropic`
/// entry reads `ANTHROPIC_API_KEY` unless it names another. (`[upstream]`
/// reads it too, and no other provider may.) The message names the owner,
/// never the variable.
fn claim_key_env(
    entry: &str,
    raw: &FileProvider,
    key_owners: &mut HashMap<String, String>,
) -> Result<(), ConfigError> {
    let name = match (&raw.api_key_env, raw.slug == ANTHROPIC) {
        (Some(name), _) => name.as_str(),
        (None, true) => ANTHROPIC_API_KEY_ENV,
        (None, false) => return Ok(()),
    };
    match key_owners.insert(name.to_owned(), entry.to_owned()) {
        Some(owner) => Err(invalid(
            entry,
            format!("api_key_env is already used by {owner}; give each provider its own key"),
        )),
        None => Ok(()),
    }
}

/// The model IDs the built-in catalog `name` lists, if there is one.
fn catalog_model_ids(entry: &str, name: Option<&str>) -> Result<Vec<String>, ConfigError> {
    let Some(name) = name else {
        return Ok(Vec::new());
    };
    let catalog = Catalog::built_in_named(name)
        .map_err(|_| invalid(entry, "the built-in catalog could not be loaded"))?;
    Ok(catalog.model_ids().into_iter().map(str::to_owned).collect())
}

/// Records which provider serves each of `ids` (its configured and catalog
/// models), refusing one already served in the same format.
fn claim_models<'a>(
    entry: &str,
    provider: &ProviderConfig,
    ids: impl Iterator<Item = &'a str>,
    owners: &mut HashMap<(WireFormat, String), String>,
) -> Result<(), ConfigError> {
    for model in ids {
        let key = (provider.upstream.format, model.to_owned());
        if let Some(owner) = owners.insert(key, provider.slug.clone()) {
            return Err(invalid(
                entry,
                format!(
                    "model \"{model}\" already belongs to {owner}; a model may belong to only \
                     one provider per wire format"
                ),
            ));
        }
    }
    Ok(())
}

/// `catalog`, if it names a built-in catalog for `format`.
fn check_catalog(
    entry: &str,
    format: WireFormat,
    catalog: Option<&str>,
) -> Result<Option<String>, ConfigError> {
    let Some(name) = catalog else {
        return Ok(None);
    };
    if BUILT_IN_CATALOGS.contains(&(name, format)) {
        Ok(Some(name.to_owned()))
    } else {
        Err(invalid(
            entry,
            format!("catalog is not a built-in catalog for {}", format.as_str()),
        ))
    }
}

/// `name` must look like an environment variable, so a key-shaped value is
/// refused before any error names it. It must not be a `_FILE` form, nor one
/// of Garmr's own secrets except `allowed`.
pub(super) fn check_env_var_name(
    entry: &str,
    field: &str,
    name: &str,
    allowed: Option<&str>,
) -> Result<(), ConfigError> {
    let mut bytes = name.bytes();
    let shaped = name.len() <= MAX_ENV_NAME_LEN
        && bytes
            .next()
            .is_some_and(|first| first.is_ascii_uppercase() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    if !shaped {
        return Err(invalid(
            entry,
            format!(
                "{field} must be an environment variable name (A-Z, 0-9 and _, up to \
                 {MAX_ENV_NAME_LEN} characters)"
            ),
        ));
    }
    if name.ends_with(FILE_SUFFIX) {
        return Err(invalid(
            entry,
            format!(
                "{field} must name the variable itself, not its _FILE form: Garmr reads \
                 <NAME>_FILE"
            ),
        ));
    }
    let garmrs = GARMR_SECRETS.contains(&name) || name.starts_with(GARMR_PREFIX);
    if garmrs && allowed != Some(name) {
        return Err(invalid(
            entry,
            format!("{field} names one of Garmr's own secrets"),
        ));
    }
    Ok(())
}

fn check_key_env(entry: &str, name: &str, allowed: Option<&str>) -> Result<(), ConfigError> {
    check_env_var_name(entry, "api_key_env", name, allowed)
}

/// An upstream before its key is read.
struct Connection(UpstreamConfig);

impl Connection {
    fn with_auth(self, auth: UpstreamAuth) -> UpstreamConfig {
        UpstreamConfig { auth, ..self.0 }
    }
}

/// The base URL and timeouts. Plain `http://` beyond loopback needs
/// `allow_cleartext`: the prompts, and any key, would cross the network
/// unencrypted.
fn connection(entry: &str, raw: &FileProvider) -> Result<Connection, ConfigError> {
    let base_url = base_url(&raw.base_url).map_err(|problem| invalid(entry, problem))?;
    if !base_url.username().is_empty() || base_url.password().is_some() {
        return Err(invalid(
            entry,
            "base_url cannot carry a user name or password; put the key in api_key_env",
        ));
    }
    if has_query_or_fragment(&base_url) {
        return Err(invalid(entry, "base_url cannot carry a query or fragment"));
    }
    if is_cleartext_remote(&base_url) && !raw.allow_cleartext {
        return Err(invalid(
            entry,
            "base_url uses plain http beyond loopback; use https, or set allow_cleartext = \
             true on a private network",
        ));
    }
    let (connect_timeout, read_timeout) = timeouts(raw.connect_timeout_secs, raw.read_timeout_secs)
        .map_err(|problem| invalid(entry, problem))?;
    if let Some(tpm) = raw.tokens_per_minute
        && !(1..=crate::rate_limit::MAX_TOKENS_PER_MINUTE).contains(&tpm)
    {
        return Err(invalid(
            entry,
            "tokens_per_minute must be between 1 and 1_000_000_000_000_000",
        ));
    }
    Ok(Connection(UpstreamConfig {
        format: raw.format,
        base_url,
        auth: UpstreamAuth::None,
        connect_timeout,
        read_timeout,
        tokens_per_minute: raw.tokens_per_minute,
    }))
}

fn validate_model(
    entry: &str,
    name: String,
    raw: &FileModel,
) -> Result<(String, ModelConfig), ConfigError> {
    if model_name::exact_label(&name) != name || name == model_name::INVALID_MODEL_LABEL {
        return Err(invalid(
            entry,
            "a model name must be 1 to 128 of A-Z a-z 0-9 . _ : @ / -, and not \"invalid\"",
        ));
    }
    let model_entry = format!("{entry}: model \"{name}\"");
    Ok((name, model_config(&model_entry, raw)?))
}

/// A model's rates and limits; `model_entry` names it in errors.
fn model_config(model_entry: &str, raw: &FileModel) -> Result<ModelConfig, ConfigError> {
    let price = |field: &str, text: &str| {
        Micros::parse_usd(text).map_err(|error| invalid(model_entry, format!("{field}: {error}")))
    };
    let model = ModelConfig {
        input_usd_per_mtok: price("input_usd_per_mtok", &raw.input_usd_per_mtok)?,
        output_usd_per_mtok: price("output_usd_per_mtok", &raw.output_usd_per_mtok)?,
        context_window: raw.context_window,
        max_output_tokens: raw.max_output_tokens,
    };
    if model.input_usd_per_mtok > MAX_MODEL_RATE || model.output_usd_per_mtok > MAX_MODEL_RATE {
        return Err(invalid(
            model_entry,
            "rates must be at most $1,000 per million tokens",
        ));
    }
    if model.context_window == 0
        || model.max_output_tokens == 0
        || model.max_output_tokens > model.context_window
    {
        return Err(invalid(
            model_entry,
            "limits must be above 0, with max_output_tokens within the context window",
        ));
    }
    Ok(model)
}

#[cfg(test)]
#[path = "providers_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "unlisted_tests.rs"]
mod unlisted_tests;
