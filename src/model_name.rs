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

#[cfg(test)]
mod tests {
    use super::*;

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
}
