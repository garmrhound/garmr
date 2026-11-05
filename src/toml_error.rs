//! TOML parse errors with every value from the file removed.
//!
//! The `toml` crate's error quotes the offending source line and value. In a
//! config or seed file that could be a pasted key, so callers keep only the
//! line number and a redacted message.

/// Where a TOML file failed to parse, and why, with no text from the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactedParseError {
    /// 1-based; 0 if the parser gave no position.
    pub line: usize,
    pub message: String,
}

impl RedactedParseError {
    #[must_use]
    pub fn new(source: &str, error: &toml::de::Error) -> Self {
        let line = error.span().map_or(0, |span| {
            source[..span.start.min(source.len())].matches('\n').count() + 1
        });
        Self {
            line,
            message: redact(error.message()),
        }
    }
}

/// `message` without anything taken from the file: the part before the
/// first quote or backtick, then `…`, then the parser's own list of what it
/// expected (from the schema, so safe), if any. Quotes aren't paired: a
/// value can contain quotes of its own.
fn redact(message: &str) -> String {
    let Some(start) = message.find(['`', '"']) else {
        return message.to_owned();
    };
    let expected = message[start..]
        .rfind(", expected ")
        .map_or("", |at| &message[start + at..]);
    format!("{}…{expected}", &message[..start])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_errors_drop_every_value_from_the_file() {
        // Arrange: values may hold quotes of their own.
        let cases = [
            (
                "unknown field `owner`, expected `slug` or `name`",
                "unknown field …, expected `slug` or `name`",
            ),
            (
                "invalid type: string \"sk-garmr-abc\", expected u64",
                "invalid type: string …, expected u64",
            ),
            (
                "invalid type: string \"AAA\\\"leak\", expected u64",
                "invalid type: string …, expected u64",
            ),
            (
                "unknown variant `AAA`leak`, expected `daily`",
                "unknown variant …, expected `daily`",
            ),
            ("unknown variant `hunter`", "unknown variant …"),
            ("no quotes at all", "no quotes at all"),
        ];

        for (message, expected) in cases {
            // Act + Assert
            assert_eq!(redact(message), expected, "{message}");
        }
    }

    #[test]
    fn the_line_is_counted_from_one() {
        // Arrange
        let source = "a = 1\nb = 2\nc = = 3\n";
        let error = toml::from_str::<toml::Value>(source).expect_err("must fail");

        // Act
        let redacted = RedactedParseError::new(source, &error);

        // Assert
        assert_eq!(redacted.line, 3);
    }
}
