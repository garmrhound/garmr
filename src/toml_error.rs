//! TOML parse errors with every value from the file removed.
//!
//! The `toml` crate's error quotes the offending source line and value. In a
//! config or seed file that could be a pasted key, so callers keep only the
//! line number and a redacted message.

use crate::alias::DEPRECATED_SPELLINGS;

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
        .map_or_else(String::new, |at| expected_tail(&message[start + at..]));
    format!("{}…{expected}", &message[..start])
}

/// `tail` (`, expected …`), with deprecated spellings left out when it is
/// serde's list of names. serde builds the list from every field or variant
/// it accepts, aliases included, so without this an error would offer the
/// old names. A tail that isn't such a list (`, expected u64`) stays as is.
fn expected_tail(tail: &str) -> String {
    let Some(names) = tail.strip_prefix(", expected ").and_then(listed_names) else {
        return tail.to_owned();
    };
    let kept: Vec<&str> = names
        .into_iter()
        .filter(|name| !DEPRECATED_SPELLINGS.contains(name))
        .collect();
    // serde's own three shapes.
    match kept.as_slice() {
        [] => String::new(),
        [only] => format!(", expected `{only}`"),
        [first, second] => format!(", expected `{first}` or `{second}`"),
        many => format!(", expected one of `{}`", many.join("`, `")),
    }
}

/// The names in serde's "expected" list (`` `a` ``, `` `a` or `b` `` or
/// `` one of `a`, `b`, `c` ``), without their backticks; `None` for any
/// other text.
fn listed_names(list: &str) -> Option<Vec<&str>> {
    let items: Vec<&str> = match list.strip_prefix("one of ") {
        Some(many) => many.split(", ").collect(),
        None => list.split(" or ").collect(),
    };
    items
        .into_iter()
        .map(|item| {
            item.strip_prefix('`')
                .and_then(|item| item.strip_suffix('`'))
                .filter(|name| !name.contains('`'))
        })
        .collect()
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
    fn deprecated_spellings_are_filtered_out_of_the_expected_tail() {
        // Arrange: serde lists every accepted name, aliases included, in its
        // three shapes.
        let cases = [
            (
                "unknown field `owner`, expected one of `server`, `upstream`, `providers`",
                "unknown field …, expected `server` or `providers`",
            ),
            (
                "unknown field `owner`, expected one of `a`, `per_developer`, `b`, `c`",
                "unknown field …, expected one of `a`, `b`, `c`",
            ),
            (
                "unknown field `owner`, expected `slug` or `developer`",
                "unknown field …, expected `slug`",
            ),
            (
                "unknown variant `AAA`, expected one of `team_default_developer`, `org`, `team`",
                "unknown variant …, expected `org` or `team`",
            ),
            (
                "unknown field `owner`, expected one of `on_unknown_model`, `charge_reservation`",
                "unknown field …",
            ),
            (
                "unknown field `owner`, expected `developers`",
                "unknown field …",
            ),
        ];

        for (message, expected) in cases {
            // Act + Assert
            assert_eq!(redact(message), expected, "{message}");
        }
    }

    #[test]
    fn a_tail_without_deprecated_spellings_is_left_as_serde_wrote_it() {
        // Arrange
        let cases = [
            "unknown field …, expected `a`",
            "unknown field …, expected `a` or `b`",
            "unknown field …, expected one of `a`, `b`, `c`",
            // Names that merely contain a deprecated spelling stay.
            "unknown field …, expected `developer_id` or `upstream_url`",
        ];

        for expected in cases {
            // Act
            let message = expected.replacen('…', "`owner`", 1);

            // Assert
            assert_eq!(redact(&message), expected, "{message}");
        }
    }

    #[test]
    fn a_tail_that_is_not_a_list_of_names_is_left_alone() {
        // Arrange: a type name, and a value that happens to say "expected".
        let message = "invalid type: string \"developer, expected `upstream`\", expected u64";

        // Act
        let redacted = redact(message);

        // Assert
        assert_eq!(redacted, "invalid type: string …, expected u64");
    }

    #[test]
    fn a_real_unknown_field_error_lists_no_deprecated_spelling() {
        // Arrange
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Table {
            per_member: Option<bool>,
            per_developer: Option<bool>,
        }
        let source = "per_developr = true\n";
        let error = toml::from_str::<Table>(source).expect_err("must fail");

        // Act
        let redacted = RedactedParseError::new(source, &error);

        // Assert
        assert_eq!(redacted.message, "unknown field …, expected `per_member`");
        assert!(!redacted.message.contains("per_developer"));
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
