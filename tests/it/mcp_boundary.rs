//! Import-boundary check for `src/mcp/`: MCP code must not import or reference
//! Garmr's billing, pricing or budget-accounting modules (`budget`, `pricing`,
//! `money`, `store::gate`, `store::counters`, `store::ledger`).
//!
//! Runs in both default and `--features mcp` builds so the boundary is enforced
//! even when the `mcp` feature is off.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Single-segment module names forbidden anywhere under `src/mcp/`.
const FORBIDDEN_MODULES: [&str; 3] = ["budget", "pricing", "money"];

/// `store::<submodule>` pairs forbidden anywhere under `src/mcp/`.
const FORBIDDEN_STORE_SUBMODULES: [&str; 3] = ["gate", "counters", "ledger"];

/// One boundary violation found in a Rust source file.
#[derive(Debug, PartialEq, Eq)]
struct Violation {
    file: String,
    line: usize,
    rule: &'static str,
    snippet: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: forbidden reference to `{}`: {}",
            self.file, self.line, self.rule, self.snippet
        )
    }
}

/// Replaces comments (`//`, `/* ... */` including nested) with ASCII spaces
/// while keeping every `\n` and leaving string/char literals intact so `#[path]`
/// string values can still be inspected and comments inside literals are untouched.
fn strip_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Line comment (`//`, `///`, `//!`).
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }

        // Nested block comment (`/* ... */`).
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            out.push_str("  ");
            i += 2;
            let mut depth = 1_usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    out.push_str("  ");
                    i += 2;
                    depth += 1;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    out.push_str("  ");
                    i += 2;
                    depth -= 1;
                } else if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal (`r"..."`, `r#"..."#`, `br"..."`, `cr"..."`).
        if let Some(after_prefix) = raw_string_open(bytes, i) {
            let hashes = after_prefix.hashes;
            out.push_str(&source[i..after_prefix.body_start]);
            i = after_prefix.body_start;
            while i < len {
                if bytes[i] == b'"' && has_n_hashes(bytes, i + 1, hashes) {
                    out.push_str(&source[i..i + 1 + hashes]);
                    i += 1 + hashes;
                    break;
                }
                let ch = source[i..].chars().next().expect("valid UTF-8");
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }

        // Normal string literal (`"..."`, `b"..."`, `c"..."`).
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push('\\');
                    let ch = source[i + 1..].chars().next().expect("valid UTF-8");
                    out.push(ch);
                    i += 1 + ch.len_utf8();
                } else if bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    break;
                } else {
                    let ch = source[i..].chars().next().expect("valid UTF-8");
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            continue;
        }

        // Character literal (`'a'`, `'\n'`, `'\''`), without swallowing lifetimes (`'a`).
        if bytes[i] == b'\''
            && let Some(end) = char_literal_end(source, i)
        {
            out.push_str(&source[i..end]);
            i = end;
            continue;
        }

        // Preserve any non-comment character verbatim.
        let ch = source[i..].chars().next().expect("valid UTF-8");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

struct RawOpen {
    hashes: usize,
    body_start: usize,
}

fn raw_string_open(bytes: &[u8], start: usize) -> Option<RawOpen> {
    // Only treat `r`/`br`/`cr` as a raw string when not continuing an identifier.
    if start > 0 && is_ident_continue(bytes[start - 1]) {
        return None;
    }
    let r_pos = match bytes[start] {
        b'r' => start,
        b'b' | b'c' if start + 1 < bytes.len() && bytes[start + 1] == b'r' => start + 1,
        _ => return None,
    };
    let mut j = r_pos + 1;
    let mut hashes = 0;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'"' {
        Some(RawOpen {
            hashes,
            body_start: j + 1,
        })
    } else {
        None
    }
}

fn has_n_hashes(bytes: &[u8], start: usize, n: usize) -> bool {
    start + n <= bytes.len() && bytes[start..start + n].iter().all(|&b| b == b'#')
}

fn char_literal_end(source: &str, start: usize) -> Option<usize> {
    let rest = &source[start + 1..];
    if let Some(after_slash) = rest.strip_prefix('\\') {
        // Escaped char literal ends at the next unescaped `'`.
        let mut chars = after_slash.char_indices();
        let (_, escaped) = chars.next()?;
        let _ = escaped;
        for (offset, ch) in chars {
            if ch == '\'' {
                return Some(start + 2 + offset + 1);
            }
            if ch == '\n' {
                return None;
            }
        }
        None
    } else {
        let mut chars = rest.char_indices();
        let (_, ch) = chars.next()?;
        if ch == '\'' || ch == '\n' {
            return None;
        }
        let (next_offset, closing) = chars.next()?;
        if closing == '\'' {
            Some(start + 1 + next_offset + 1)
        } else {
            None
        }
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident {
        name: String,
        raw: bool,
    },
    /// Raw text inside a plain string literal (`"..."` or `r#"..."#`).
    /// Byte and C string literals (`b"..."`, `br"..."`, `c"..."`, `cr"..."`)
    /// are tokenized as `Other` so they cannot satisfy `#[path = "..."]`.
    StringLit(String),
    ColonColon,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Hash,
    Bang,
    Eq,
    Star,
    Dollar,
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: usize,
}

fn tokenize(stripped: &str) -> Vec<Token> {
    let bytes = stripped.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut line = 1_usize;
    let mut i = 0;

    while i < len {
        // Raw string literal (`r"..."`, `r#"..."#`, `br"..."`, `cr"..."`).
        if let Some(after_prefix) = raw_string_open(bytes, i) {
            let is_plain_str = bytes[i] == b'r';
            let start_line = line;
            let body_start = after_prefix.body_start;
            let hashes = after_prefix.hashes;
            i = body_start;
            let mut body_end = len;
            while i < len {
                if bytes[i] == b'"' && has_n_hashes(bytes, i + 1, hashes) {
                    body_end = i;
                    i += 1 + hashes;
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            tokens.push(Token {
                kind: if is_plain_str {
                    TokenKind::StringLit(stripped[body_start..body_end].to_owned())
                } else {
                    TokenKind::Other
                },
                line: start_line,
            });
            continue;
        }

        // Byte or C normal string literal (`b"..."`, `c"..."`).
        if matches!(bytes[i], b'b' | b'c')
            && (i == 0 || !is_ident_continue(bytes[i - 1]))
            && i + 1 < len
            && bytes[i + 1] == b'"'
        {
            let start_line = line;
            i += 2;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Other,
                line: start_line,
            });
            continue;
        }

        // Plain normal string literal (`"..."`).
        if bytes[i] == b'"' {
            let start_line = line;
            let body_start = i + 1;
            i += 1;
            let mut body_end = len;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                } else if bytes[i] == b'"' {
                    body_end = i;
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(stripped[body_start..body_end].to_owned()),
                line: start_line,
            });
            continue;
        }

        // Byte char literal (`b'a'`, `b'\''`).
        if bytes[i] == b'b'
            && (i == 0 || !is_ident_continue(bytes[i - 1]))
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && let Some(end) = char_literal_end(stripped, i + 1)
        {
            let start_line = line;
            line += bytes[i..end].iter().filter(|&&b| b == b'\n').count();
            i = end;
            tokens.push(Token {
                kind: TokenKind::Other,
                line: start_line,
            });
            continue;
        }

        // Char literal (`'a'`, `'\n'`, `'\''`), without swallowing lifetimes (`'a`).
        if bytes[i] == b'\''
            && let Some(end) = char_literal_end(stripped, i)
        {
            let start_line = line;
            line += bytes[i..end].iter().filter(|&&b| b == b'\n').count();
            i = end;
            tokens.push(Token {
                kind: TokenKind::Other,
                line: start_line,
            });
            continue;
        }

        // Raw identifier (`r#ident`).
        if bytes[i] == b'r'
            && (i == 0 || !is_ident_continue(bytes[i - 1]))
            && i + 2 < len
            && bytes[i + 1] == b'#'
            && is_ident_start(bytes[i + 2])
        {
            let start = i + 2;
            i = start + 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident {
                    name: stripped[start..i].to_owned(),
                    raw: true,
                },
                line,
            });
            continue;
        }

        match bytes[i] {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b':' if i + 1 < len && bytes[i + 1] == b':' => {
                tokens.push(Token {
                    kind: TokenKind::ColonColon,
                    line,
                });
                i += 2;
            }
            b'{' => {
                tokens.push(Token {
                    kind: TokenKind::LBrace,
                    line,
                });
                i += 1;
            }
            b'}' => {
                tokens.push(Token {
                    kind: TokenKind::RBrace,
                    line,
                });
                i += 1;
            }
            b'[' => {
                tokens.push(Token {
                    kind: TokenKind::LBracket,
                    line,
                });
                i += 1;
            }
            b']' => {
                tokens.push(Token {
                    kind: TokenKind::RBracket,
                    line,
                });
                i += 1;
            }
            b',' => {
                tokens.push(Token {
                    kind: TokenKind::Comma,
                    line,
                });
                i += 1;
            }
            b';' => {
                tokens.push(Token {
                    kind: TokenKind::Semi,
                    line,
                });
                i += 1;
            }
            b'#' => {
                tokens.push(Token {
                    kind: TokenKind::Hash,
                    line,
                });
                i += 1;
            }
            b'!' => {
                tokens.push(Token {
                    kind: TokenKind::Bang,
                    line,
                });
                i += 1;
            }
            b'=' => {
                tokens.push(Token {
                    kind: TokenKind::Eq,
                    line,
                });
                i += 1;
            }
            b'*' => {
                tokens.push(Token {
                    kind: TokenKind::Star,
                    line,
                });
                i += 1;
            }
            b'$' => {
                tokens.push(Token {
                    kind: TokenKind::Dollar,
                    line,
                });
                i += 1;
            }
            b if is_ident_start(b) => {
                let start = i;
                i += 1;
                while i < len && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                tokens.push(Token {
                    kind: TokenKind::Ident {
                        name: stripped[start..i].to_owned(),
                        raw: false,
                    },
                    line,
                });
            }
            _ => {
                let ch = stripped[i..].chars().next().expect("valid UTF-8");
                tokens.push(Token {
                    kind: TokenKind::Other,
                    line,
                });
                i += ch.len_utf8();
            }
        }
    }

    tokens
}

/// Returns `true` only for a plain single-segment sibling `.rs` filename such as
/// `"grants_tests.rs"`. Any path separator, parent traversal (`..`), leading dot,
/// escape sequence, or non-`.rs` extension is refused so `#[path = "..."]`
/// cannot reach outside `src/mcp/`.
fn is_safe_sibling_rs_filename(value: &str) -> bool {
    value.ends_with(".rs")
        && value.len() > 3
        && !value.starts_with('.')
        && !value.contains("..")
        && !value.contains('/')
        && !value.contains('\\')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Checks an attribute body (`#[...]` or `#![...]`) for any `path` attribute
/// whose target is not a plain single-segment sibling `.rs` string literal.
fn check_attribute_for_path(
    file: &str,
    lines: &[&str],
    attr_tokens: &[Token],
    violations: &mut Vec<Violation>,
) {
    for (k, tok) in attr_tokens.iter().enumerate() {
        let TokenKind::Ident { name, .. } = &tok.kind else {
            continue;
        };
        if name != "path" {
            continue;
        }
        let at_item_start = k == 0
            || matches!(
                attr_tokens[k - 1].kind,
                TokenKind::Comma | TokenKind::ColonColon | TokenKind::Other
            );
        if !at_item_start {
            continue;
        }

        let is_valid = if k + 1 < attr_tokens.len() && attr_tokens[k + 1].kind == TokenKind::Eq {
            let value_ok = matches!(
                attr_tokens.get(k + 2).map(|t| &t.kind),
                Some(TokenKind::StringLit(val)) if is_safe_sibling_rs_filename(val)
            );
            let tail_ok = matches!(
                attr_tokens.get(k + 3).map(|t| &t.kind),
                None | Some(TokenKind::Comma | TokenKind::Other)
            );
            value_ok && tail_ok
        } else {
            // Bare `#[path]` or `#[path(...)]` at the top of an attribute is not a safe sibling literal.
            k != 0
        };

        if !is_valid {
            violations.push(Violation {
                file: file.to_owned(),
                line: tok.line,
                rule: "#[path]",
                snippet: lines
                    .get(tok.line - 1)
                    .copied()
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
            });
        }
    }
}

/// Checks whether a parsed `use` path hits any forbidden module, `store`
/// wildcard/bare/alias import, `store::{gate, counters, ledger}` submodule,
/// or macro metavariable (`$`).
fn forbidden_in_path(segments: &[(String, usize)]) -> Option<(&'static str, usize)> {
    // Reject `$` metavariables inside `use` trees (e.g. `use crate::$x::...`).
    if let Some((_, line)) = segments.iter().find(|(seg, _)| seg == "$") {
        return Some(("macro metavariable in use", *line));
    }

    // Check `store::{gate, counters, ledger, *, self}` first so the message is specific.
    for pair in segments.windows(2) {
        if pair[0].0 == "store" {
            for &sub in &FORBIDDEN_STORE_SUBMODULES {
                if pair[1].0 == sub {
                    return Some((store_rule(sub), pair[1].1));
                }
            }
            if pair[1].0 == "*" {
                return Some(("store::*", pair[1].1));
            }
            if pair[1].0 == "self" {
                return Some(("store", pair[1].1));
            }
        }
    }

    // Reject bare `use ...::store;` or `use ...::store as ...;` (require explicit item imports).
    if let Some((last, line)) = segments.last()
        && last == "store"
    {
        return Some(("store", *line));
    }

    // Check top-level / crate-rooted forbidden modules (`budget`, `pricing`, `money`).
    let first_non_root = segments
        .iter()
        .find(|(seg, _)| !matches!(seg.as_str(), "crate" | "super" | "self" | "garmr"));
    if let Some((seg, line)) = first_non_root {
        for &module in &FORBIDDEN_MODULES {
            if seg == module {
                return Some((module, *line));
            }
        }
    }

    None
}

fn store_rule(sub: &str) -> &'static str {
    match sub {
        "gate" => "store::gate",
        "counters" => "store::counters",
        "ledger" => "store::ledger",
        _ => unreachable!("unexpected store submodule: {sub}"),
    }
}

/// Expands a Rust `use` tree (after the `use` keyword) into full segment paths.
fn parse_use_tree(
    tokens: &[Token],
    pos: &mut usize,
    prefix: &[(String, usize)],
    out: &mut Vec<Vec<(String, usize)>>,
) {
    let mut current = prefix.to_vec();

    while *pos < tokens.len() {
        match &tokens[*pos].kind {
            TokenKind::ColonColon => {
                *pos += 1;
            }
            TokenKind::Ident { name, raw: false } if name == "as" => {
                // Skip `as <alias>` up to `,`, `}`, or `;`.
                *pos += 1;
                while *pos < tokens.len()
                    && !matches!(
                        tokens[*pos].kind,
                        TokenKind::Comma | TokenKind::RBrace | TokenKind::Semi
                    )
                {
                    *pos += 1;
                }
                break;
            }
            TokenKind::Ident { name, .. } => {
                current.push((name.clone(), tokens[*pos].line));
                *pos += 1;
            }
            TokenKind::Star => {
                current.push(("*".to_owned(), tokens[*pos].line));
                *pos += 1;
            }
            TokenKind::Dollar => {
                current.push(("$".to_owned(), tokens[*pos].line));
                *pos += 1;
            }
            TokenKind::LBrace => {
                *pos += 1;
                while *pos < tokens.len() && tokens[*pos].kind != TokenKind::RBrace {
                    if tokens[*pos].kind == TokenKind::Comma {
                        *pos += 1;
                        continue;
                    }
                    parse_use_tree(tokens, pos, &current, out);
                    if *pos < tokens.len() && tokens[*pos].kind == TokenKind::Comma {
                        *pos += 1;
                    }
                }
                if *pos < tokens.len() && tokens[*pos].kind == TokenKind::RBrace {
                    *pos += 1;
                }
                return;
            }
            TokenKind::Comma | TokenKind::RBrace | TokenKind::Semi => {
                break;
            }
            _ => {
                *pos += 1;
            }
        }
    }

    if !current.is_empty() {
        out.push(current);
    }
}

/// Scans a single Rust source string for forbidden imports, attributes,
/// include macros, `extern crate`, or inline path references.
fn scan_source(file: &str, source: &str) -> Vec<Violation> {
    let lines: Vec<&str> = source.lines().collect();
    let stripped = strip_comments(source);
    let tokens = tokenize(&stripped);
    let mut violations = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        // 0. Inspect `#[...]` and `#![...]` attributes for `#[path = "..."]`.
        // Do not skip past the attribute body so `#[doc = include_str!(...)]`
        // is still caught by the `include!*` check below.
        if tokens[i].kind == TokenKind::Hash {
            let body_start = if i + 1 < tokens.len() && tokens[i + 1].kind == TokenKind::LBracket {
                Some(i + 2)
            } else if i + 2 < tokens.len()
                && tokens[i + 1].kind == TokenKind::Bang
                && tokens[i + 2].kind == TokenKind::LBracket
            {
                Some(i + 3)
            } else {
                None
            };
            if let Some(start) = body_start {
                let mut depth = 1_usize;
                let mut end = start;
                while end < tokens.len() && depth > 0 {
                    match tokens[end].kind {
                        TokenKind::LBracket => depth += 1,
                        TokenKind::RBracket => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        end += 1;
                    }
                }
                check_attribute_for_path(file, &lines, &tokens[start..end], &mut violations);
            }
            i += 1;
            continue;
        }

        // 1. Refuse `include!`, `include_str!`, and `include_bytes!` anywhere
        //    under `src/mcp/` (including qualified forms like `core::include!`).
        if let TokenKind::Ident { name, .. } = &tokens[i].kind
            && i + 1 < tokens.len()
            && tokens[i + 1].kind == TokenKind::Bang
            && let Some(rule) = match name.as_str() {
                "include" => Some("include!"),
                "include_str" => Some("include_str!"),
                "include_bytes" => Some("include_bytes!"),
                _ => None,
            }
        {
            let line = tokens[i].line;
            violations.push(Violation {
                file: file.to_owned(),
                line,
                rule,
                snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
            });
            i += 2;
            continue;
        }

        // 2. Refuse `extern crate` anywhere under `src/mcp/`.
        if matches!(&tokens[i].kind, TokenKind::Ident { name, raw: false } if name == "extern")
            && i + 1 < tokens.len()
            && matches!(&tokens[i + 1].kind, TokenKind::Ident { name, raw: false } if name == "crate")
        {
            let line = tokens[i].line;
            violations.push(Violation {
                file: file.to_owned(),
                line,
                rule: "extern crate",
                snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
            });
            i += 2;
            continue;
        }

        // 3. Inspect every `use ...;` statement (including grouped/multiline trees).
        if matches!(&tokens[i].kind, TokenKind::Ident { name, raw: false } if name == "use") {
            i += 1;
            let mut paths = Vec::new();
            parse_use_tree(&tokens, &mut i, &[], &mut paths);
            if i < tokens.len() && tokens[i].kind == TokenKind::Semi {
                i += 1;
            }
            for path in paths {
                if let Some((rule, line)) = forbidden_in_path(&path) {
                    violations.push(Violation {
                        file: file.to_owned(),
                        line,
                        rule,
                        snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
                    });
                }
            }
            continue;
        }

        // 4. Inspect inline path references (`crate::budget::...`, `store::gate::...`, etc.).
        if let TokenKind::Ident { name, .. } = &tokens[i].kind {
            // `store :: (gate | counters | ledger)`
            if name == "store"
                && i + 2 < tokens.len()
                && tokens[i + 1].kind == TokenKind::ColonColon
                && let TokenKind::Ident { name: sub, .. } = &tokens[i + 2].kind
                && FORBIDDEN_STORE_SUBMODULES.contains(&sub.as_str())
            {
                let line = tokens[i + 2].line;
                violations.push(Violation {
                    file: file.to_owned(),
                    line,
                    rule: store_rule(sub),
                    snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
                });
                i += 3;
                continue;
            }

            // `(crate | super | garmr) :: (budget | pricing | money)`
            if matches!(name.as_str(), "crate" | "super" | "garmr")
                && i + 2 < tokens.len()
                && tokens[i + 1].kind == TokenKind::ColonColon
                && let TokenKind::Ident { name: next, .. } = &tokens[i + 2].kind
                && let Some(&rule) = FORBIDDEN_MODULES.iter().find(|&&m| m == next)
            {
                let line = tokens[i + 2].line;
                violations.push(Violation {
                    file: file.to_owned(),
                    line,
                    rule,
                    snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
                });
                i += 3;
                continue;
            }

            // Bare `(budget | pricing | money) :: ...`
            if let Some(&rule) = FORBIDDEN_MODULES.iter().find(|&&m| m == name)
                && i + 1 < tokens.len()
                && tokens[i + 1].kind == TokenKind::ColonColon
            {
                let line = tokens[i].line;
                violations.push(Violation {
                    file: file.to_owned(),
                    line,
                    rule,
                    snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
                });
                i += 2;
                continue;
            }

            // Bare `(gate | counters | ledger) :: ...`
            if FORBIDDEN_STORE_SUBMODULES.contains(&name.as_str())
                && i + 1 < tokens.len()
                && tokens[i + 1].kind == TokenKind::ColonColon
            {
                let line = tokens[i].line;
                violations.push(Violation {
                    file: file.to_owned(),
                    line,
                    rule: store_rule(name),
                    snippet: lines.get(line - 1).copied().unwrap_or("").trim().to_owned(),
                });
                i += 2;
                continue;
            }
        }

        i += 1;
    }

    violations
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Scans every `.rs` file under `dir`, returning `Err` if zero `.rs` files
/// exist (so an empty or moved directory cannot silently pass).
fn scan_dir(root: &Path, dir: &Path) -> Result<Vec<Violation>, String> {
    let mut files = Vec::new();
    collect_rs_files(dir, &mut files);
    if files.is_empty() {
        return Err(format!(
            "expected at least one .rs file under {}",
            dir.display()
        ));
    }

    let mut violations = Vec::new();
    for path in &files {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();
        let source =
            fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        violations.extend(scan_source(&rel, &source));
    }
    Ok(violations)
}

#[test]
fn src_mcp_does_not_import_or_reference_accounting_modules() {
    // Arrange
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mcp_dir = root.join("src/mcp");

    // Act
    let violations = scan_dir(root, &mcp_dir).unwrap_or_else(|msg| panic!("{msg}"));

    // Assert
    assert!(
        violations.is_empty(),
        "src/mcp/ must not import or reference budget, pricing, money, store::gate, \
         store::counters or store::ledger:\n{}",
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn detector_catches_all_six_forbidden_imports() {
    // Arrange: one source snippet per forbidden module/submodule, in both
    // `use` statements (direct and grouped) and inline qualified paths.
    let cases = [
        ("budget", "use crate::budget::BudgetGate;\n"),
        ("pricing", "use crate::pricing::PriceBook;\n"),
        ("money", "use crate::money::Micros;\n"),
        ("store::gate", "use crate::store::gate::PgBudgetGate;\n"),
        ("store::counters", "use crate::store::counters::Counters;\n"),
        ("store::ledger", "use crate::store::ledger::LedgerSink;\n"),
        ("budget", "use crate::{identity, budget};\n"),
        ("pricing", "use super::pricing::Catalog;\n"),
        ("money", "fn f() { let _ = crate::money::Micros::ZERO; }\n"),
        (
            "store::gate",
            "use crate::store::{\n    PgStore,\n    gate::plan,\n};\n",
        ),
        (
            "store::counters",
            "fn f() { let _ = crate::store::counters::Counters; }\n",
        ),
        (
            "store::ledger",
            "use crate::store::{ledger as l, PgStore};\n",
        ),
    ];

    for (expected_rule, snippet) in cases {
        // Act
        let violations = scan_source("src/mcp/fake.rs", snippet);

        // Assert
        assert_eq!(
            violations.len(),
            1,
            "expected 1 violation for `{expected_rule}` in:\n{snippet}\ngot: {violations:?}"
        );
        assert_eq!(violations[0].rule, expected_rule);
        assert_eq!(violations[0].file, "src/mcp/fake.rs");
        assert!(violations[0].line >= 1);
    }
}

#[test]
fn detector_ignores_comments_strings_and_unrelated_identifiers() {
    // Arrange
    let source = r##"
//! Module doc mentioning crate::budget, crate::pricing, crate::money,
//! crate::store::gate, crate::store::counters and crate::store::ledger.

// use crate::budget::BudgetGate;
/*
 * use crate::store::gate::PgBudgetGate;
 * /* nested comment: use crate::money::Micros; */
 */

use crate::identity::Identity;
use crate::store::PgStore;

fn allowed<'a>(budget_id: &'a str) -> &'a str {
    let _msg = "crate::pricing::PriceBook // not a comment";
    let _raw = r#"use crate::store::ledger::LedgerSink;"#;
    let _slash = '/';
    let _store_gateway = "store::gateway";
    budget_id
}
"##;

    // Act
    let violations = scan_source("src/mcp/clean.rs", source);

    // Assert
    assert!(
        violations.is_empty(),
        "comments, strings and unrelated identifiers must not trigger: {violations:?}"
    );
}

#[test]
fn detector_catches_path_attr_include_extern_store_glob_and_macro_bypasses() {
    // Arrange: bypass vectors identified in review.
    let cases = [
        ("#[path]", "#[path = \"../budget/mod.rs\"]\nmod escaped;\n"),
        ("#[path]", "#![path = \"/etc/passwd\"]\n"),
        (
            "#[path]",
            "#[path = concat!(\"../\", \"budget/mod.rs\")]\nmod escaped;\n",
        ),
        (
            "#[path]",
            "#[cfg_attr(test, path = \"../budget/mod.rs\")]\nmod escaped;\n",
        ),
        ("include!", "include!(\"../money.rs\");\n"),
        ("include!", "core::include!(\"../money.rs\");\n"),
        (
            "include_str!",
            "const S: &str = include_str!(\"../budget/mod.rs\");\n",
        ),
        (
            "include_str!",
            "const S: &str = std::include_str!(\"../budget/mod.rs\");\n",
        ),
        (
            "include_bytes!",
            "const B: &[u8] = include_bytes!(\"../store/ledger.rs\");\n",
        ),
        (
            "extern crate",
            "extern crate self as g;\nuse g::budget::X;\n",
        ),
        ("store::*", "use crate::store::*;\n"),
        ("store", "use crate::store;\n"),
        ("store", "use crate::store as s;\n"),
        ("store", "use crate::store::{self};\n"),
        (
            "macro metavariable in use",
            "macro_rules! m { ($x:ident) => { use crate::$x::BudgetGate; }; }\n",
        ),
        ("store::gate", "fn f() { let _ = gate::plan; }\n"),
        (
            "store::counters",
            "fn f() { let _ = counters::Counters; }\n",
        ),
        ("store::ledger", "fn f() { let _ = ledger::LedgerSink; }\n"),
    ];

    for (expected_rule, snippet) in cases {
        // Act
        let violations = scan_source("src/mcp/bypass.rs", snippet);

        // Assert
        assert!(
            violations.iter().any(|v| v.rule == expected_rule),
            "expected a `{expected_rule}` violation in:\n{snippet}\ngot: {violations:?}"
        );
    }
}

#[test]
fn detector_allows_sibling_path_attr_and_literals_mentioning_macros() {
    // Arrange
    let source = r##"
#[cfg(test)]
#[path = "grants_tests.rs"]
mod tests;

fn strings_are_not_code() {
    let _a = "include!(\"../money.rs\")";
    let _b = "#[path = \"../budget/mod.rs\"]";
    let _c = "extern crate self as g;";
}
"##;

    // Act
    let violations = scan_source("src/mcp/grants.rs", source);

    // Assert
    assert!(
        violations.is_empty(),
        "sibling #[path] and string literals must not trigger: {violations:?}"
    );
}

#[test]
fn directory_scan_fails_when_no_rs_files_are_present() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Arrange
    let path =
        std::env::temp_dir().join(format!("garmr-mcp-boundary-empty-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&path).expect("create empty tempdir");
    let guard = TempDir(path);

    // Act
    let result = scan_dir(&guard.0, &guard.0);

    // Assert
    let err = result.expect_err("scanning an empty directory must fail");
    assert!(
        err.contains("expected at least one .rs file"),
        "unexpected error message: {err}"
    );
}
