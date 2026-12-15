//! Pure in-memory MCP allowlist evaluation and list filtering (ADR 0009
//! section 3).
//!
//! No I/O, no storage, no router wiring. Resource URI matching goes through
//! [`ResourceMatcher`] so allowlist semantics stay decoupled from URI parsing
//! and normalisation.
//!
//! Server slugs, tool names and prompt names are compared case-sensitively
//! (exact byte equality). Endpoints must never case-fold server slugs, tool
//! names or prompt names before calling [`decide`] or the list filters.
//!
//! # Shape for milestone 6a
//!
//! ADR 0009 section 5 requires one allowlist data model shared between LLM
//! models and MCP targets:
//!
//! - [`Target`] is `#[non_exhaustive]` and currently holds [`Target::Mcp`];
//!   milestone 6a adds a `Model(...)` variant without introducing a second
//!   allowlist system.
//! - Bucketing and missing-ceiling behaviour belong to each target family's
//!   scope rather than to the evaluator: MCP servers deny by default when
//!   [`PrincipalLevel::Org`] has no entry, whereas milestone 6a's model scope
//!   can allow all when no org allowlist exists while reusing the same
//!   evaluator.
//! - [`PrincipalLevel`] is `#[non_exhaustive]` and currently holds
//!   [`PrincipalLevel::Org`], [`PrincipalLevel::Team`],
//!   [`PrincipalLevel::Member`] and [`PrincipalLevel::Key`]. Every level is
//!   evaluated as the union of its own entries, and levels with at least one
//!   entry in the target's scope are intersected. Milestone 6a adds `IdpGroup`
//!   (all of a caller's groups unioned into that one level) and `Agent` without
//!   changing the evaluation algorithm.
//! - [`PrincipalChain`] evaluates the intersection across a person and every
//!   verified agent in an RFC 8693 `act` delegation chain (ADR 0009 section 3).

use std::collections::{BTreeMap, BTreeSet};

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
///
/// Server slugs, tool names and prompt names are compared case-sensitively.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct McpTarget {
    pub server: String,
    pub kind: TargetKind,
    pub name: String,
}

impl McpTarget {
    /// Constructs a target from its parts.
    ///
    /// Malformed targets (such as server `"*"`, empty server or name, or
    /// `TargetKind::All` with a name other than `"*"`) never match at
    /// evaluation time and silently narrow a server to nothing at lower levels;
    /// callers accepting grants from seed files or the admin API must validate
    /// them with [`Self::is_valid`] at ingress.
    #[must_use]
    pub fn new(server: impl Into<String>, kind: TargetKind, name: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            kind,
            name: name.into(),
        }
    }

    /// Returns `true` when this target is well-formed for storage and
    /// evaluation: non-empty server slug other than `"*"`, non-empty name, and
    /// `name == "*"` whenever `kind == TargetKind::All`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.server.is_empty()
            && self.server != "*"
            && !self.name.is_empty()
            && (self.kind != TargetKind::All || self.name == "*")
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
/// prefix) against a requested URI or a resource template, and checks whether a
/// requested URI or template is admissible.
///
/// Implemented by the URI module (`src/mcp/uri.rs`) using RFC 3986
/// normalisation and traversal refusals; stubbed in unit tests so allowlist
/// evaluation can be tested independently.
///
/// The evaluator calls [`Self::is_admissible_uri`] and
/// [`Self::is_admissible_template`] on every resource and template check —
/// including wildcard grants (`resource:*` and `server:*`) — so ADR 0009
/// section 3's dot-segment, encoded-slash and double-encoding refusals cannot
/// be bypassed by wildcards.
pub trait ResourceMatcher {
    /// Returns `true` if `uri` is a well-formed, admissible resource URI
    /// (passes RFC 3986 parsing and contains no dot segments, encoded slashes
    /// or double-encoding).
    fn is_admissible_uri(&self, uri: &str) -> bool;

    /// Returns `true` if `template` is a well-formed, admissible URI template
    /// (its literal segments contain no dot segments, encoded slashes or
    /// double-encoding).
    fn is_admissible_template(&self, template: &str) -> bool;

    /// Returns `true` if `grant` allows reading `uri`.
    fn matches(&self, grant: &str, uri: &str) -> bool;

    /// Returns `true` if `template` can expand to a URI that `grant` would
    /// allow (used for `resources/templates/list`, ADR 0009 section 3).
    fn matches_template(&self, grant: &str, template: &str) -> bool;

    /// Returns `true` if `grant` covers every possible expansion of `template`
    /// (used for `completion/complete`, where completion values are returned
    /// unfiltered and an exact or narrower grant must not escalate to a broader
    /// template).
    fn covers_template(&self, grant: &str, template: &str) -> bool;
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

/// A grant that satisfied an allowed decision, paired with the 0-based index of
/// the principal in the [`PrincipalChain`] it came from (`0` for
/// single-principal [`decide`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MatchedGrant {
    pub principal_index: usize,
    pub grant: Grant,
}

/// Result of evaluating an MCP request against a principal's grants or a
/// delegation chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allowed {
        /// The grants that satisfied the request, with each grant's principal
        /// index in the chain, for decision records.
        matched_grants: Vec<MatchedGrant>,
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

/// The bucket key and missing-ceiling policy for a target family.
///
/// Milestone 6a adds a `Models` scope returning [`CeilingAbsent::AllowAll`] so
/// `Target::Model` reuses [`active_levels`] and [`evaluate_target`] without
/// introducing a second evaluator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetScope<'a> {
    McpServer(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CeilingAbsent {
    /// An org with no entry in this scope denies everything (MCP).
    DenyAll,
    /// An org with no entry in this scope imposes no org ceiling (milestone 6a
    /// models: existing deployments allow all models when no allowlist exists).
    #[allow(dead_code)]
    AllowAll,
}

impl TargetScope<'_> {
    const fn ceiling_absent_means(self) -> CeilingAbsent {
        match self {
            Self::McpServer(_) => CeilingAbsent::DenyAll,
        }
    }

    fn is_valid(self) -> bool {
        match self {
            Self::McpServer(server) => !server.is_empty() && server != "*",
        }
    }
}

impl Target {
    fn scope(&self) -> TargetScope<'_> {
        match self {
            Self::Mcp(mcp) => TargetScope::McpServer(&mcp.server),
        }
    }
}

struct LevelBucket<'a> {
    principal_index: usize,
    grants: Vec<&'a Grant>,
}

#[derive(Clone, Copy)]
enum CheckTarget<'a> {
    Tool(&'a str),
    Resource(&'a str),
    Prompt(&'a str),
}

struct NeverMatchResources;

impl ResourceMatcher for NeverMatchResources {
    fn is_admissible_uri(&self, _uri: &str) -> bool {
        false
    }

    fn is_admissible_template(&self, _template: &str) -> bool {
        false
    }

    fn matches(&self, _grant: &str, _uri: &str) -> bool {
        false
    }

    fn matches_template(&self, _grant: &str, _template: &str) -> bool {
        false
    }

    fn covers_template(&self, _grant: &str, _template: &str) -> bool {
        false
    }
}

fn active_levels_for_principal<'a>(
    principal_index: usize,
    principal: &'a PrincipalGrants,
    scope: TargetScope<'_>,
) -> Option<Vec<LevelBucket<'a>>> {
    let mut by_level: BTreeMap<PrincipalLevel, Vec<&'a Grant>> = BTreeMap::new();
    for grant in &principal.entries {
        if grant.target.scope() == scope {
            by_level.entry(grant.level).or_default().push(grant);
        }
    }
    if !by_level.contains_key(&PrincipalLevel::Org) {
        match scope.ceiling_absent_means() {
            CeilingAbsent::DenyAll => return None,
            CeilingAbsent::AllowAll => {}
        }
    }
    Some(
        by_level
            .into_values()
            .map(|grants| LevelBucket {
                principal_index,
                grants,
            })
            .collect(),
    )
}

fn active_levels<'a>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    scope: TargetScope<'_>,
) -> Option<Vec<LevelBucket<'a>>> {
    if !scope.is_valid() {
        return None;
    }
    let mut count = 0usize;
    let mut all_levels = Vec::new();
    for (principal_index, principal) in principals.into_iter().enumerate() {
        count += 1;
        let levels = active_levels_for_principal(principal_index, principal, scope)?;
        all_levels.extend(levels);
    }
    if count == 0 {
        return None;
    }
    Some(all_levels)
}

fn is_server_wildcard(target: &Target) -> bool {
    match target {
        Target::Mcp(mcp) => mcp.kind == TargetKind::All && mcp.name == "*",
    }
}

fn is_wildcard_for_kind(target: &Target, kind: TargetKind) -> bool {
    match target {
        Target::Mcp(mcp) => {
            (mcp.kind == TargetKind::All && mcp.name == "*")
                || (mcp.kind == kind && mcp.name == "*")
        }
    }
}

fn target_matches(target: &Target, check: CheckTarget<'_>, matcher: &dyn ResourceMatcher) -> bool {
    let admissible = match check {
        CheckTarget::Tool(s) | CheckTarget::Prompt(s) => !s.is_empty(),
        CheckTarget::Resource(uri) => !uri.is_empty() && matcher.is_admissible_uri(uri),
    };
    if !admissible {
        return false;
    }

    match target {
        Target::Mcp(mcp) => {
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
                    mcp.kind == TargetKind::Resource
                        && (mcp.name == "*" || matcher.matches(&mcp.name, uri))
                }
            }
        }
    }
}

fn evaluate_target(
    levels: &[LevelBucket<'_>],
    check: CheckTarget<'_>,
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<MatchedGrant>> {
    let mut matched = Vec::new();
    for bucket in levels {
        let mut bucket_matched = false;
        for grant in &bucket.grants {
            if target_matches(&grant.target, check, matcher) {
                matched.push(MatchedGrant {
                    principal_index: bucket.principal_index,
                    grant: (*grant).clone(),
                });
                bucket_matched = true;
            }
        }
        if !bucket_matched {
            return None;
        }
    }
    Some(matched)
}

fn find_all_matching_buckets(
    levels: &[LevelBucket<'_>],
    predicate: impl Fn(&Target) -> bool,
) -> Option<Vec<MatchedGrant>> {
    let mut matched = Vec::new();
    for bucket in levels {
        let mut bucket_matched = false;
        for grant in &bucket.grants {
            if predicate(&grant.target) {
                matched.push(MatchedGrant {
                    principal_index: bucket.principal_index,
                    grant: (*grant).clone(),
                });
                bucket_matched = true;
            }
        }
        if !bucket_matched {
            return None;
        }
    }
    Some(matched)
}

enum EffectiveResources<'a> {
    /// Every active level holds `server:*` or `resource:*`.
    AllWildcard(Vec<MatchedGrant>),
    /// Concrete resource grant strings allowed by every active level, paired
    /// with the grants that satisfied them.
    Concrete(Vec<(&'a str, Vec<MatchedGrant>)>),
}

/// Computes the effective resource grants across `levels`.
///
/// Used for both `completion/complete` on a `ResourceTemplate` and
/// `filter_resource_templates` so that a template is allowed only when some
/// single effective grant (allowed by every active level) can be expanded by
/// the template — never when distinct levels match the template through
/// disjoint grants.
fn effective_resources<'a>(
    levels: &[LevelBucket<'a>],
    matcher: &dyn ResourceMatcher,
) -> EffectiveResources<'a> {
    if let Some(wildcard_matched) =
        find_all_matching_buckets(levels, |t| is_wildcard_for_kind(t, TargetKind::Resource))
    {
        return EffectiveResources::AllWildcard(wildcard_matched);
    }

    let mut seen: BTreeSet<&'a str> = BTreeSet::new();
    let mut effective = Vec::new();
    for bucket in levels {
        for grant in &bucket.grants {
            let Target::Mcp(ref mcp) = grant.target;
            if mcp.kind != TargetKind::Resource
                || mcp.name == "*"
                || mcp.name.is_empty()
                || !seen.insert(mcp.name.as_str())
            {
                continue;
            }
            if let Some(matched) =
                evaluate_target(levels, CheckTarget::Resource(&mcp.name), matcher)
            {
                effective.push((mcp.name.as_str(), matched));
            }
        }
    }
    EffectiveResources::Concrete(effective)
}

fn evaluate_resource_template(
    effective: &EffectiveResources<'_>,
    template: &str,
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<MatchedGrant>> {
    if template.is_empty() || !matcher.is_admissible_template(template) {
        return None;
    }
    match effective {
        EffectiveResources::AllWildcard(matched) => Some(matched.clone()),
        EffectiveResources::Concrete(grants) => grants
            .iter()
            .find(|(uri_or_prefix, _)| matcher.matches_template(uri_or_prefix, template))
            .map(|(_, matched)| matched.clone()),
    }
}

fn evaluate_resource_template_for_completion(
    effective: &EffectiveResources<'_>,
    template: &str,
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<MatchedGrant>> {
    if template.is_empty() || !matcher.is_admissible_template(template) {
        return None;
    }
    match effective {
        EffectiveResources::AllWildcard(matched) => Some(matched.clone()),
        EffectiveResources::Concrete(grants) => grants
            .iter()
            .find(|(uri_or_prefix, _)| matcher.covers_template(uri_or_prefix, template))
            .map(|(_, matched)| matched.clone()),
    }
}

/// Checks whether at least one concrete target of `kind` is allowed by every
/// active level in `levels`.
fn find_effective_grant_for_kind(
    levels: &[LevelBucket<'_>],
    kind: TargetKind,
    matcher: &dyn ResourceMatcher,
) -> Option<Vec<MatchedGrant>> {
    // Fast path: every active level holds a wildcard for `kind`.
    if let Some(wildcard_matched) =
        find_all_matching_buckets(levels, |t| is_wildcard_for_kind(t, kind))
    {
        return Some(wildcard_matched);
    }

    // Otherwise, at least one level narrows `kind` to concrete names or URI
    // grants. Because exact names and `/`-ended URI prefixes are totally
    // ordered along any matching URI, a non-empty intersection exists iff at
    // least one concrete grant string in some level is allowed by every level.
    for bucket in levels {
        for grant in &bucket.grants {
            let Target::Mcp(ref mcp) = grant.target;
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
) -> Option<Vec<MatchedGrant>> {
    // Prefer `server:*` when every active level holds it, so decision records
    // for `server/discover` and list methods name the server wildcard that
    // covered the server rather than an arbitrary first kind.
    if let Some(server_wildcards) = find_all_matching_buckets(levels, is_server_wildcard) {
        return Some(server_wildcards);
    }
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
    let Some(levels) = active_levels(principals, TargetScope::McpServer(server)) else {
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
                let effective = effective_resources(&levels, matcher);
                evaluate_resource_template_for_completion(&effective, template, matcher)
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
    let Some(levels) = active_levels(principals, TargetScope::McpServer(server)) else {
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
    let Some(levels) = active_levels(principals, TargetScope::McpServer(server)) else {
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
    let Some(levels) = active_levels(principals, TargetScope::McpServer(server)) else {
        return Vec::new();
    };
    let effective = effective_resources(&levels, matcher);
    items
        .into_iter()
        .filter(|item| evaluate_resource_template(&effective, template_of(item), matcher).is_some())
        .collect()
}

fn filter_prompts_for<'a, T>(
    principals: impl IntoIterator<Item = &'a PrincipalGrants>,
    server: &str,
    items: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    let Some(levels) = active_levels(principals, TargetScope::McpServer(server)) else {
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
