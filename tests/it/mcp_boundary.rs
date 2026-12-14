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

/// Replaces comments (`//`, `/* ... */` including nested) and string/char
/// literal contents with ASCII spaces while keeping every `\n` so 1-based line
/// numbers stay exact.
fn strip_comments_and_literals(source: &str) -> String {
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
            for _ in i..after_prefix.body_start {
                out.push(' ');
            }
            i = after_prefix.body_start;
            while i < len {
                if bytes[i] == b'"' && has_n_hashes(bytes, i + 1, hashes) {
                    for _ in 0..=hashes {
                        out.push(' ');
                    }
                    i += 1 + hashes;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += 1;
            }
            continue;
        }

        // Normal string literal (`"..."`, `b"..."`, `c"..."`).
        if bytes[i] == b'"' {
            out.push(' ');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(' ');
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                    i += 2;
                } else if bytes[i] == b'"' {
                    out.push(' ');
                    i += 1;
                    break;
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

        // Character literal (`'a'`, `'\n'`, `'\''`), without swallowing lifetimes (`'a`).
        if bytes[i] == b'\''
            && let Some(end) = char_literal_end(source, i)
        {
            for b in &bytes[i..end] {
                out.push(if *b == b'\n' { '\n' } else { ' ' });
            }
            i = end;
            continue;
        }

        // Preserve any non-comment, non-literal character verbatim.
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
    Ident(String),
    ColonColon,
    LBrace,
    RBrace,
    Comma,
    Semi,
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
            b if is_ident_start(b) => {
                let start = i;
                i += 1;
                while i < len && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                tokens.push(Token {
                    kind: TokenKind::Ident(stripped[start..i].to_owned()),
                    line,
                });
            }
            _ => {
                tokens.push(Token {
                    kind: TokenKind::Other,
                    line,
                });
                i += 1;
            }
        }
    }

    tokens
}

/// Checks whether a parsed `use` path hits any forbidden module or `store::*`
/// submodule, returning the matched rule name and the offending token's line.
fn forbidden_in_path(segments: &[(String, usize)]) -> Option<(&'static str, usize)> {
    // Check `store::{gate, counters, ledger}` first so the message is specific.
    for pair in segments.windows(2) {
        if pair[0].0 == "store" {
            for &sub in &FORBIDDEN_STORE_SUBMODULES {
                if pair[1].0 == sub {
                    return Some((store_rule(sub), pair[1].1));
                }
            }
        }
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
            TokenKind::Ident(name) if name == "as" => {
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
            TokenKind::Ident(name) => {
                current.push((name.clone(), tokens[*pos].line));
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
            TokenKind::Other => {
                // Glob `*` or other punctuation inside a use tree.
                *pos += 1;
            }
        }
    }

    if !current.is_empty() {
        out.push(current);
    }
}

/// Scans a single Rust source string for forbidden imports or path references.
fn scan_source(file: &str, source: &str) -> Vec<Violation> {
    let lines: Vec<&str> = source.lines().collect();
    let stripped = strip_comments_and_literals(source);
    let tokens = tokenize(&stripped);
    let mut violations = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        // 1. Inspect every `use ...;` statement (including grouped/multiline trees).
        if matches!(&tokens[i].kind, TokenKind::Ident(name) if name == "use") {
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

        // 2. Inspect inline path references (`crate::budget::...`, `store::gate::...`, etc.).
        if let TokenKind::Ident(name) = &tokens[i].kind {
            // `store :: (gate | counters | ledger)`
            if name == "store"
                && i + 2 < tokens.len()
                && tokens[i + 1].kind == TokenKind::ColonColon
                && let TokenKind::Ident(sub) = &tokens[i + 2].kind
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
                && let TokenKind::Ident(next) = &tokens[i + 2].kind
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

#[test]
fn src_mcp_does_not_import_or_reference_accounting_modules() {
    // Arrange
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mcp_dir = root.join("src/mcp");
    let mut files = Vec::new();
    collect_rs_files(&mcp_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected at least one .rs file under {}",
        mcp_dir.display()
    );

    // Act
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
