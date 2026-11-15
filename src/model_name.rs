//! Model names as labels in usage records and logs.
//!
//! The requested model comes from the client and the response model from
//! Anthropic. Neither is trusted to be well formed: both go through
//! [`label`], so a log line or ledger row never holds arbitrary text.

/// Longest model name kept.
pub const MAX_MODEL_LEN: usize = 128;
/// Label for a model name holding anything but model-name characters.
pub const INVALID_MODEL_LABEL: &str = "invalid";

/// `raw` cut to [`MAX_MODEL_LEN`] bytes, or [`INVALID_MODEL_LABEL`] if it is
/// empty or holds anything but model-name characters.
#[must_use]
pub fn label(raw: &str) -> String {
    let is_model_name = !raw.is_empty() && raw.bytes().all(is_model_name_byte);
    if !is_model_name {
        return INVALID_MODEL_LABEL.to_string();
    }
    // ASCII only, so any byte index is a char boundary.
    raw[..raw.len().min(MAX_MODEL_LEN)].to_string()
}

/// Characters seen in Anthropic, Bedrock and Vertex model IDs.
fn is_model_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._:@/-".contains(&byte)
}

/// Like [`label`], but a name longer than [`MAX_MODEL_LEN`] is
/// [`INVALID_MODEL_LABEL`] instead of being cut. For the response model,
/// which is priced: a cut name could match a different, cheaper model.
#[must_use]
pub fn exact_label(raw: &str) -> String {
    if raw.len() > MAX_MODEL_LEN {
        return INVALID_MODEL_LABEL.to_string();
    }
    label(raw)
}

/// The length of a snapshot's date suffix, `-YYYY-MM-DD`.
const DATE_SUFFIX_LEN: usize = 11;

/// The base of a dated snapshot name, `<base>-YYYY-MM-DD` with a real
/// calendar date (`gpt-6-astra-2026-11-01` is `gpt-6-astra`), or `None`.
/// Hosted catalogs list base models; providers also serve their dated
/// snapshots, at the base model's price.
#[must_use]
pub fn dated_base(name: &str) -> Option<&str> {
    let split = name.len().checked_sub(DATE_SUFFIX_LEN)?;
    let (base, suffix) = (name.get(..split)?, name.get(split..)?);
    let date = suffix.strip_prefix('-')?;
    let bytes = date.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes[range.clone()]
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| date[range].parse::<u16>().ok())
            .flatten()
    };
    if base.is_empty() || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let month = time::Month::try_from(u8::try_from(month).ok()?).ok()?;
    time::Date::from_calendar_date(i32::from(year), month, u8::try_from(day).ok()?).ok()?;
    Some(base)
}

/// Ollama's default registry host, which a model name may spell out.
const OLLAMA_REGISTRY: &str = "registry.ollama.ai/";
/// Ollama's default namespace.
const OLLAMA_LIBRARY: &str = "library/";
/// The tag Ollama assumes when a name has none.
const OLLAMA_DEFAULT_TAG: &str = ":latest";

/// How a provider's listed model names match a requested or reported one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NameMatch {
    /// Byte for byte: OpenAI and vLLM (vLLM 0.33.0 answers 404 to a
    /// case or prefix variant of the served name, checked 2026-11-15).
    #[default]
    Exact,
    /// Ollama's resolution (the `ollama` quirk): Ollama 0.40.16 serves
    /// `llama3.1`, `LLAMA3.1:latest`, `library/llama3.1:latest` and
    /// `registry.ollama.ai/library/llama3.1:latest` (even with `https://` or
    /// `ftp://` in front) as `llama3.1:latest`,
    /// and echoes the name it was sent. See [`NameMatch::key`].
    Ollama,
}

impl NameMatch {
    /// The key two names share exactly when they name the same model.
    /// For Ollama: ASCII lowercase, any leading `<scheme>://`, then a leading
    /// `registry.ollama.ai/` and then `library/` stripped, and `:latest`
    /// added when the last path segment has no tag (so a registry port is
    /// not a tag).
    #[must_use]
    pub fn key(self, name: &str) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Exact => std::borrow::Cow::Borrowed(name),
            Self::Ollama => std::borrow::Cow::Owned(ollama_key(name)),
        }
    }

    /// Whether `a` and `b` name the same model.
    #[must_use]
    pub fn same(self, a: &str, b: &str) -> bool {
        a == b || self.key(a) == self.key(b)
    }
}

fn ollama_key(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let strip = |name: &str, prefix: &str| -> String {
        match name.strip_prefix(prefix) {
            Some(rest) if !rest.is_empty() => rest.to_owned(),
            _ => name.to_owned(),
        }
    };
    let short = strip(
        &strip(without_scheme(&lower), OLLAMA_REGISTRY),
        OLLAMA_LIBRARY,
    );
    let last_segment = short.rsplit('/').next().unwrap_or(&short);
    if last_segment.contains(':') {
        short
    } else {
        format!("{short}{OLLAMA_DEFAULT_TAG}")
    }
}

/// `name` without a leading URL scheme (`https://`, `ftp://`, any
/// `<scheme>://`): Ollama ignores one (verified on 0.40.16, even `ftp://`).
/// A scheme is a letter, then letters, digits, `+`, `-` or `.`.
fn without_scheme(name: &str) -> &str {
    let Some((scheme, rest)) = name.split_once("://") else {
        return name;
    };
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if valid && !rest.is_empty() {
        rest
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ollama_key_ignores_any_url_scheme_as_ollama_does() {
        // Arrange: each was served as llama3.1:latest by Ollama 0.40.16.
        let names = [
            "https://registry.ollama.ai/library/llama3.1",
            "HTTP://registry.ollama.ai/library/llama3.1:latest",
            "ftp://registry.ollama.ai/library/llama3.1",
        ];

        // Act + Assert
        for name in names {
            assert!(
                NameMatch::Ollama.same(name, "llama3.1:latest"),
                "{name} should match llama3.1:latest"
            );
        }
    }

    #[test]
    fn an_ollama_key_keeps_a_name_whose_scheme_is_not_one() {
        // Act + Assert: not a scheme, so nothing is stripped.
        assert!(!NameMatch::Ollama.same("1x://llama3.1", "llama3.1:latest"));
        assert!(!NameMatch::Ollama.same("://llama3.1", "llama3.1:latest"));
    }

    #[test]
    fn exact_label_keeps_valid_names_up_to_the_limit() {
        // Arrange
        let longest = "m".repeat(MAX_MODEL_LEN);

        // Act + Assert
        assert_eq!(exact_label("claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(exact_label(&longest), longest);
    }

    #[test]
    fn exact_label_rejects_overlong_and_malformed_names() {
        assert_eq!(
            exact_label(&"m".repeat(MAX_MODEL_LEN + 1)),
            INVALID_MODEL_LABEL
        );
        assert_eq!(exact_label("two words"), INVALID_MODEL_LABEL);
        assert_eq!(exact_label(""), INVALID_MODEL_LABEL);
    }

    #[test]
    fn a_dated_snapshot_name_resolves_to_its_base() {
        // Act + Assert
        assert_eq!(dated_base("gpt-6-astra-2026-11-01"), Some("gpt-6-astra"));
        assert_eq!(dated_base("gpt-6-luna-2024-02-29"), Some("gpt-6-luna"));
        for name in [
            "gpt-6-astra",
            "gpt-6-astra-pro",
            "gpt-6-astra-2026-13-01",
            "gpt-6-astra-2026-02-30",
            "gpt-6-astra-2026-1-01",
            "gpt-6-astra-20261101",
            "gpt-6-astra_2026-11-01",
            "gpt-6-astra-+026-11-01",
            "-2026-11-01",
            "2026-11-01",
        ] {
            assert_eq!(dated_base(name), None, "{name}");
        }
    }

    #[test]
    fn ollama_names_that_serve_the_same_model_share_one_key() {
        // Arrange: every spelling Ollama 0.40.16 served as llama3.1:latest.
        let aliases = [
            "llama3.1:latest",
            "llama3.1",
            "LLAMA3.1:latest",
            "Llama3.1",
            "library/llama3.1:latest",
            "registry.ollama.ai/library/llama3.1:latest",
            "Registry.Ollama.AI/Library/Llama3.1",
        ];

        for alias in aliases {
            // Act
            let key = NameMatch::Ollama.key(alias);

            // Assert
            assert_eq!(key, "llama3.1:latest", "{alias}");
        }
    }

    #[test]
    fn ollama_keys_keep_tags_namespaces_and_other_hosts_apart() {
        // Act + Assert
        assert_eq!(NameMatch::Ollama.key("llama3.1:8b"), "llama3.1:8b");
        assert_eq!(NameMatch::Ollama.key("llama3.1:70B"), "llama3.1:70b");
        assert_eq!(
            NameMatch::Ollama.key("acme/llama3.1"),
            "acme/llama3.1:latest"
        );
        assert_eq!(
            NameMatch::Ollama.key("hf.co/acme/model:q4"),
            "hf.co/acme/model:q4"
        );
        assert_eq!(
            NameMatch::Ollama.key("localhost:5000/llama3.1"),
            "localhost:5000/llama3.1:latest",
            "a port is not a tag"
        );
        assert_eq!(NameMatch::Ollama.key("library/"), "library/:latest");
        assert_ne!(
            NameMatch::Ollama.key("llama3.1-instruct"),
            NameMatch::Ollama.key("llama3.1")
        );
    }

    #[test]
    fn exact_matching_keys_a_name_as_itself() {
        // Act + Assert
        for name in ["Qwen/Qwen3", "llama3.1", "gpt-6-luna"] {
            assert_eq!(NameMatch::Exact.key(name), name);
        }
        assert!(NameMatch::Exact.same("a", "a"));
        assert!(!NameMatch::Exact.same("A", "a"));
        assert!(NameMatch::Ollama.same("Llama3.1", "llama3.1:latest"));
    }
}
