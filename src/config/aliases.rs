//! `[aliases]`: model aliases with ordered fallback (milestone 5a, slice 5;
//! ADR 0006).
//!
//! ```toml
//! [aliases]
//! chat = ["ollama:llama3.1", "openai:gpt-6-luna"]
//! "team/fast" = ["openai:gpt-6-luna"]   # one target: a pinned alias
//! ```
//!
//! An alias is a name clients send on `/v1/chat/completions`; its targets
//! are tried in order, each `<provider slug>:<model>`, the model exactly as
//! that provider lists it. The slug ends at the first `:`, since a slug
//! never holds one and a model may (`llama3.1:latest`). Garmr never parses
//! a provider out of a name a client sends: only the operator's targets
//! are split. An alias with one target is a pinned alias, and never falls
//! back.
//!
//! Checked here: the names, the shape of each target, that its provider
//! is configured and speaks OpenAI Chat, and no target twice. Whether a
//! target's provider lists its model, and that an alias doesn't reuse a
//! listed name, needs the catalogs: [`crate::provider::Providers`] checks
//! those.

use std::collections::{BTreeMap, HashSet};

use super::{ConfigError, providers::ProviderConfig};
use crate::{model_name, provider::ANTHROPIC};

/// At most this many targets per alias. Today only the first target is
/// sent, and admission holds at its prices; once fallback lands (5a slice
/// 5, parts 3b and 3c) admission will hold at the dearest target's prices
/// and each failed attempt will add its time before the first byte, so a
/// long list will cost budget headroom and latency.
pub const MAX_ALIAS_TARGETS: usize = 4;

/// One alias, validated, in file order (the table's, which TOML sorts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasConfig {
    /// The name clients send.
    pub name: String,
    /// Tried in this order; at least one, at most [`MAX_ALIAS_TARGETS`].
    pub targets: Vec<AliasTarget>,
}

impl AliasConfig {
    /// One target: never falls back (ADR 0006's pinned alias).
    #[must_use]
    pub fn is_pinned(&self) -> bool {
        self.targets.len() == 1
    }
}

/// One provider and the model to ask it for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasTarget {
    pub provider: String,
    pub model: String,
}

/// Validates the raw `[aliases]` table against the configured providers
/// (`others`: every `[[providers]]` entry but `anthropic`).
pub(super) fn validate(
    raw: BTreeMap<String, Vec<String>>,
    others: &[ProviderConfig],
) -> Result<Vec<AliasConfig>, ConfigError> {
    raw.into_iter()
        .map(|(name, targets)| validate_one(name, targets, others))
        .collect()
}

fn validate_one(
    name: String,
    raw: Vec<String>,
    others: &[ProviderConfig],
) -> Result<AliasConfig, ConfigError> {
    if !is_model_name(&name) {
        return Err(ConfigError::Invalid(
            "[aliases]: an alias name must be a model name: letters, digits and . _ - / : @, up \
             to 128 characters"
                .to_owned(),
        ));
    }
    // Validated above, so safe to show: model-name characters only.
    let fail = |problem: &str| Err(ConfigError::Invalid(format!("[aliases] {name}: {problem}")));
    let too_many = || format!("has more than {MAX_ALIAS_TARGETS} targets");
    if raw.is_empty() {
        return fail("needs at least one target");
    }
    if raw.len() > MAX_ALIAS_TARGETS {
        return fail(&too_many());
    }
    let mut seen = HashSet::new();
    let mut targets = Vec::with_capacity(raw.len());
    for target in raw {
        let Some((provider, model)) = target.split_once(':') else {
            return fail("each target is \"<provider slug>:<model>\"");
        };
        if !is_model_name(model) {
            return fail("a target's model is not a model name");
        }
        if provider == ANTHROPIC {
            return fail(
                "targets are openai_chat providers: /v1/messages always goes to anthropic until \
                 milestone 8",
            );
        }
        if !others.iter().any(|config| config.slug == provider) {
            return fail("a target names no configured provider");
        }
        if !seen.insert((provider.to_owned(), model.to_owned())) {
            return fail("a target is listed twice");
        }
        targets.push(AliasTarget {
            provider: provider.to_owned(),
            model: model.to_owned(),
        });
    }
    Ok(AliasConfig { name, targets })
}

/// Whether `name` is a whole, valid model name, as a provider could list.
fn is_model_name(name: &str) -> bool {
    name != model_name::INVALID_MODEL_LABEL && model_name::exact_label(name) == name
}

#[cfg(test)]
#[path = "aliases_tests.rs"]
mod tests;
