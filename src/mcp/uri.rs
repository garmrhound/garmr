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
    /// A dot segment (`.` or `..`, plain or percent-encoded) appeared in the
    /// path.
    #[error("resource URI contains a dot segment in its path")]
    DotSegment,
    /// An encoded `/` (`%2F`) or `\` (`%5C`) appeared anywhere in the URI.
    #[error("resource URI contains an encoded slash")]
    EncodedSlash,
    /// A double percent-encoding (`%25` followed by two hex digits) appeared
    /// anywhere in the URI.
    #[error("resource URI contains a double percent-encoding")]
    DoubleEncoding,
}

impl UriError {
    /// Machine-readable rule name for decision records.
    #[must_use]
    pub const fn rule(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::DotSegment => "dot_segment",
            Self::EncodedSlash => "encoded_slash",
            Self::DoubleEncoding => "double_encoding",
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
}

impl ResourceUri {
    /// Validates and normalises a resource URI.
    ///
    /// # Errors
    /// Returns [`UriError`] if either the raw URI or its normalised form holds
    /// a refused shape, or if the input is not a valid RFC 3986 URI.
    pub fn parse(raw: &str) -> Result<Self, UriError> {
        let normalised = validate_and_normalise(raw)?;
        Ok(Self {
            as_sent: raw.to_owned(),
            normalised,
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
/// `/`-ended prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceGrant {
    normalised: String,
    is_prefix: bool,
}

impl ResourceGrant {
    /// Validates and normalises a resource grant pattern.
    ///
    /// # Errors
    /// Returns [`UriError`] under the same rules as [`ResourceUri::parse`].
    pub fn parse(pattern: &str) -> Result<Self, UriError> {
        let normalised = validate_and_normalise(pattern)?;
        let is_prefix = normalised.ends_with('/');
        Ok(Self {
            normalised,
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
}

/// Whether `template` stays in a filtered `resources/templates/list` answer
/// for a caller holding `grant` (ADR 0009, section 3).
///
/// A template with a variable (`{...}`) stays only if its normalised fixed
/// prefix (up to the first `{`) starts with a granted prefix, a granted prefix
/// starts with it, or a granted exact URI starts with it. A template with no
/// variable can expand only to itself and is matched as a literal URI.
#[must_use]
pub fn matches_template(grant: &ResourceGrant, template: &str) -> bool {
    let Some((raw_prefix, _)) = template.split_once('{') else {
        return ResourceUri::parse(template).is_ok_and(|uri| grant.matches(&uri));
    };
    let Ok(fixed_prefix) = validate_and_normalise(raw_prefix) else {
        return false;
    };
    if grant.is_prefix {
        fixed_prefix.starts_with(grant.normalised.as_str())
            || grant.normalised.starts_with(fixed_prefix.as_str())
    } else {
        grant.normalised.starts_with(fixed_prefix.as_str())
    }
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

fn validate_and_normalise(raw: &str) -> Result<String, UriError> {
    let components = parse_components(raw)?;
    check_refusals(raw, components.path)?;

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

    if let Some(query) = components.query {
        out.push('?');
        normalise_component(&mut out, query, false);
    }
    if let Some(fragment) = components.fragment {
        out.push('#');
        normalise_component(&mut out, fragment, false);
    }

    check_refusals(&out, &out[path_start..path_end])?;
    Ok(out)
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

fn check_refusals(full: &str, path: &str) -> Result<(), UriError> {
    if has_double_encoding(full) {
        return Err(UriError::DoubleEncoding);
    }
    if has_encoded_slash(full) {
        return Err(UriError::EncodedSlash);
    }
    if has_dot_segment(path) {
        return Err(UriError::DotSegment);
    }
    Ok(())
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
    let mut dots = 0u8;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            dots = dots.saturating_add(1);
            i += 1;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'%'
            && decode_hex_pair(bytes[i + 1], bytes[i + 2]) == Some(b'.')
        {
            dots = dots.saturating_add(1);
            i += 3;
        } else {
            return false;
        }
    }
    dots == 1 || dots == 2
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
