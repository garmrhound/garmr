//! Pure in-memory MCP allowlist evaluation and list filtering (ADR 0009
//! section 3).
//!
//! No I/O, no storage, no router wiring. Resource URI matching goes through
//! [`ResourceMatcher`] so allowlist semantics stay decoupled from URI parsing
//! and normalisation.
//!
//! # Shape for milestone 6a
//!
//! ADR 0009 section 5 requires one allowlist data model shared between LLM
//! models and MCP targets:
//!
//! - [`Target`] is `#[non_exhaustive]` and currently holds [`Target::Mcp`];
//!   milestone 6a adds a `Model(...)` variant without introducing a second
//!   allowlist system.
//! - [`PrincipalLevel`] is `#[non_exhaustive]` and currently holds
//!   [`PrincipalLevel::Org`], [`PrincipalLevel::Team`],
//!   [`PrincipalLevel::Member`] and [`PrincipalLevel::Key`]. Every level is
//!   evaluated as the union of its own entries, and levels with at least one
//!   entry for the server are intersected under the `Org` ceiling. Milestone
//!   6a adds `IdpGroup` (all of a caller's groups unioned into that one level)
//!   and `Agent` without changing the evaluation algorithm.
//! - [`PrincipalChain`] evaluates the intersection across a person and every
//!   verified agent in an RFC 8693 `act` delegation chain (ADR 0009 section 3).

use std::collections::BTreeMap;

#[cfg(test)]
#[path = "grants_tests.rs"]
mod grants_tests;

/// The static reason code for every MCP allowlist refusal (ADR 0009 section 3).
pub const MCP_NOT_ALLOWED: &str = "mcp_not_allowed";

/// What an allowlist entry grants access to.
///
/// Milestone 6a adds a `Model(...)` variant here so model and MCP allowlists
/// share one data model, one storage shape and one set of admin routes
/// (ADR 0009 section 5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Target {
    /// A tool, resource, prompt or wildcard target on a declared MCP server.
    Mcp(McpTarget),
}

/// Which kind of MCP capability a grant names.
///
/// A grant of one kind never implies another: a [`Self::Tool`] grant does not
/// permit `resources/read` or `prompts/get`. Only [`Self::All`] with name
/// `"*"` (`server:*`) covers every kind and name on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TargetKind {
    Tool,
    Resource,
    Prompt,
    /// Wildcard across every kind and name on the server (`server:*`).
    All,
}

impl TargetKind {
    /// Canonical lowercase name for decision records and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Resource => "resource",
            Self::Prompt => "prompt",
            Self::All => "all",
        }
    }
}

/// An MCP allowlist target: `(server, kind, name)`.
///
/// - `kind = TargetKind::All` with `name = "*"` is `server:*` and covers every
///   kind and name on `server`.
/// - `kind = Tool | Resource | Prompt` with `name = "*"` covers every name of
///   that kind on `server`.
/// - Otherwise `name` is an exact tool or prompt name, or (for `Resource`) an
///   exact normalised URI or `/`-ended normalised prefix matched through
///   [`ResourceMatcher`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct McpTarget {
    pub server: String,
    pub kind: TargetKind,
    pub name: String,
}

impl McpTarget {
    /// Constructs a target from its parts.
    #[must_use]
    pub fn new(server: impl Into<String>, kind: TargetKind, name: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            kind,
            name: name.into(),
        }
    }

    /// Wildcard covering every kind and name on `server` (`server:*`).
    #[must_use]
    pub fn server_all(server: impl Into<String>) -> Self {
        Self::new(server, TargetKind::All, "*")
    }

    /// Wildcard covering every name of `kind` on `server` (`(server, kind, "*")`).
    #[must_use]
    pub fn kind_all(server: impl Into<String>, kind: TargetKind) -> Self {
        Self::new(server, kind, "*")
    }

    /// Exact tool grant on `server`.
    #[must_use]
    pub fn tool(server: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(server, TargetKind::Tool, name)
    }

    /// Resource grant (exact normalised URI or `/`-ended prefix) on `server`.
    #[must_use]
    pub fn resource(server: impl Into<String>, uri_or_prefix: impl Into<String>) -> Self {
        Self::new(server, TargetKind::Resource, uri_or_prefix)
    }

    /// Exact prompt grant on `server`.
    #[must_use]
    pub fn prompt(server: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(server, TargetKind::Prompt, name)
    }
}

/// The scope level an allowlist entry is attached to.
///
/// For each server, [`Self::Org`] is the ceiling (an org with no entry for a
/// server grants nothing on it). Every other level that has at least one entry
/// for that server narrows the caller's effective grants to the intersection;
/// a level with no entry for that server narrows nothing.
///
/// Milestone 6a adds `IdpGroup` (whose entries across all of a caller's groups
/// are unioned into one level before intersecting) and `Agent` without changing
/// the evaluation algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum PrincipalLevel {
    Org,
    Team,
    Member,
    Key,
}

impl PrincipalLevel {
    /// Canonical lowercase name for decision records and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team => "team",
            Self::Member => "member",
            Self::Key => "key",
        }
    }
}

/// One allowlist entry in memory: the level it is attached to, what it targets,
/// and an optional opaque identifier carried through to decision records.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Grant {
    /// Stable identifier for decision records (optional for seed-file or test
    /// grants).
    pub id: Option<String>,
    pub level: PrincipalLevel,
    pub target: Target,
}

impl Grant {
    /// Constructs a grant without an explicit identifier.
    #[must_use]
    pub fn new(level: PrincipalLevel, target: Target) -> Self {
        Self {
            id: None,
            level,
            target,
        }
    }

    /// Constructs an MCP grant without an explicit identifier.
    #[must_use]
    pub fn mcp(level: PrincipalLevel, target: McpTarget) -> Self {
        Self::new(level, Target::Mcp(target))
    }

    /// Attaches a stable identifier to this grant for decision records.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// One principal's allowlist entries across all levels.
///
/// Entries sharing the same [`PrincipalLevel`] are unioned; distinct levels
/// that have at least one entry for the requested server are intersected under
/// the [`PrincipalLevel::Org`] ceiling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrincipalGrants {
    entries: Vec<Grant>,
}

impl PrincipalGrants {
    /// Constructs an empty grant set (denies everything).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Constructs a grant set from an iterator of [`Grant`]s.
    #[must_use]
    pub fn from_grants(grants: impl IntoIterator<Item = Grant>) -> Self {
        Self {
            entries: grants.into_iter().collect(),
        }
    }

    /// Appends a grant and returns `self` for chaining.
    #[must_use]
    pub fn with_grant(mut self, grant: Grant) -> Self {
        self.entries.push(grant);
        self
    }

    /// Appends a grant in place.
    pub fn push(&mut self, grant: Grant) {
        self.entries.push(grant);
    }

    /// All grants currently held for this principal.
    #[must_use]
    pub fn entries(&self) -> &[Grant] {
        &self.entries
    }
}

/// A delegation chain of principals whose effective permissions are the
/// intersection of every principal in the chain (ADR 0009 section 3).
///
/// An empty chain grants nothing. Today a request carries one principal
/// (gateway key); milestone 6a populates the person and every verified agent
/// in the RFC 8693 `act` chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrincipalChain {
    principals: Vec<PrincipalGrants>,
}

impl PrincipalChain {
    /// Constructs an empty chain (denies everything).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Constructs a chain with a single principal.
    #[must_use]
    pub fn single(principal: PrincipalGrants) -> Self {
        Self {
            principals: vec![principal],
        }
    }

    /// Constructs a chain from an iterator of principals.
    #[must_use]
    pub fn from_principals(principals: impl IntoIterator<Item = PrincipalGrants>) -> Self {
        Self {
            principals: principals.into_iter().collect(),
        }
    }

    /// Appends a principal to the chain.
    #[must_use]
    pub fn with_principal(mut self, principal: PrincipalGrants) -> Self {
        self.principals.push(principal);
        self
    }

    /// Evaluates `request` against the intersection of every principal in the
    /// chain.
    #[must_use]
    pub fn decide(&self, request: &McpRequest, matcher: &dyn ResourceMatcher) -> Decision {
        decide_chain(self, request, matcher)
    }

    /// Keeps only tools allowed by every principal in the chain.
    #[must_use]
    pub fn filter_tools<T>(
        &self,
        server: &str,
        items: impl IntoIterator<Item = T>,
        name_of: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        filter_tools_for(self.principals.iter(), server, items, name_of)
    }

    /// Keeps only resources allowed by every principal in the chain.
    #[must_use]
    pub fn filter_resources<T>(
        &self,
        server: &str,
        items: impl IntoIterator<Item = T>,
        uri_of: impl Fn(&T) -> &str,
        matcher: &dyn ResourceMatcher,
    ) -> Vec<T> {
        filter_resources_for(self.principals.iter(), server, items, uri_of, matcher)
    }

    /// Keeps only resource templates that can expand to a URI allowed by every
    /// principal in the chain.
    #[must_use]
    pub fn filter_resource_templates<T>(
        &self,
        server: &str,
        items: impl IntoIterator<Item = T>,
        template_of: impl Fn(&T) -> &str,
        matcher: &dyn ResourceMatcher,
    ) -> Vec<T> {
        filter_resource_templates_for(self.principals.iter(), server, items, template_of, matcher)
    }

    /// Keeps only prompts allowed by every principal in the chain.
    #[must_use]
    pub fn filter_prompts<T>(
        &self,
        server: &str,
        items: impl IntoIterator<Item = T>,
        name_of: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        filter_prompts_for(self.principals.iter(), server, items, name_of)
    }
}

/// Matches a resource grant (exact normalised URI or `/`-ended normalised
/// prefix) against a requested URI or a resource template.
///
/// Implemented by the URI module (`src/mcp/uri.rs`) using RFC 3986
/// normalisation and traversal refusals; stubbed in unit tests so allowlist
/// evaluation can be tested independently.
///
/// Callers are expected to reject malformed or traversal URIs before
/// authorising against wildcard grants (`resource:*` or `server:*`).
pub trait ResourceMatcher {
    /// Returns `true` if `grant` allows reading `uri`.
    fn matches(&self, grant: &str, uri: &str) -> bool;

    /// Returns `true` if `template` can expand to a URI that `grant` would
    /// allow (ADR 0009 section 3).
    fn matches_template(&self, grant: &str, template: &str) -> bool;
}

/// What a `completion/complete` request is completing for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionTarget {
    /// `ref/prompt` with the prompt's name.
    Prompt(String),
    /// `ref/resource` with a concrete resource URI.
    Resource(String),
    /// `ref/resource` with a URI template.
    ResourceTemplate(String),
}

/// The MCP method and target being authorised against a caller's grants.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum McpRequest {
    ToolsCall {
        server: String,
        name: String,
    },
    ResourcesRead {
        server: String,
        uri: String,
    },
    PromptsGet {
        server: String,
        name: String,
    },
    CompletionComplete {
        server: String,
        target: CompletionTarget,
    },
    ServerDiscover {
        server: String,
    },
    ToolsList {
        server: String,
    },
    ResourcesList {
        server: String,
    },
    ResourceTemplatesList {
        server: String,
    },
    PromptsList {
        server: String,
    },
    SubscriptionsListen {
        server: String,
    },
    Other {
        server: String,
        method: String,
    },
}

impl McpRequest {
    /// The declared MCP server slug this request targets.
    #[must_use]
    pub fn server(&self) -> &str {
        match self {
            Self::ToolsCall { server, .. }
            | Self::ResourcesRead { server, .. }
            | Self::PromptsGet { server, .. }
            | Self::CompletionComplete { server, .. }
            | Self::ServerDiscover { server }
            | Self::ToolsList { server }
            | Self::ResourcesList { server }
            | Self::ResourceTemplatesList { server }
            | Self::PromptsList { server }
            | Self::SubscriptionsListen { server }
            | Self::Other { server, .. } => server,
        }
    }
}

/// Result of evaluating an MCP request against a principal's grants or a
/// delegation chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allowed {
        /// The grants that satisfied the request, for decision records.
        matched_grants: Vec<Grant>,
    },
    Denied {
        /// Always [`MCP_NOT_ALLOWED`] (`"mcp_not_allowed"`).
        reason: &'static str,
        /// The target kind that was missing (`None` for methods refused
        /// regardless of grants; `Some(TargetKind::All)` when no effective
        /// grant exists on the server).
        missing_kind: Option<TargetKind>,
        /// The server slug the request targeted.
        server: String,
        /// The specific target name or URI that lacked a grant, if applicable.
        missing_target: Option<String>,
    },
}

impl Decision {
    /// Returns `true` when the request is allowed.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }

    /// Returns `true` when the request is denied.
    #[must_use]
    pub const fn is_denied(&self) -> bool {
        matches!(self, Self::Denied { .. })
    }
}

/// Evaluates `request` against a single principal's grants.
#[must_use]
pub fn decide(
    grants: &PrincipalGrants,
    request: &McpRequest,
    matcher: &dyn ResourceMatcher,
) -> Decision {
    decide_for(std::iter::once(grants), request, matcher)
}

/// Evaluates `request` against the intersection of every principal in `chain`.
#[must_use]
pub fn decide_chain(
    chain: &PrincipalChain,
    request: &McpRequest,
    matcher: &dyn ResourceMatcher,
) -> Decision {
    decide_for(chain.principals.iter(), request, matcher)
}

/// Keeps only tools allowed by `grants` on `server`.
#[must_use]
pub fn filter_tools<T>(
    grants: &PrincipalGrants,
    server: &str,
    items: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    filter_tools_for(std::iter::once(grants), server, items, name_of)
}

/// Keeps only resources allowed by `grants` on `server`.
#[must_use]
pub fn filter_resources<T>(
    grants: &PrincipalGrants,
    server: &str,
    items: impl IntoIterator<Item = T>,
    uri_of: impl Fn(&T) -> &str,
    matcher: &dyn ResourceMatcher,
) -> Vec<T> {
    filter_resources_for(std::iter::once(grants), server, items, uri_of, matcher)
}

/// Keeps only resource templates that can expand to a URI allowed by `grants`
/// on `server`.
#[must_use]
pub fn filter_resource_templates<T>(
    grants: &PrincipalGrants,
    server: &str,
    items: impl IntoIterator<Item = T>,
    template_of: impl Fn(&T) -> &str,
    matcher: &dyn ResourceMatcher,
) -> Vec<T> {
    filter_resource_templates_for(std::iter::once(grants), server, items, template_of, matcher)
}

/// Keeps only prompts allowed by `grants` on `server`.
#[must_use]
pub fn filter_prompts<T>(
    grants: &PrincipalGrants,
    server: &str,
    items: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    filter_prompts_for(std::iter::once(grants), server, items, name_of)
}

type LevelBucket<'a> = Vec<(&'a Grant, &'a McpTarget)>;

#[derive(Clone, Copy)]
enum CheckTarget<'a> {
    Tool(&'a str),
    Resource(&'a str),
    ResourceTemplate(&'a str),
    Prompt(&'a str),
}

struct NeverMatchResources;

impl ResourceMatcher for NeverMatchResources {
    fn matches(&self, _grant: &str, _uri: &str) -> bool {
        false
    }

    fn matches_template(&self, _grant: &str, _template: &str) -> bool {
        false
    }
}

fn active_levels_for_principal<'a>(
    principal: &'a PrincipalGrants,
    server: &str,
) -> Option<Vec<LevelBucket<'a>>> {
    let mut by_level: BTreeMap<PrincipalLevel, LevelBucket<'a>> = BTreeMap::new();
    for grant in &principal.entries {
        if let Target::Mcp(ref mcp) = grant.target
            && mcp.server == server
        {
            by_level.entry(grant.level).or_default().push((grant, mcp));
        }
    }
    if !by_level.contains_key(&PrincipalLevel::Org) {
        return None;
    }
    Some(by_level.into_values().collect())
}

fn active_levels<'a>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    server: &str,
) -> Option<Vec<LevelBucket<'a>>> {
    if server.is_empty() {
        return None;
    }
    let mut count = 0usize;
    let mut all_levels = Vec::new();
    for principal in principals {
        count += 1;
        let levels = active_levels_for_principal(principal, server)?;
        all_levels.extend(levels);
    }
    if count == 0 {
        return None;
    }
    Some(all_levels)
}

fn is_wildcard_for_kind(mcp: &McpTarget, kind: TargetKind) -> bool {
    (mcp.kind == TargetKind::All && mcp.name == "*") || (mcp.kind == kind && mcp.name == "*")
}

fn target_matches(mcp: &McpTarget, check: CheckTarget<'_>, matcher: &dyn ResourceMatcher) -> bool {
    let empty_input = match check {
        CheckTarget::Tool(s)
        | CheckTarget::Resource(s)
        | CheckTarget::ResourceTemplate(s)
        | CheckTarget::Prompt(s) => s.is_empty(),
    };
    if empty_input {
        return false;
    }

    if mcp.kind == TargetKind::All {
        return mcp.name == "*";
    }

    match check {
        CheckTarget::Tool(name) => {
            mcp.kind == TargetKind::Tool && (mcp.name == "*" || mcp.name == name)
        }
        CheckTarget::Prompt(name) => {
            mcp.kind == TargetKind::Prompt && (mcp.name == "*" || mcp.name == name)
        }
        CheckTarget::Resource(uri) => {
            mcp.kind == TargetKind::Resource && (mcp.name == "*" || matcher.matches(&mcp.name, uri))
        }
        CheckTarget::ResourceTemplate(template) => {
            mcp.kind == TargetKind::Resource
                && (mcp.name == "*" || matcher.matches_template(&mcp.name, template))
        }
    }
}

fn evaluate_target(
    levels: &[LevelBucket<'_>],
    check: CheckTarget<'_>,
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<Grant>> {
    let mut matched = Vec::new();
    for bucket in levels {
        let mut bucket_matched = false;
        for (grant, mcp) in bucket {
            if target_matches(mcp, check, matcher) {
                matched.push((*grant).clone());
                bucket_matched = true;
            }
        }
        if !bucket_matched {
            return None;
        }
    }
    Some(matched)
}

/// Checks whether at least one concrete target of `kind` is allowed by every
/// active level in `levels`.
fn find_effective_grant_for_kind(
    levels: &[LevelBucket<'_>],
    kind: TargetKind,
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<Grant>> {
    // Fast path: every active level holds a wildcard for `kind`.
    let mut wildcard_matched = Vec::new();
    let mut all_wildcard = true;
    for bucket in levels {
        let mut bucket_has_wildcard = false;
        for (grant, mcp) in bucket {
            if is_wildcard_for_kind(mcp, kind) {
                wildcard_matched.push((*grant).clone());
                bucket_has_wildcard = true;
            }
        }
        if !bucket_has_wildcard {
            all_wildcard = false;
            break;
        }
    }
    if all_wildcard {
        return Some(wildcard_matched);
    }

    // Otherwise, at least one level narrows `kind` to concrete names or URI
    // grants. Because exact names and `/`-ended URI prefixes are totally
    // ordered along any matching URI, a non-empty intersection exists iff at
    // least one concrete grant string in some level is allowed by every level.
    for bucket in levels {
        for (_, mcp) in bucket {
            if mcp.kind != kind || mcp.name == "*" || mcp.name.is_empty() {
                continue;
            }
            let check = match kind {
                TargetKind::Tool => CheckTarget::Tool(&mcp.name),
                TargetKind::Resource => CheckTarget::Resource(&mcp.name),
                TargetKind::Prompt => CheckTarget::Prompt(&mcp.name),
                TargetKind::All => continue,
            };
            if let Some(matched) = evaluate_target(levels, check, matcher) {
                return Some(matched);
            }
        }
    }
    None
}

fn find_any_effective_grant(
    levels: &[LevelBucket<'_>],
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<Grant>> {
    for kind in [TargetKind::Tool, TargetKind::Resource, TargetKind::Prompt] {
        if let Some(matched) = find_effective_grant_for_kind(levels, kind, matcher) {
            return Some(matched);
        }
    }
    None
}

fn deny(
    server: &str,
    missing_kind: Option<TargetKind>,
    missing_target: Option<String>,
) -> Decision {
    Decision::Denied {
        reason: MCP_NOT_ALLOWED,
        missing_kind,
        server: server.to_owned(),
        missing_target,
    }
}

fn decide_for<'a>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    request: &McpRequest,
    matcher: &dyn ResourceMatcher,
) -> Decision {
    match request {
        McpRequest::SubscriptionsListen { server } => return deny(server, None, None),
        McpRequest::Other { server, method } => {
            return deny(server, None, Some(method.clone()));
        }
        _ => {}
    }

    let server = request.server();
    let Some(levels) = active_levels(principals, server) else {
        return deny_for_request(request);
    };

    let matched = match request {
        McpRequest::ToolsCall { name, .. } => {
            evaluate_target(&levels, CheckTarget::Tool(name), matcher)
        }
        McpRequest::ResourcesRead { uri, .. } => {
            evaluate_target(&levels, CheckTarget::Resource(uri), matcher)
        }
        McpRequest::PromptsGet { name, .. } => {
            evaluate_target(&levels, CheckTarget::Prompt(name), matcher)
        }
        McpRequest::CompletionComplete { target, .. } => match target {
            CompletionTarget::Prompt(name) => {
                evaluate_target(&levels, CheckTarget::Prompt(name), matcher)
            }
            CompletionTarget::Resource(uri) => {
                evaluate_target(&levels, CheckTarget::Resource(uri), matcher)
            }
            CompletionTarget::ResourceTemplate(template) => {
                if find_effective_grant_for_kind(&levels, TargetKind::Resource, matcher).is_none() {
                    None
                } else {
                    evaluate_target(&levels, CheckTarget::ResourceTemplate(template), matcher)
                }
            }
        },
        McpRequest::ServerDiscover { .. }
        | McpRequest::ToolsList { .. }
        | McpRequest::ResourcesList { .. }
        | McpRequest::ResourceTemplatesList { .. }
        | McpRequest::PromptsList { .. } => find_any_effective_grant(&levels, matcher),
        McpRequest::SubscriptionsListen { .. } | McpRequest::Other { .. } => None,
    };

    match matched {
        Some(matched_grants) => Decision::Allowed { matched_grants },
        None => deny_for_request(request),
    }
}

fn deny_for_request(request: &McpRequest) -> Decision {
    match request {
        McpRequest::ToolsCall { server, name } => {
            deny(server, Some(TargetKind::Tool), Some(name.clone()))
        }
        McpRequest::ResourcesRead { server, uri } => {
            deny(server, Some(TargetKind::Resource), Some(uri.clone()))
        }
        McpRequest::PromptsGet { server, name } => {
            deny(server, Some(TargetKind::Prompt), Some(name.clone()))
        }
        McpRequest::CompletionComplete { server, target } => match target {
            CompletionTarget::Prompt(name) => {
                deny(server, Some(TargetKind::Prompt), Some(name.clone()))
            }
            CompletionTarget::Resource(uri) => {
                deny(server, Some(TargetKind::Resource), Some(uri.clone()))
            }
            CompletionTarget::ResourceTemplate(template) => {
                deny(server, Some(TargetKind::Resource), Some(template.clone()))
            }
        },
        McpRequest::ServerDiscover { server }
        | McpRequest::ToolsList { server }
        | McpRequest::ResourcesList { server }
        | McpRequest::ResourceTemplatesList { server }
        | McpRequest::PromptsList { server } => deny(server, Some(TargetKind::All), None),
        McpRequest::SubscriptionsListen { server } => deny(server, None, None),
        McpRequest::Other { server, method } => deny(server, None, Some(method.clone())),
    }
}

fn filter_tools_for<'a, T>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    server: &str,
    items: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    let Some(levels) = active_levels(principals, server) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|item| {
            evaluate_target(
                &levels,
                CheckTarget::Tool(name_of(item)),
                &NeverMatchResources,
            )
            .is_some()
        })
        .collect()
}

fn filter_resources_for<'a, T>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    server: &str,
    items: impl IntoIterator<Item = T>,
    uri_of: impl Fn(&T) -> &str,
    matcher: &dyn ResourceMatcher,
) -> Vec<T> {
    let Some(levels) = active_levels(principals, server) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|item| {
            evaluate_target(&levels, CheckTarget::Resource(uri_of(item)), matcher).is_some()
        })
        .collect()
}

fn filter_resource_templates_for<'a, T>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    server: &str,
    items: impl IntoIterator<Item = T>,
    template_of: impl Fn(&T) -> &str,
    matcher: &dyn ResourceMatcher,
) -> Vec<T> {
    let Some(levels) = active_levels(principals, server) else {
        return Vec::new();
    };
    if find_effective_grant_for_kind(&levels, TargetKind::Resource, matcher).is_none() {
        return Vec::new();
    }
    items
        .into_iter()
        .filter(|item| {
            evaluate_target(
                &levels,
                CheckTarget::ResourceTemplate(template_of(item)),
                matcher,
            )
            .is_some()
        })
        .collect()
}

fn filter_prompts_for<'a, T>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    server: &str,
    items: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    let Some(levels) = active_levels(principals, server) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|item| {
            evaluate_target(
                &levels,
                CheckTarget::Prompt(name_of(item)),
                &NeverMatchResources,
            )
            .is_some()
        })
        .collect()
}
