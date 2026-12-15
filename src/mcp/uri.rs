//! Resource URI normalisation, refusal checks, grant matching and template
//! filtering for the MCP gateway (ADR 0009, section 3).
//!
//! Normalisation follows RFC 3986 section 6.2.2 (syntax-based): lower-case
//! scheme and host, upper-case hex digits in percent-encodings, and
//! percent-encoded unreserved characters decoded. Refusals are judged on both
//! the raw URI as sent and the normalised form so neither a double encoding
//! revealed by normalisation nor a flaw in the normaliser can slip through.

/// Why a resource URI or grant pattern was refused. Never echoes the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    /// The URI could not be parsed as an RFC 3986 URI.
    #[error("resource URI is unreadable or invalid")]
    Unreadable,
    /// A dot segment in the path (`.` or `..`, plain or percent-encoded, or
    /// any segment made only of dots and `%20` with at least one dot, before
    /// its first `;` or `%3B`) or a query/fragment piece (split on `/`, `\`,
    /// `?`, `&`, `=`, `;`, or `%3B`) made only of dots and spaces (`%20` or
    /// `+`) with two or more dots.
    #[error("resource URI contains a dot segment")]
    DotSegment,
    /// An empty segment (`//`) appeared inside the path.
    #[error("resource URI contains an empty path segment")]
    EmptySegment,
    /// An encoded `/` (`%2F`) or `\` (`%5C`) appeared anywhere in the URI.
    #[error("resource URI contains an encoded slash")]
    EncodedSlash,
    /// A double percent-encoding (`%25` followed by two hex digits) appeared
    /// anywhere in the URI.
    #[error("resource URI contains a double percent-encoding")]
    DoubleEncoding,
    /// A disallowed percent-encoding (`%00`–`%1F`, `%7F`, `%C0`, or `%C1`)
    /// appeared anywhere in the URI.
    #[error("resource URI contains a disallowed percent-encoding")]
    DisallowedEncoding,
}

impl UriError {
    /// Machine-readable rule name for decision records.
    #[must_use]
    pub const fn rule(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::DotSegment => "dot_segment",
            Self::EmptySegment => "empty_segment",
            Self::EncodedSlash => "encoded_slash",
            Self::DoubleEncoding => "double_encoding",
            Self::DisallowedEncoding => "disallowed_encoding",
        }
    }
}

/// A validated resource URI. Keeps the client's spelling verbatim for
/// forwarding alongside the RFC 3986 section 6.2.2 normalised form used for
/// grant matching.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceUri {
    as_sent: String,
    normalised: String,
    has_authority: bool,
}

impl ResourceUri {
    /// Validates and normalises a resource URI.
    ///
    /// # Errors
    /// Returns [`UriError`] if either the raw URI or its normalised form holds
    /// a refused shape, or if the input is not a valid RFC 3986 URI.
    pub fn parse(raw: &str) -> Result<Self, UriError> {
        let norm = validate_and_normalise(raw)?;
        Ok(Self {
            as_sent: raw.to_owned(),
            normalised: norm.text,
            has_authority: norm.has_authority,
        })
    }

    /// The client's URI verbatim, for forwarding to the upstream server.
    #[must_use]
    pub fn as_sent(&self) -> &str {
        &self.as_sent
    }

    /// The RFC 3986 section 6.2.2 normalised URI, for grant matching.
    #[must_use]
    pub fn normalised(&self) -> &str {
        &self.normalised
    }
}

/// A validated resource grant pattern: either an exact normalised URI or a
/// `/`-ended path prefix (with no query or fragment).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceGrant {
    normalised: String,
    has_authority: bool,
    is_prefix: bool,
}

impl ResourceGrant {
    /// Validates and normalises a resource grant pattern.
    ///
    /// A grant is treated as a prefix only when it has no query or fragment
    /// and its path ends in `/`. A grant with both an empty path and no
    /// non-empty authority (such as `x://` or `x:`) is refused.
    ///
    /// # Errors
    /// Returns [`UriError`] under the same rules as [`ResourceUri::parse`],
    /// or [`UriError::Unreadable`] if the grant has neither a path nor a
    /// non-empty authority.
    pub fn parse(pattern: &str) -> Result<Self, UriError> {
        let norm = validate_and_normalise(pattern)?;
        if norm.path_is_empty && !norm.has_non_empty_authority {
            return Err(UriError::Unreadable);
        }
        let is_prefix = !norm.has_query && !norm.has_fragment && norm.path_ends_with_slash;
        Ok(Self {
            normalised: norm.text,
            has_authority: norm.has_authority,
            is_prefix,
        })
    }

    /// The normalised grant pattern.
    #[must_use]
    pub fn normalised(&self) -> &str {
        &self.normalised
    }

    /// Whether this grant is a `/`-ended prefix rather than an exact URI.
    #[must_use]
    pub const fn is_prefix(&self) -> bool {
        self.is_prefix
    }

    /// Whether `uri` is covered by this grant.
    #[must_use]
    pub fn matches(&self, uri: &ResourceUri) -> bool {
        if self.has_authority != uri.has_authority {
            return false;
        }
        if self.is_prefix {
            uri.normalised().starts_with(self.normalised.as_str())
        } else {
            uri.normalised() == self.normalised
        }
    }

    /// Whether `template` can expand to a URI covered by this grant.
    #[must_use]
    pub fn matches_template(&self, template: &str) -> bool {
        matches_template(self, template)
    }

    /// Whether this grant covers every possible expansion of `template`
    /// (used for `completion/complete`).
    #[must_use]
    pub fn covers_template(&self, template: &str) -> bool {
        covers_template(self, template)
    }
}

/// Whether `template` stays in a filtered `resources/templates/list` answer
/// for a caller holding `grant` (ADR 0009, section 3).
///
/// A template with a variable (`{...}`) stays only if every literal piece
/// (before and after `{...}`) passes the URI refusal checks, its `{...}`
/// expressions are balanced and non-empty, and its normalised fixed prefix
/// (up to the first `{`) has the same authority presence as `grant` and
/// either starts with a granted prefix, a granted prefix starts with it, or a
/// granted exact URI starts with it. A template with no variable can expand
/// only to itself and is matched as a literal URI.
///
/// Known conservative over-refusal: templates whose fixed prefix ends in a
/// leading `.` or `..` immediately before `{` (such as `file:///docs/.{name}`
/// or `file:///docs/..{x}`) are dropped because their fixed prefix fails the
/// dot-segment check.
#[must_use]
pub fn matches_template(grant: &ResourceGrant, template: &str) -> bool {
    let Ok(parsed) = validate_template(template) else {
        return false;
    };
    match parsed {
        ValidatedTemplate::Literal(uri) => grant.matches(&uri),
        ValidatedTemplate::WithVariables(fixed) => {
            if fixed.has_authority != grant.has_authority {
                return false;
            }
            if grant.is_prefix {
                fixed.text.starts_with(grant.normalised.as_str())
                    || grant.normalised.starts_with(fixed.text.as_str())
            } else {
                grant.normalised.starts_with(fixed.text.as_str())
            }
        }
    }
}

/// Whether `grant` covers every possible expansion of `template`, for
/// `completion/complete` on a `ref/resource` template.
///
/// Unlike [`matches_template`], an exact grant or a narrower prefix grant
/// never covers a template with variables: only a `/`-ended prefix grant whose
/// normalised prefix is a prefix of the template's fixed prefix (with matching
/// authority presence and clean post-`{` literals) is accepted.
#[must_use]
pub fn covers_template(grant: &ResourceGrant, template: &str) -> bool {
    let Ok(parsed) = validate_template(template) else {
        return false;
    };
    match parsed {
        ValidatedTemplate::Literal(uri) => grant.matches(&uri),
        ValidatedTemplate::WithVariables(fixed) => {
            fixed.has_authority == grant.has_authority
                && grant.is_prefix
                && fixed.text.starts_with(grant.normalised.as_str())
        }
    }
}

/// [`crate::mcp::grants::ResourceMatcher`] backed by RFC 3986 section 6.2.2
/// normalisation and the refusal checks in this module.
#[derive(Debug, Clone, Copy, Default)]
pub struct UriResourceMatcher;

impl crate::mcp::grants::ResourceMatcher for UriResourceMatcher {
    fn is_admissible_uri(&self, uri: &str) -> bool {
        ResourceUri::parse(uri).is_ok()
    }

    fn is_admissible_template(&self, template: &str) -> bool {
        validate_template(template).is_ok()
    }

    fn matches(&self, grant: &str, uri: &str) -> bool {
        let Ok(parsed_grant) = ResourceGrant::parse(grant) else {
            return false;
        };
        let Ok(parsed_uri) = ResourceUri::parse(uri) else {
            return false;
        };
        parsed_grant.matches(&parsed_uri)
    }

    fn matches_template(&self, grant: &str, template: &str) -> bool {
        let Ok(parsed_grant) = ResourceGrant::parse(grant) else {
            return false;
        };
        parsed_grant.matches_template(template)
    }

    fn covers_template(&self, grant: &str, template: &str) -> bool {
        let Ok(parsed_grant) = ResourceGrant::parse(grant) else {
            return false;
        };
        parsed_grant.covers_template(template)
    }
}

enum ValidatedTemplate {
    Literal(ResourceUri),
    WithVariables(NormalisedUri),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TemplatePart {
    Path,
    Query,
    Fragment,
}

fn validate_template(template: &str) -> Result<ValidatedTemplate, UriError> {
    let Some((raw_prefix, rest)) = template.split_once('{') else {
        return ResourceUri::parse(template).map(ValidatedTemplate::Literal);
    };
    let fixed = validate_and_normalise(raw_prefix)?;
    let start_part = if fixed.has_fragment {
        TemplatePart::Fragment
    } else if fixed.has_query {
        TemplatePart::Query
    } else {
        TemplatePart::Path
    };
    validate_template_tail(rest, start_part)?;
    Ok(ValidatedTemplate::WithVariables(fixed))
}

/// Validates everything after the first `{` in a URI template:
/// - `{...}` expressions must be balanced, non-empty, without nested `{`, and
///   composed of printable ASCII bytes.
/// - Every literal segment between or after `{...}` expressions must pass the
///   same encoding, empty-segment, and dot-segment refusal checks as a URI, on
///   both its raw and normalised forms.
fn validate_template_tail(tail: &str, start_part: TemplatePart) -> Result<(), UriError> {
    let mut part = start_part;
    let mut remaining = tail;

    loop {
        let Some(close_idx) = remaining.find('}') else {
            return Err(UriError::Unreadable);
        };
        let expr = &remaining[..close_idx];
        if expr.is_empty()
            || expr.contains('{')
            || !expr.bytes().all(|b| (0x21..=0x7E).contains(&b))
        {
            return Err(UriError::Unreadable);
        }
        remaining = &remaining[close_idx + 1..];

        let (literal, next) = match remaining.find('{') {
            Some(open_idx) => (&remaining[..open_idx], Some(&remaining[open_idx + 1..])),
            None => (remaining, None),
        };
        if literal.contains('}') {
            return Err(UriError::Unreadable);
        }
        if !literal.is_empty() {
            validate_template_literal(literal, &mut part)?;
        }
        match next {
            Some(after_open) => remaining = after_open,
            None => return Ok(()),
        }
    }
}

fn validate_template_literal(literal: &str, part: &mut TemplatePart) -> Result<(), UriError> {
    if !literal.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(UriError::Unreadable);
    }

    let (path_part, query_part, frag_part) = match *part {
        TemplatePart::Fragment => ("", None, Some(literal)),
        TemplatePart::Query => match literal.split_once('#') {
            Some((q, f)) => {
                *part = TemplatePart::Fragment;
                ("", Some(q), Some(f))
            }
            None => ("", Some(literal), None),
        },
        TemplatePart::Path => match literal.split_once('#') {
            Some((before_frag, f)) => {
                *part = TemplatePart::Fragment;
                match before_frag.split_once('?') {
                    Some((p, q)) => (p, Some(q), Some(f)),
                    None => (before_frag, None, Some(f)),
                }
            }
            None => match literal.split_once('?') {
                Some((p, q)) => {
                    *part = TemplatePart::Query;
                    (p, Some(q), None)
                }
                None => (literal, None, None),
            },
        },
    };

    if !path_part.is_empty() {
        validate_pct_and_chars(path_part, is_path_byte)?;
    }
    if let Some(q) = query_part {
        validate_pct_and_chars(q, is_query_or_frag_byte)?;
    }
    if let Some(f) = frag_part {
        validate_pct_and_chars(f, is_query_or_frag_byte)?;
    }
    check_refusals(literal, path_part, query_part, frag_part)?;

    let mut norm_path = String::with_capacity(path_part.len());
    normalise_component(&mut norm_path, path_part, false);
    let norm_query = query_part.map(|q| {
        let mut s = String::with_capacity(q.len());
        normalise_component(&mut s, q, false);
        s
    });
    let norm_frag = frag_part.map(|f| {
        let mut s = String::with_capacity(f.len());
        normalise_component(&mut s, f, false);
        s
    });
    let mut norm_full = String::with_capacity(literal.len());
    normalise_component(&mut norm_full, literal, false);
    check_refusals(
        &norm_full,
        &norm_path,
        norm_query.as_deref(),
        norm_frag.as_deref(),
    )?;

    Ok(())
}

/// Parsed slices of an RFC 3986 URI before normalisation.
struct Components<'a> {
    scheme: &'a str,
    authority: Option<Authority<'a>>,
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

struct Authority<'a> {
    userinfo: Option<&'a str>,
    host: Host<'a>,
    port: Option<&'a str>,
}

enum Host<'a> {
    IpLiteral(&'a str),
    RegName(&'a str),
}

struct NormalisedUri {
    text: String,
    has_authority: bool,
    has_non_empty_authority: bool,
    path_is_empty: bool,
    path_ends_with_slash: bool,
    has_query: bool,
    has_fragment: bool,
}

fn validate_and_normalise(raw: &str) -> Result<NormalisedUri, UriError> {
    let components = parse_components(raw)?;
    check_refusals(raw, components.path, components.query, components.fragment)?;

    let has_authority = components.authority.is_some();
    let has_non_empty_authority = components.authority.as_ref().is_some_and(|auth| {
        auth.userinfo.is_some()
            || auth.port.is_some()
            || match auth.host {
                Host::IpLiteral(s) | Host::RegName(s) => !s.is_empty(),
            }
    });
    let has_query = components.query.is_some();
    let has_fragment = components.fragment.is_some();

    let mut out = String::with_capacity(raw.len());
    for b in components.scheme.bytes() {
        out.push(char::from(b.to_ascii_lowercase()));
    }
    out.push(':');

    if let Some(auth) = components.authority {
        out.push_str("//");
        if let Some(userinfo) = auth.userinfo {
            normalise_component(&mut out, userinfo, false);
            out.push('@');
        }
        match auth.host {
            Host::IpLiteral(lit) => {
                for b in lit.bytes() {
                    out.push(char::from(b.to_ascii_lowercase()));
                }
            }
            Host::RegName(name) => normalise_component(&mut out, name, true),
        }
        if let Some(port) = auth.port {
            out.push(':');
            out.push_str(port);
        }
    }

    let path_start = out.len();
    normalise_component(&mut out, components.path, false);
    let path_end = out.len();

    let norm_query_range = components.query.map(|query| {
        out.push('?');
        let start = out.len();
        normalise_component(&mut out, query, false);
        start..out.len()
    });
    let norm_fragment_range = components.fragment.map(|fragment| {
        out.push('#');
        let start = out.len();
        normalise_component(&mut out, fragment, false);
        start..out.len()
    });

    let norm_path = &out[path_start..path_end];
    let norm_query = norm_query_range.as_ref().map(|range| &out[range.clone()]);
    let norm_fragment = norm_fragment_range
        .as_ref()
        .map(|range| &out[range.clone()]);
    check_refusals(&out, norm_path, norm_query, norm_fragment)?;
    let path_is_empty = norm_path.is_empty();
    let path_ends_with_slash = norm_path.ends_with('/');

    Ok(NormalisedUri {
        text: out,
        has_authority,
        has_non_empty_authority,
        path_is_empty,
        path_ends_with_slash,
        has_query,
        has_fragment,
    })
}

fn parse_components(raw: &str) -> Result<Components<'_>, UriError> {
    if raw.is_empty() || !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(UriError::Unreadable);
    }

    let (scheme, rest) = raw.split_once(':').ok_or(UriError::Unreadable)?;
    if !is_valid_scheme(scheme) {
        return Err(UriError::Unreadable);
    }

    let (before_fragment, fragment) = match rest.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (rest, None),
    };
    let (hier_part, query) = match before_fragment.split_once('?') {
        Some((hier, q)) => (hier, Some(q)),
        None => (before_fragment, None),
    };

    if let Some(q) = query {
        validate_pct_and_chars(q, is_query_or_frag_byte)?;
    }
    if let Some(f) = fragment {
        validate_pct_and_chars(f, is_query_or_frag_byte)?;
    }

    let (authority, path) = if let Some(after_slashes) = hier_part.strip_prefix("//") {
        let (auth_str, path) = match after_slashes.find('/') {
            Some(idx) => (&after_slashes[..idx], &after_slashes[idx..]),
            None => (after_slashes, ""),
        };
        (Some(parse_authority(auth_str)?), path)
    } else {
        (None, hier_part)
    };

    validate_pct_and_chars(path, is_path_byte)?;

    Ok(Components {
        scheme,
        authority,
        path,
        query,
        fragment,
    })
}

fn parse_authority(raw: &str) -> Result<Authority<'_>, UriError> {
    let (userinfo, hostport) = match raw.split_once('@') {
        Some((u, rest)) => {
            validate_pct_and_chars(u, is_userinfo_byte)?;
            (Some(u), rest)
        }
        None => (None, raw),
    };

    if hostport.starts_with('[') {
        let close_idx = hostport.find(']').ok_or(UriError::Unreadable)?;
        let inside = &hostport[1..close_idx];
        if inside.is_empty() || !inside.bytes().all(is_ip_literal_byte) {
            return Err(UriError::Unreadable);
        }
        let after = &hostport[close_idx + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UriError::Unreadable);
            }
            Some(p)
        } else {
            return Err(UriError::Unreadable);
        };
        return Ok(Authority {
            userinfo,
            host: Host::IpLiteral(&hostport[..=close_idx]),
            port,
        });
    }

    let (host_str, port) = match hostport.split_once(':') {
        Some((h, p)) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UriError::Unreadable);
            }
            (h, Some(p))
        }
        None => (hostport, None),
    };
    validate_pct_and_chars(host_str, is_reg_name_byte)?;

    Ok(Authority {
        userinfo,
        host: Host::RegName(host_str),
        port,
    })
}

fn check_refusals(
    full: &str,
    path: &str,
    query: Option<&str>,
    fragment: Option<&str>,
) -> Result<(), UriError> {
    if has_double_encoding(full) {
        return Err(UriError::DoubleEncoding);
    }
    if has_encoded_slash(full) {
        return Err(UriError::EncodedSlash);
    }
    if has_disallowed_encoding(full) {
        return Err(UriError::DisallowedEncoding);
    }
    if has_empty_segment(path) {
        return Err(UriError::EmptySegment);
    }
    if has_dot_segment(path)
        || query.is_some_and(has_query_or_fragment_parent_dot)
        || fragment.is_some_and(has_query_or_fragment_parent_dot)
    {
        return Err(UriError::DotSegment);
    }
    Ok(())
}

fn has_disallowed_encoding(full: &str) -> bool {
    let bytes = full.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%'
            && let Some(decoded) = decode_hex_pair(bytes[i + 1], bytes[i + 2])
            && matches!(decoded, 0x00..=0x1F | 0x7F | 0xC0 | 0xC1)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn has_empty_segment(path: &str) -> bool {
    path.contains("//")
}

fn has_double_encoding(full: &str) -> bool {
    let bytes = full.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b'%')
            && bytes[i + 3].is_ascii_hexdigit()
            && bytes[i + 4].is_ascii_hexdigit()
        {
            return true;
        }
        i += 1;
    }
    false
}

fn has_encoded_slash(full: &str) -> bool {
    let bytes = full.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%'
            && matches!(
                decode_hex_pair(bytes[i + 1], bytes[i + 2]),
                Some(b'/' | b'\\')
            )
        {
            return true;
        }
        i += 1;
    }
    false
}

fn has_dot_segment(path: &str) -> bool {
    path.split('/').any(is_dot_segment)
}

fn is_dot_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    let mut i = 0;
    let mut saw_dot = false;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            saw_dot = true;
            i += 1;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b'.')
        {
            saw_dot = true;
            i += 3;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b' ')
        {
            i += 3;
        } else if bytes[i] == b';'
            || (i + 2 < bytes.len()
                && bytes[i] == b'%'
                && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b';'))
        {
            break;
        } else {
            return false;
        }
    }
    saw_dot
}

fn has_query_or_fragment_parent_dot(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut dots = 0u8;
    let mut only_dots_and_spaces = true;

    while i < bytes.len() {
        let delim_len = if matches!(bytes[i], b'/' | b'\\' | b'?' | b'&' | b'=' | b';') {
            1
        } else if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b';')
        {
            3
        } else {
            0
        };

        if delim_len > 0 {
            if only_dots_and_spaces && dots >= 2 {
                return true;
            }
            dots = 0;
            only_dots_and_spaces = true;
            i += delim_len;
            continue;
        }

        if bytes[i] == b'.' {
            dots = dots.saturating_add(1);
            i += 1;
        } else if bytes[i] == b'+' {
            i += 1;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b'.')
        {
            dots = dots.saturating_add(1);
            i += 3;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b' ')
        {
            i += 3;
        } else {
            only_dots_and_spaces = false;
            i += 1;
        }
    }

    only_dots_and_spaces && dots >= 2
}

fn normalise_component(out: &mut String, input: &str, lowercase_ascii: bool) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(decoded) = decode_hex_pair(bytes[i + 1], bytes[i + 2])
        {
            if is_unreserved(decoded) {
                let b = if lowercase_ascii {
                    decoded.to_ascii_lowercase()
                } else {
                    decoded
                };
                out.push(char::from(b));
            } else {
                out.push('%');
                out.push(char::from(bytes[i + 1].to_ascii_uppercase()));
                out.push(char::from(bytes[i + 2].to_ascii_uppercase()));
            }
            i += 3;
        } else {
            let b = if lowercase_ascii {
                bytes[i].to_ascii_lowercase()
            } else {
                bytes[i]
            };
            out.push(char::from(b));
            i += 1;
        }
    }
}

fn validate_pct_and_chars(input: &str, allowed: fn(u8) -> bool) -> Result<(), UriError> {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err(UriError::Unreadable);
            }
            i += 3;
        } else if allowed(bytes[i]) {
            i += 1;
        } else {
            return Err(UriError::Unreadable);
        }
    }
    Ok(())
}

fn is_valid_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

const fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

const fn is_sub_delim(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
    )
}

const fn is_userinfo_byte(b: u8) -> bool {
    is_unreserved(b) || is_sub_delim(b) || b == b':'
}

const fn is_reg_name_byte(b: u8) -> bool {
    is_unreserved(b) || is_sub_delim(b)
}

const fn is_ip_literal_byte(b: u8) -> bool {
    is_unreserved(b) || is_sub_delim(b) || b == b':'
}

const fn is_pchar_byte(b: u8) -> bool {
    is_unreserved(b) || is_sub_delim(b) || b == b':' || b == b'@'
}

const fn is_path_byte(b: u8) -> bool {
    is_pchar_byte(b) || b == b'/'
}

const fn is_query_or_frag_byte(b: u8) -> bool {
    is_pchar_byte(b) || b == b'/' || b == b'?'
}

const fn decode_hex_pair(hi: u8, lo: u8) -> Option<u8> {
    let Some(h) = hex_value(hi) else {
        return None;
    };
    let Some(l) = hex_value(lo) else {
        return None;
    };
    Some((h << 4) | l)
}

const fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
#[path = "uri_tests.rs"]
mod tests;
