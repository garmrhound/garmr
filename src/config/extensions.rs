//! `[[extensions]]`: operator code Garmr calls as an HTTP service, in the
//! `garmr-callout/v1` format (milestone 5c, ADR 0005, `docs/callouts.md`).
//!
//! 5c opens one slot, `policy`. An entry naming another slot is refused with
//! a static error naming the milestone that opens it. Every rule here is a
//! load-time refusal: the data classification bounds the capabilities, the
//! URL follows a provider's `base_url` rules and more (a `policy` callout
//! beyond loopback must use `https`, and an `identity` or `content` one may
//! never use `http`), and a callout beyond loopback must sign its calls or
//! present a client certificate unless the entry opts out.
//!
//! Errors name the entry (`extensions[0] (office-hours)`) only once its
//! name is valid, and never echo a URL, a path or a value that failed to
//! parse. `signing_secret_env` is named only after it passes the
//! variable-name check, so a secret pasted in its place is refused first.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::PathBuf,
    time::Duration,
};

use serde::Deserialize;
use url::Url;

use super::{ConfigError, Secret, base_url, providers::check_env_var_name, secret};
use crate::provider::{has_query_or_fragment, is_loopback};

/// `timeout_ms`'s range: the PRD's latency targets bound the top, and below
/// 5 ms no network call answers reliably.
pub const TIMEOUT_MS: std::ops::RangeInclusive<u64> = 5..=1_000;
/// Shortest signing secret accepted, as for Garmr's own tokens.
pub const MIN_SIGNING_SECRET_BYTES: usize = 32;
/// Longest entry name: it is a metrics label value and an error field.
const MAX_NAME_LEN: usize = 64;

/// Why `serve` refuses to start with `[[extensions]]` while 5c is being
/// built: the entries are read and checked (so `garmr check` reports them),
/// but nothing calls them until the `policy` slot is wired (5c task 4), and
/// a policy the operator thinks is running, and isn't, is worse than a
/// refusal (ADR 0005).
pub const NOT_CALLED_YET: &str = "[[extensions]] entries are valid but not called yet: the \
     policy slot is wired into requests in a later 5c task, and starting without the checks \
     they ask for would let through what they deny. Remove the [[extensions]] entries to start \
     (garmr check still validates them)";

/// Where in a request an extension runs. 5c opens only `policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionSlot {
    /// Allow or deny, in the admit phase, before the budget gate.
    Policy,
}

impl ExtensionSlot {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Policy => "policy",
        }
    }
}

/// What happens when a call fails (a timeout, an error status, an answer
/// that can't be read). A malformed denial is never a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnFailure {
    /// Refuse the request: a retryable `503`, `callout_unavailable`.
    Deny,
    /// Let it go on, counted, its ledger entry flagged `callout_skipped`.
    Skip,
}

impl OnFailure {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Skip => "skip",
        }
    }
}

/// The most an entry may receive. Each class sends its own fields and every
/// field of the classes before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DataClassification {
    /// Request ID, kind, endpoint, provider, model, alias and estimate.
    Metadata,
    /// Plus the org, team, member and key slugs.
    Identity,
    /// Plus message text.
    Content,
}

impl DataClassification {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Identity => "identity",
            Self::Content => "content",
        }
    }
}

/// What an entry is granted beyond the `metadata` fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// `read_identity`: the `identity` object. Needs `identity`.
    pub read_identity: bool,
    /// `read_prompt`: the `messages` array. Needs `content`.
    pub read_prompt: bool,
}

impl Capabilities {
    /// The granted names, in the order the docs list them.
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.read_identity {
            names.push(READ_IDENTITY);
        }
        if self.read_prompt {
            names.push(READ_PROMPT);
        }
        names
    }
}

const READ_IDENTITY: &str = "read_identity";
const READ_PROMPT: &str = "read_prompt";

/// The client certificate an entry presents (mTLS). The files are read when
/// the entry's client is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientTls {
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
}

/// One `[[extensions]]` entry, validated. `Debug` shows only the URL's
/// host: a path or query can carry a token.
#[derive(Clone)]
pub struct ExtensionConfig {
    /// Shown in decision records, logs, the metrics' `name` label and a
    /// denied client's error.
    pub name: String,
    pub slot: ExtensionSlot,
    /// Never log or display it whole.
    pub url: Url,
    pub timeout: Duration,
    pub on_failure: OnFailure,
    pub data_classification: DataClassification,
    pub capabilities: Capabilities,
    /// Signs each call (`garmr-signature`) when set.
    pub signing_secret: Option<Secret>,
    pub client_tls: Option<ClientTls>,
    /// Pins the server's CA instead of the public roots.
    pub tls_ca_file: Option<PathBuf>,
    /// `allow_unauthenticated = true`: a callout beyond loopback that neither
    /// signs nor presents a client certificate, accepted with a warning.
    pub allow_unauthenticated: bool,
}

impl ExtensionConfig {
    /// How the callout knows the call came from Garmr: `signed`, `mtls`,
    /// both, or `none`.
    #[must_use]
    pub fn authentication(&self) -> &'static str {
        match (self.signing_secret.is_some(), self.client_tls.is_some()) {
            (true, true) => "signed, mtls",
            (true, false) => "signed",
            (false, true) => "mtls",
            (false, false) => "none",
        }
    }

    /// Beyond loopback with neither signing nor a client certificate, which
    /// only `allow_unauthenticated` lets load: `garmr check` warns.
    #[must_use]
    pub fn is_unauthenticated_remote(&self) -> bool {
        self.signing_secret.is_none() && self.client_tls.is_none() && !is_loopback(&self.url)
    }

    /// One line for the banner and `garmr check`: never the URL or a secret.
    #[must_use]
    pub fn summary(&self) -> String {
        let capabilities = self.capabilities.names();
        let capabilities = if capabilities.is_empty() {
            "no capabilities".to_owned()
        } else {
            capabilities.join(" ")
        };
        format!(
            "{} ({}, {}, {}, on_failure {}, {} ms, auth {})",
            self.name,
            self.slot.as_str(),
            self.data_classification.as_str(),
            capabilities,
            self.on_failure.as_str(),
            self.timeout.as_millis(),
            self.authentication(),
        )
    }
}

impl fmt::Debug for ExtensionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionConfig")
            .field("name", &self.name)
            .field("slot", &self.slot)
            .field("host", &self.url.host_str())
            .field("timeout", &self.timeout)
            .field("on_failure", &self.on_failure)
            .field("data_classification", &self.data_classification)
            .field("capabilities", &self.capabilities)
            .field("signing_secret", &self.signing_secret)
            .field("client_tls", &self.client_tls.is_some())
            .field("tls_ca_file", &self.tls_ca_file.is_some())
            .field("allow_unauthenticated", &self.allow_unauthenticated)
            .finish()
    }
}

/// Every callout's summary, for the banner's `callouts` line.
#[must_use]
pub fn describe(extensions: &[ExtensionConfig]) -> Vec<String> {
    extensions.iter().map(ExtensionConfig::summary).collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileExtension {
    name: String,
    slot: String,
    url: String,
    timeout_ms: Option<u64>,
    on_failure: Option<String>,
    #[serde(default)]
    capabilities: Vec<String>,
    data_classification: Option<String>,
    signing_secret_env: Option<String>,
    tls_client_cert_file: Option<PathBuf>,
    tls_client_key_file: Option<PathBuf>,
    tls_ca_file: Option<PathBuf>,
    #[serde(default)]
    allow_cleartext: bool,
    #[serde(default)]
    allow_unauthenticated: bool,
}

/// Validates every `[[extensions]]` entry in file order. `key_owners`
/// already holds every provider's key variable, so a signing secret can't
/// share one.
pub(super) fn validate(
    entries: Vec<FileExtension>,
    key_owners: &mut HashMap<String, String>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<ExtensionConfig>, ConfigError> {
    let mut names = HashSet::new();
    entries
        .into_iter()
        .enumerate()
        .map(|(index, raw)| {
            let entry = entry_name(index, &raw.name)?;
            if !names.insert(raw.name.clone()) {
                return Err(invalid(&entry, "the name is already used by another entry"));
            }
            validate_entry(&entry, raw, key_owners, env)
        })
        .collect()
}

fn validate_entry(
    entry: &str,
    raw: FileExtension,
    key_owners: &mut HashMap<String, String>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<ExtensionConfig, ConfigError> {
    let slot = slot(entry, &raw.slot)?;
    let timeout = timeout(entry, raw.timeout_ms)?;
    let on_failure = on_failure(entry, raw.on_failure.as_deref())?;
    let data_classification = classification(entry, raw.data_classification.as_deref())?;
    let capabilities = capabilities(entry, &raw.capabilities, data_classification)?;
    let url = callout_url(entry, &raw, data_classification)?;
    let (client_tls, tls_ca_file) = tls(entry, &raw, &url)?;
    let signing_secret = signing_secret(entry, raw.signing_secret_env.as_deref(), key_owners, env)?;
    let unauthenticated_remote =
        signing_secret.is_none() && client_tls.is_none() && !is_loopback(&url);
    if raw.allow_unauthenticated && !unauthenticated_remote {
        // As for allow_cleartext: a flag that did nothing would mislead.
        return Err(invalid(
            entry,
            "allow_unauthenticated has no effect on a callout that is on loopback, signs its \
             calls or presents a client certificate; remove it",
        ));
    }
    if unauthenticated_remote && !raw.allow_unauthenticated {
        return Err(invalid(
            entry,
            "a callout beyond loopback must prove the call came from Garmr: set \
             signing_secret_env, or tls_client_cert_file and tls_client_key_file, or set \
             allow_unauthenticated = true to accept the risk",
        ));
    }
    Ok(ExtensionConfig {
        name: raw.name,
        slot,
        url,
        timeout,
        on_failure,
        data_classification,
        capabilities,
        signing_secret,
        client_tls,
        tls_ca_file,
        allow_unauthenticated: raw.allow_unauthenticated,
    })
}

/// `extensions[<index>] (<name>)`, once the name is known to be safe to show.
fn entry_name(index: usize, name: &str) -> Result<String, ConfigError> {
    if is_valid_name(name) {
        Ok(format!("extensions[{index}] ({name})"))
    } else {
        Err(invalid(
            &format!("extensions[{index}]"),
            format!(
                "name must be a lowercase letter, then lowercase letters, digits, - or _, up to \
                 {MAX_NAME_LEN} characters"
            ),
        ))
    }
}

fn is_valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_NAME_LEN
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

fn slot(entry: &str, raw: &str) -> Result<ExtensionSlot, ConfigError> {
    let later = match raw {
        "policy" => return Ok(ExtensionSlot::Policy),
        "guardrail" => "the guardrail slot opens in milestone 10",
        "sink" => "the sink slot opens in milestone 9",
        "router" => "the router slot opens in milestone 12",
        _ => "slot must be \"policy\", the one slot milestone 5c opens",
    };
    Err(invalid(
        entry,
        format!("{later}; only slot = \"policy\" is read today"),
    ))
}

fn timeout(entry: &str, raw: Option<u64>) -> Result<Duration, ConfigError> {
    let range = format!(
        "from {} to {} milliseconds",
        TIMEOUT_MS.start(),
        TIMEOUT_MS.end()
    );
    match raw {
        None => Err(invalid(
            entry,
            format!(
                "timeout_ms is required ({range}); there is no default because a callout's \
                 time adds to every request's latency"
            ),
        )),
        Some(ms) if TIMEOUT_MS.contains(&ms) => Ok(Duration::from_millis(ms)),
        Some(_) => Err(invalid(entry, format!("timeout_ms must be {range}"))),
    }
}

fn on_failure(entry: &str, raw: Option<&str>) -> Result<OnFailure, ConfigError> {
    match raw {
        // The default for security slots, `policy` included.
        None | Some("deny") => Ok(OnFailure::Deny),
        Some("skip") => Ok(OnFailure::Skip),
        Some(_) => Err(invalid(entry, "on_failure must be \"deny\" or \"skip\"")),
    }
}

fn classification(entry: &str, raw: Option<&str>) -> Result<DataClassification, ConfigError> {
    match raw {
        None | Some("metadata") => Ok(DataClassification::Metadata),
        Some("identity") => Ok(DataClassification::Identity),
        Some("content") => Ok(DataClassification::Content),
        Some(_) => Err(invalid(
            entry,
            "data_classification must be \"metadata\", \"identity\" or \"content\"",
        )),
    }
}

fn capabilities(
    entry: &str,
    raw: &[String],
    class: DataClassification,
) -> Result<Capabilities, ConfigError> {
    let mut granted = Capabilities::default();
    for name in raw {
        let (flag, needs) = match name.as_str() {
            READ_IDENTITY => (&mut granted.read_identity, DataClassification::Identity),
            READ_PROMPT => (&mut granted.read_prompt, DataClassification::Content),
            "redact_messages" => {
                return Err(invalid(
                    entry,
                    "redact_messages arrives with the guardrail slot in milestone 10",
                ));
            }
            "read_tool_arguments" => {
                return Err(invalid(
                    entry,
                    "read_tool_arguments arrives with tool calls in milestone 17",
                ));
            }
            _ => {
                return Err(invalid(
                    entry,
                    "capabilities may hold \"read_identity\" and \"read_prompt\"",
                ));
            }
        };
        if *flag {
            return Err(invalid(
                entry,
                format!("capabilities lists {name} more than once"),
            ));
        }
        if needs > class {
            return Err(invalid(
                entry,
                format!(
                    "{name} needs data_classification = \"{}\" (the entry declares \"{}\")",
                    needs.as_str(),
                    class.as_str()
                ),
            ));
        }
        *flag = true;
    }
    Ok(granted)
}

fn callout_url(
    entry: &str,
    raw: &FileExtension,
    class: DataClassification,
) -> Result<Url, ConfigError> {
    let url = base_url(&raw.url).map_err(|problem| {
        // `base_url`'s problems name the field `base_url`.
        invalid(entry, problem.to_string().replacen("base_url", "url", 1))
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            entry,
            "url cannot carry a user name or password; use signing_secret_env or a client \
             certificate",
        ));
    }
    if has_query_or_fragment(&url) {
        return Err(invalid(entry, "url cannot carry a query or fragment"));
    }
    if raw.allow_cleartext {
        // Every slot 5c opens refuses it; a flag that did nothing would
        // mislead.
        return Err(invalid(
            entry,
            "allow_cleartext can't be set on a policy entry: signing proves who sent the call, \
             not that the answer is genuine, so only https stops a forged allow",
        ));
    }
    if url.scheme() == "http" {
        if class != DataClassification::Metadata {
            return Err(invalid(
                entry,
                format!(
                    "a data_classification = \"{}\" callout must use https, even on loopback",
                    class.as_str()
                ),
            ));
        }
        if !is_loopback(&url) {
            return Err(invalid(
                entry,
                "a policy callout beyond loopback must use https: signing proves who sent the \
                 call, not that the answer is genuine",
            ));
        }
    }
    Ok(url)
}

fn tls(
    entry: &str,
    raw: &FileExtension,
    url: &Url,
) -> Result<(Option<ClientTls>, Option<PathBuf>), ConfigError> {
    let client_tls = match (&raw.tls_client_cert_file, &raw.tls_client_key_file) {
        (None, None) => None,
        (Some(cert_file), Some(key_file)) => Some(ClientTls {
            cert_file: non_empty(entry, "tls_client_cert_file", cert_file)?,
            key_file: non_empty(entry, "tls_client_key_file", key_file)?,
        }),
        _ => {
            return Err(invalid(
                entry,
                "tls_client_cert_file and tls_client_key_file must be set together",
            ));
        }
    };
    let tls_ca_file = raw
        .tls_ca_file
        .as_ref()
        .map(|path| non_empty(entry, "tls_ca_file", path))
        .transpose()?;
    if (client_tls.is_some() || tls_ca_file.is_some()) && url.scheme() != "https" {
        return Err(invalid(entry, "the tls_ fields need an https url"));
    }
    Ok((client_tls, tls_ca_file))
}

fn non_empty(entry: &str, field: &str, path: &std::path::Path) -> Result<PathBuf, ConfigError> {
    let blank =
        path.as_os_str().is_empty() || path.to_str().is_some_and(|text| text.trim().is_empty());
    if blank {
        Err(invalid(entry, format!("{field} must not be empty")))
    } else {
        Ok(path.to_path_buf())
    }
}

fn signing_secret(
    entry: &str,
    name: Option<&str>,
    key_owners: &mut HashMap<String, String>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<Secret>, ConfigError> {
    let Some(name) = name else {
        return Ok(None);
    };
    check_env_var_name(entry, "signing_secret_env", name, None)?;
    if let Some(owner) = key_owners.insert(name.to_owned(), entry.to_owned()) {
        return Err(invalid(
            entry,
            format!("signing_secret_env is already used by {owner}; give each its own secret"),
        ));
    }
    let value = secret(env, name)?;
    if value.expose().len() < MIN_SIGNING_SECRET_BYTES {
        return Err(invalid(
            entry,
            format!(
                "the secret {name} names must be at least {MIN_SIGNING_SECRET_BYTES} bytes, such \
                 as `openssl rand -hex 32`"
            ),
        ));
    }
    Ok(Some(value))
}

fn invalid(entry: &str, problem: impl fmt::Display) -> ConfigError {
    ConfigError::Invalid(format!("{entry}: {problem}"))
}

#[cfg(test)]
#[path = "extensions_tests.rs"]
mod tests;
