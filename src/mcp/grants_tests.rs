use super::*;

/// Simple stub matcher for unit tests: rejects dot segments (`..`), encoded
/// slashes (`%2f`/`%2F`) and double-encoding (`%25`), matches exact equality
/// and `/`-ended prefixes, and checks fixed-prefix template overlap (before the
/// first `{`).
struct StubResourceMatcher;

impl StubResourceMatcher {
    fn has_forbidden_encoding(value: &str) -> bool {
        let lower = value.to_ascii_lowercase();
        value.is_empty() || lower.contains("..") || lower.contains("%2f") || lower.contains("%25")
    }
}

impl ResourceMatcher for StubResourceMatcher {
    fn is_admissible_uri(&self, uri: &str) -> bool {
        !Self::has_forbidden_encoding(uri)
    }

    fn is_admissible_template(&self, template: &str) -> bool {
        !Self::has_forbidden_encoding(template)
    }

    fn matches(&self, grant: &str, uri: &str) -> bool {
        if !self.is_admissible_uri(uri) {
            return false;
        }
        if grant.ends_with('/') {
            uri.starts_with(grant)
        } else {
            uri == grant
        }
    }

    fn matches_template(&self, grant: &str, template: &str) -> bool {
        if !self.is_admissible_template(template) {
            return false;
        }
        let fixed = match template.find('{') {
            Some(idx) => &template[..idx],
            None => template,
        };
        if grant.ends_with('/') {
            fixed.starts_with(grant) || grant.starts_with(fixed)
        } else {
            grant.starts_with(fixed)
        }
    }

    fn covers_template(&self, grant: &str, template: &str) -> bool {
        if !self.is_admissible_template(template) {
            return false;
        }
        let Some(idx) = template.find('{') else {
            return self.matches(grant, template);
        };
        let fixed = &template[..idx];
        grant.ends_with('/') && fixed.starts_with(grant)
    }
}

fn matcher() -> StubResourceMatcher {
    StubResourceMatcher
}

#[test]
fn empty_grants_deny_tools_call_by_default() {
    // Arrange
    let grants = PrincipalGrants::new();
    let req = McpRequest::ToolsCall {
        server: "files".into(),
        name: "read".into(),
    };

    // Act
    let decision = decide(&grants, &req, &matcher());

    // Assert
    assert_eq!(
        decision,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: Some(TargetKind::Tool),
            server: "files".into(),
            missing_target: Some("read".into()),
        }
    );
}

#[test]
fn org_tool_grant_allows_matching_tools_call_and_denies_other_tools() {
    // Arrange
    let grants = PrincipalGrants::new().with_grant(
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")).with_id("g1"),
    );
    let allowed_req = McpRequest::ToolsCall {
        server: "files".into(),
        name: "read".into(),
    };
    let denied_req = McpRequest::ToolsCall {
        server: "files".into(),
        name: "delete".into(),
    };

    // Act
    let allowed = decide(&grants, &allowed_req, &matcher());
    let denied = decide(&grants, &denied_req, &matcher());

    // Assert
    assert!(allowed.is_allowed());
    assert_eq!(
        denied,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: Some(TargetKind::Tool),
            server: "files".into(),
            missing_target: Some("delete".into()),
        }
    );
}

#[test]
fn empty_org_denies_even_when_team_member_and_key_have_grants() {
    // Arrange: ADR 0009 section 3 & scenario 21 — org is the ceiling.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Team, McpTarget::server_all("slack")),
        Grant::mcp(PrincipalLevel::Member, McpTarget::server_all("slack")),
        Grant::mcp(PrincipalLevel::Key, McpTarget::server_all("slack")),
    ]);
    let req = McpRequest::ToolsCall {
        server: "slack".into(),
        name: "post".into(),
    };

    // Act
    let decision = decide(&grants, &req, &matcher());

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn team_grant_narrows_org_ceiling() {
    // Arrange: ADR 0009 scenario 21.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "read")),
    ]);

    // Act
    let read = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let write = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "write".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(read.is_allowed());
    assert!(write.is_denied());
}

#[test]
fn empty_key_level_narrows_nothing() {
    // Arrange: Org and Team have entries for `files`, Member and Key have none.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "read")),
    ]);
    let req = McpRequest::ToolsCall {
        server: "files".into(),
        name: "read".into(),
    };

    // Act
    let decision = decide(&grants, &req, &matcher());

    // Assert
    assert!(decision.is_allowed());
}

#[test]
fn multiple_narrowing_levels_intersect_and_missing_levels_do_not_narrow() {
    // Arrange: Org grants `files:*`, Team grants `tool:*`, Key narrows to `read`.
    // Member has no entries so it narrows nothing.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")),
        Grant::mcp(
            PrincipalLevel::Team,
            McpTarget::kind_all("files", TargetKind::Tool),
        ),
        Grant::mcp(PrincipalLevel::Key, McpTarget::tool("files", "read")),
    ]);

    // Act
    let read = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let write = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "write".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(read.is_allowed());
    assert!(write.is_denied());
}

#[test]
fn grants_for_another_server_do_not_leak_or_narrow() {
    // Arrange: Org grants `files:tool:read`; Team has a grant only on `search`
    // (must neither grant `search` without Org nor narrow `files`).
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("search", "web")),
    ]);

    // Act
    let files_read = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let search_web = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "search".into(),
            name: "web".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(files_read.is_allowed());
    assert!(search_web.is_denied());
}

#[test]
fn server_wildcard_covers_tools_resources_and_prompts() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::server_all("docs"),
    )]);

    // Act
    let tool = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "docs".into(),
            name: "search".into(),
        },
        &matcher(),
    );
    let resource = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "docs".into(),
            uri: "file:///docs/a.md".into(),
        },
        &matcher(),
    );
    let prompt = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "docs".into(),
            name: "summarise".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(tool.is_allowed());
    assert!(resource.is_allowed());
    assert!(prompt.is_allowed());
}

#[test]
fn kind_wildcard_covers_only_its_own_kind() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::kind_all("docs", TargetKind::Tool),
    )]);

    // Act
    let tool = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "docs".into(),
            name: "anything".into(),
        },
        &matcher(),
    );
    let resource = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "docs".into(),
            uri: "file:///docs/a.md".into(),
        },
        &matcher(),
    );
    let prompt = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "docs".into(),
            name: "summarise".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(tool.is_allowed());
    assert!(resource.is_denied());
    assert!(prompt.is_denied());
}

#[test]
fn kind_isolation_prevents_tool_grant_from_allowing_resource_or_prompt() {
    // Arrange: ADR 0009 scenario 15.
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("docs", "read"),
    )]);

    // Act
    let resource = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "docs".into(),
            uri: "file:///docs/a.md".into(),
        },
        &matcher(),
    );
    let prompt = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "docs".into(),
            name: "summarise".into(),
        },
        &matcher(),
    );

    // Assert
    assert_eq!(
        resource,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: Some(TargetKind::Resource),
            server: "docs".into(),
            missing_target: Some("file:///docs/a.md".into()),
        }
    );
    assert_eq!(
        prompt,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: Some(TargetKind::Prompt),
            server: "docs".into(),
            missing_target: Some("summarise".into()),
        }
    );
}

#[test]
fn kind_all_with_non_wildcard_name_does_not_act_as_server_wildcard() {
    // Arrange: malformed `All` target whose name is not `*`.
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::new("docs", TargetKind::All, "read"),
    )]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "docs".into(),
            name: "read".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn resources_read_uses_resource_matcher_for_exact_and_prefix_grants() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::resource("docs", "file:///docs/"),
        ),
        Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::resource("docs", "x://host/exact"),
        ),
    ]);

    // Act
    let prefix_hit = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "docs".into(),
            uri: "file:///docs/a.md".into(),
        },
        &matcher(),
    );
    let exact_hit = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "docs".into(),
            uri: "x://host/exact".into(),
        },
        &matcher(),
    );
    let miss = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "docs".into(),
            uri: "file:///secrets/key".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(prefix_hit.is_allowed());
    assert!(exact_hit.is_allowed());
    assert!(miss.is_denied());
}

#[test]
fn prompts_get_allows_matching_prompt_and_denies_other_prompts() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::prompt("docs", "summarise"),
    )]);

    // Act
    let allowed = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "docs".into(),
            name: "summarise".into(),
        },
        &matcher(),
    );
    let denied = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "docs".into(),
            name: "translate".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(allowed.is_allowed());
    assert!(denied.is_denied());
}

#[test]
fn completion_complete_requires_grant_for_prompt_resource_or_template() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::prompt("docs", "summarise")),
        Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::resource("docs", "file:///docs/"),
        ),
    ]);

    // Act
    let ok_prompt = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "docs".into(),
            target: CompletionTarget::Prompt("summarise".into()),
        },
        &matcher(),
    );
    let bad_prompt = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "docs".into(),
            target: CompletionTarget::Prompt("other".into()),
        },
        &matcher(),
    );
    let ok_resource = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "docs".into(),
            target: CompletionTarget::Resource("file:///docs/a.md".into()),
        },
        &matcher(),
    );
    let ok_template = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "docs".into(),
            target: CompletionTarget::ResourceTemplate("file:///docs/{name}".into()),
        },
        &matcher(),
    );
    let bad_template = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "docs".into(),
            target: CompletionTarget::ResourceTemplate("file:///secrets/{name}".into()),
        },
        &matcher(),
    );

    // Assert
    assert!(ok_prompt.is_allowed());
    assert!(bad_prompt.is_denied());
    assert!(ok_resource.is_allowed());
    assert!(ok_template.is_allowed());
    assert!(bad_template.is_denied());
}

#[test]
fn server_discover_is_allowed_with_any_effective_grant_and_denied_without_one() {
    // Arrange
    let with_grant = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("files", "read"),
    )]);
    let without_grant = PrincipalGrants::new();

    // Act
    let allowed = decide(
        &with_grant,
        &McpRequest::ServerDiscover {
            server: "files".into(),
        },
        &matcher(),
    );
    let denied = decide(
        &without_grant,
        &McpRequest::ServerDiscover {
            server: "files".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(allowed.is_allowed());
    assert_eq!(
        denied,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: Some(TargetKind::All),
            server: "files".into(),
            missing_target: None,
        }
    );
}

#[test]
fn server_discover_is_denied_when_org_and_team_grants_are_disjoint() {
    // Arrange: Org grants `tool:read`, Team grants only `tool:write` ->
    // intersection is empty, so caller has NO effective grant on `files`.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "write")),
    ]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::ServerDiscover {
            server: "files".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn list_methods_are_allowed_when_caller_has_any_grant_on_server_and_denied_with_none() {
    // Arrange: ADR 0009 scenario 15 — caller with only a tool grant can call
    // resources/list and prompts/list (which will then filter to empty), while
    // a caller with no grant on the server is refused.
    let tool_only = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("docs", "read"),
    )]);
    let empty = PrincipalGrants::new();
    let list_requests = [
        McpRequest::ToolsList {
            server: "docs".into(),
        },
        McpRequest::ResourcesList {
            server: "docs".into(),
        },
        McpRequest::ResourceTemplatesList {
            server: "docs".into(),
        },
        McpRequest::PromptsList {
            server: "docs".into(),
        },
    ];

    // Act + Assert
    for req in &list_requests {
        assert!(decide(&tool_only, req, &matcher()).is_allowed());
        assert!(decide(&empty, req, &matcher()).is_denied());
    }
}

#[test]
fn subscriptions_listen_is_denied_even_with_server_wildcard() {
    // Arrange: ADR 0009 section 7 ruling 1 (#96) & scenario 15.
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::server_all("docs"),
    )]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::SubscriptionsListen {
            server: "docs".into(),
        },
        &matcher(),
    );

    // Assert
    assert_eq!(
        decision,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: None,
            server: "docs".into(),
            missing_target: None,
        }
    );
}

#[test]
fn unnamed_method_is_denied_even_with_server_wildcard() {
    // Arrange: ADR 0009 section 1 deny-by-default for unnamed methods.
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::server_all("docs"),
    )]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::Other {
            server: "docs".into(),
            method: "experimental/futureMethod".into(),
        },
        &matcher(),
    );

    // Assert
    assert_eq!(
        decision,
        Decision::Denied {
            reason: MCP_NOT_ALLOWED,
            missing_kind: None,
            server: "docs".into(),
            missing_target: Some("experimental/futureMethod".into()),
        }
    );
}

#[test]
fn multiple_grants_within_the_same_level_union_before_intersecting() {
    // Arrange: two entries at the same level (`Team`, the same union rule 6a
    // uses for `IdpGroup`) union together under the Org ceiling.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "list")),
    ]);

    // Act
    let read = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let list = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "list".into(),
        },
        &matcher(),
    );
    let delete = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "delete".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(read.is_allowed());
    assert!(list.is_allowed());
    assert!(delete.is_denied());
}

#[test]
fn filter_tools_keeps_only_allowed_tools() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "list")),
    ]);
    let tools = ["read", "write", "list", "delete"];

    // Act
    let visible = filter_tools(&grants, "files", tools, |t| t);

    // Assert
    assert_eq!(visible, vec!["read", "list"]);
}

#[test]
fn filter_resources_keeps_only_allowed_resources() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::resource("docs", "file:///docs/"),
    )]);
    let uris = [
        "file:///docs/a.md",
        "file:///secrets/b.md",
        "file:///docs/sub/c.md",
    ];

    // Act
    let visible = filter_resources(&grants, "docs", uris, |u| u, &matcher());

    // Assert
    assert_eq!(visible, vec!["file:///docs/a.md", "file:///docs/sub/c.md"]);
}

#[test]
fn filter_resource_templates_keeps_only_matching_templates() {
    // Arrange: ADR 0009 scenario 20.
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::resource("docs", "file:///docs/"),
    )]);
    let templates = ["file:///docs/{name}", "file:///secrets/{name}"];

    // Act
    let visible = filter_resource_templates(&grants, "docs", templates, |t| t, &matcher());

    // Assert
    assert_eq!(visible, vec!["file:///docs/{name}"]);
}

#[test]
fn filter_prompts_keeps_only_allowed_prompts() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::prompt("docs", "summarise"),
    )]);
    let prompts = ["summarise", "translate", "rewrite"];

    // Act
    let visible = filter_prompts(&grants, "docs", prompts, |p| p);

    // Assert
    assert_eq!(visible, vec!["summarise"]);
}

#[test]
fn filter_lists_return_empty_when_caller_only_has_other_kind_grant() {
    // Arrange: ADR 0009 scenario 15.
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("docs", "read"),
    )]);

    // Act
    let resources = filter_resources(&grants, "docs", ["file:///docs/a.md"], |u| u, &matcher());
    let templates =
        filter_resource_templates(&grants, "docs", ["file:///docs/{name}"], |t| t, &matcher());
    let prompts = filter_prompts(&grants, "docs", ["summarise"], |p| p);

    // Assert
    assert!(resources.is_empty());
    assert!(templates.is_empty());
    assert!(prompts.is_empty());
}

#[test]
fn filter_resource_templates_returns_empty_when_org_and_team_resource_grants_are_disjoint() {
    // Arrange: Org grants `file:///docs/a/`, Team grants `file:///docs/b/` —
    // disjoint, so no expanded URI of `file:///docs/{name}` could satisfy both.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::resource("docs", "file:///docs/a/"),
        ),
        Grant::mcp(
            PrincipalLevel::Team,
            McpTarget::resource("docs", "file:///docs/b/"),
        ),
    ]);

    // Act
    let visible =
        filter_resource_templates(&grants, "docs", ["file:///docs/{name}"], |t| t, &matcher());

    // Assert
    assert!(visible.is_empty());
}

#[test]
fn delegation_chain_intersects_person_and_agent_grants() {
    // Arrange: ADR 0009 scenario 7 — agent has `files:tool:*`, person has only
    // `files:tool:read`.
    let person = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("files", "read"),
    )]);
    let agent = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::kind_all("files", TargetKind::Tool),
    )]);
    let chain = PrincipalChain::from_principals([person, agent]);

    // Act
    let read = decide_chain(
        &chain,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let write = decide_chain(
        &chain,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "write".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(read.is_allowed());
    assert!(write.is_denied());
}

#[test]
fn delegation_chain_denies_server_discover_when_person_and_agent_are_disjoint() {
    // Arrange: each principal has a grant on `files`, but their intersection
    // is empty.
    let person = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("files", "read"),
    )]);
    let agent = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("files", "write"),
    )]);
    let chain = PrincipalChain::from_principals([person, agent]);

    // Act
    let decision = decide_chain(
        &chain,
        &McpRequest::ServerDiscover {
            server: "files".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn delegation_chain_filters_lists_to_the_intersection() {
    // Arrange
    let person = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "list")),
    ]);
    let agent = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "list")),
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "write")),
    ]);
    let chain = PrincipalChain::from_principals([person, agent]);

    // Act
    let visible = chain.filter_tools("files", ["read", "list", "write"], |t| t);

    // Assert
    assert_eq!(visible, vec!["list"]);
}

#[test]
fn empty_delegation_chain_denies_everything() {
    // Arrange
    let chain = PrincipalChain::new();

    // Act
    let decision = decide_chain(
        &chain,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn allowed_decision_records_matched_grants() {
    // Arrange
    let org_grant =
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")).with_id("org-all");
    let team_grant =
        Grant::mcp(PrincipalLevel::Team, McpTarget::tool("files", "read")).with_id("team-read");
    let grants = PrincipalGrants::from_grants([org_grant.clone(), team_grant.clone()]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );

    // Assert
    assert_eq!(
        decision,
        Decision::Allowed {
            matched_grants: vec![
                MatchedGrant {
                    principal_index: 0,
                    grant: org_grant,
                },
                MatchedGrant {
                    principal_index: 0,
                    grant: team_grant,
                },
            ],
        }
    );
}

#[test]
fn empty_target_name_is_denied_even_with_wildcard() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::server_all("files"),
    )]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: String::new(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn resource_template_denied_when_levels_match_through_disjoint_grants() {
    // Arrange: org allows file:///d/a/ and file:///x; team allows file:///d/b/
    // and file:///x. No concrete URI under file:///d/{n} is allowed by both.
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::resource("s", "file:///d/a/"),
        ),
        Grant::mcp(PrincipalLevel::Org, McpTarget::resource("s", "file:///x")),
        Grant::mcp(
            PrincipalLevel::Team,
            McpTarget::resource("s", "file:///d/b/"),
        ),
        Grant::mcp(PrincipalLevel::Team, McpTarget::resource("s", "file:///x")),
    ]);

    // Act
    let listed = filter_resource_templates(&grants, "s", ["file:///d/{n}"], |t| t, &matcher());
    let completion = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "s".into(),
            target: CompletionTarget::ResourceTemplate("file:///d/{n}".into()),
        },
        &matcher(),
    );

    // Assert
    assert!(listed.is_empty(), "disjoint template must not be listed");
    assert!(
        completion.is_denied(),
        "disjoint template completion must be denied"
    );
}

#[test]
fn resource_template_allowed_when_narrowed_prefix_is_effective() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::resource("s", "file:///d/")),
        Grant::mcp(
            PrincipalLevel::Team,
            McpTarget::resource("s", "file:///d/a/"),
        ),
    ]);

    // Act
    let listed = filter_resource_templates(
        &grants,
        "s",
        ["file:///d/{n}", "file:///d/a/{n}", "file:///d/b/{n}"],
        |t| t,
        &matcher(),
    );
    let covered = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "s".into(),
            target: CompletionTarget::ResourceTemplate("file:///d/a/{n}".into()),
        },
        &matcher(),
    );
    let broader = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "s".into(),
            target: CompletionTarget::ResourceTemplate("file:///d/{n}".into()),
        },
        &matcher(),
    );
    let denied = decide(
        &grants,
        &McpRequest::CompletionComplete {
            server: "s".into(),
            target: CompletionTarget::ResourceTemplate("file:///d/b/{n}".into()),
        },
        &matcher(),
    );

    // Assert: `resources/templates/list` shows any overlapping template, while
    // `completion/complete` requires the effective prefix grant to cover every
    // possible expansion of the template.
    assert_eq!(listed, vec!["file:///d/{n}", "file:///d/a/{n}"]);
    assert!(covered.is_allowed());
    assert!(broader.is_denied());
    assert!(denied.is_denied());
}

#[test]
fn wildcards_still_refuse_inadmissible_resource_uris_and_templates() {
    // Arrange: both server:* and resource:* must still enforce URI/template
    // admissibility (ADR 0009 section 3).
    let server_star = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::server_all("docs"),
    )]);
    let resource_star = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::kind_all("docs", TargetKind::Resource),
    )]);
    let bad_uris = [
        "file:///docs/../secrets",
        "file:///docs/..%2fsecrets",
        "file:///docs/%252e%252e/secrets",
    ];
    let bad_templates = [
        "file:///docs/../{name}",
        "file:///docs/%2f/{name}",
        "file:///docs/%252f/{name}",
    ];

    for grants in [&server_star, &resource_star] {
        for uri in bad_uris {
            // Act & Assert
            let read = decide(
                grants,
                &McpRequest::ResourcesRead {
                    server: "docs".into(),
                    uri: uri.into(),
                },
                &matcher(),
            );
            let complete = decide(
                grants,
                &McpRequest::CompletionComplete {
                    server: "docs".into(),
                    target: CompletionTarget::Resource(uri.into()),
                },
                &matcher(),
            );
            assert!(read.is_denied(), "wildcard must refuse {uri}");
            assert!(complete.is_denied(), "wildcard must refuse {uri}");
        }

        for template in bad_templates {
            let complete = decide(
                grants,
                &McpRequest::CompletionComplete {
                    server: "docs".into(),
                    target: CompletionTarget::ResourceTemplate(template.into()),
                },
                &matcher(),
            );
            assert!(complete.is_denied(), "wildcard must refuse {template}");
        }

        let listed_uris = filter_resources(
            grants,
            "docs",
            ["file:///docs/ok.md", "file:///docs/../secrets"],
            |u| u,
            &matcher(),
        );
        let listed_templates = filter_resource_templates(
            grants,
            "docs",
            ["file:///docs/{name}", "file:///docs/../{name}"],
            |t| t,
            &matcher(),
        );
        assert_eq!(listed_uris, vec!["file:///docs/ok.md"]);
        assert_eq!(listed_templates, vec!["file:///docs/{name}"]);
    }
}

#[test]
fn server_discover_records_server_wildcard_grant_when_covering() {
    // Arrange
    let org_star =
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")).with_id("org-star");
    let org_tool = Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::kind_all("files", TargetKind::Tool),
    )
    .with_id("org-tool-star");
    let team_star =
        Grant::mcp(PrincipalLevel::Team, McpTarget::server_all("files")).with_id("team-star");
    let grants = PrincipalGrants::from_grants([org_tool, org_star.clone(), team_star.clone()]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::ServerDiscover {
            server: "files".into(),
        },
        &matcher(),
    );

    // Assert
    assert_eq!(
        decision,
        Decision::Allowed {
            matched_grants: vec![
                MatchedGrant {
                    principal_index: 0,
                    grant: org_star,
                },
                MatchedGrant {
                    principal_index: 0,
                    grant: team_star,
                },
            ],
        }
    );
}

#[test]
fn delegation_chain_records_principal_index_on_matched_grants() {
    // Arrange
    let person_grant =
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")).with_id("person-read");
    let agent_grant =
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")).with_id("agent-all");
    let chain = PrincipalChain::from_principals([
        PrincipalGrants::from_grants([person_grant.clone()]),
        PrincipalGrants::from_grants([agent_grant.clone()]),
    ]);

    // Act
    let decision = chain.decide(
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );

    // Assert
    assert_eq!(
        decision,
        Decision::Allowed {
            matched_grants: vec![
                MatchedGrant {
                    principal_index: 0,
                    grant: person_grant,
                },
                MatchedGrant {
                    principal_index: 1,
                    grant: agent_grant,
                },
            ],
        }
    );
}

#[test]
fn team_entry_of_another_kind_narrows_tools_to_nothing() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("files")),
        Grant::mcp(
            PrincipalLevel::Team,
            McpTarget::prompt("files", "summarise"),
        ),
    ]);

    // Act
    let tool_call = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let listed_tools = filter_tools(&grants, "files", ["read", "write"], |t| t);
    let prompt_get = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "files".into(),
            name: "summarise".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(tool_call.is_denied());
    assert!(listed_tools.is_empty());
    assert!(prompt_get.is_allowed());
}

#[test]
fn team_server_wildcard_never_widens_org_tool_grant() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Team, McpTarget::server_all("files")),
    ]);

    // Act
    let read = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let write = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "write".into(),
        },
        &matcher(),
    );
    let resource = decide(
        &grants,
        &McpRequest::ResourcesRead {
            server: "files".into(),
            uri: "file:///docs/a.md".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(read.is_allowed());
    assert!(write.is_denied());
    assert!(resource.is_denied());
}

#[test]
fn client_sent_star_name_is_not_treated_as_wildcard() {
    // Arrange
    let grants = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::tool("files", "read"),
    )]);

    // Act
    let decision = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "*".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}

#[test]
fn org_prefix_with_team_exact_lists_only_exact_resource() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::resource("docs", "file:///docs/"),
        ),
        Grant::mcp(
            PrincipalLevel::Team,
            McpTarget::resource("docs", "file:///docs/a.md"),
        ),
    ]);

    // Act
    let listed = filter_resources(
        &grants,
        "docs",
        [
            "file:///docs/a.md",
            "file:///docs/b.md",
            "file:///other/a.md",
        ],
        |u| u,
        &matcher(),
    );

    // Assert
    assert_eq!(listed, vec!["file:///docs/a.md"]);
}

#[test]
fn chain_principal_with_team_grant_and_no_org_grant_denies_everything() {
    // Arrange
    let person = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Org,
        McpTarget::server_all("files"),
    )]);
    let agent = PrincipalGrants::from_grants([Grant::mcp(
        PrincipalLevel::Team,
        McpTarget::server_all("files"),
    )]);
    let chain = PrincipalChain::from_principals([person, agent]);

    // Act
    let call = chain.decide(
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let discover = chain.decide(
        &McpRequest::ServerDiscover {
            server: "files".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(call.is_denied());
    assert!(discover.is_denied());
}

#[test]
fn server_tool_and_prompt_names_compare_case_sensitively() {
    // Arrange
    let grants = PrincipalGrants::from_grants([
        Grant::mcp(PrincipalLevel::Org, McpTarget::tool("files", "read")),
        Grant::mcp(PrincipalLevel::Org, McpTarget::prompt("files", "summarise")),
    ]);

    // Act
    let wrong_server_case = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "Files".into(),
            name: "read".into(),
        },
        &matcher(),
    );
    let wrong_tool_case = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "files".into(),
            name: "Read".into(),
        },
        &matcher(),
    );
    let wrong_prompt_case = decide(
        &grants,
        &McpRequest::PromptsGet {
            server: "files".into(),
            name: "Summarise".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(wrong_server_case.is_denied());
    assert!(wrong_tool_case.is_denied());
    assert!(wrong_prompt_case.is_denied());
}

#[test]
fn mcp_target_is_valid_rejects_malformed_shapes_and_star_server_is_denied() {
    // Arrange & Assert: McpTarget::is_valid
    assert!(McpTarget::server_all("files").is_valid());
    assert!(McpTarget::tool("files", "read").is_valid());
    assert!(!McpTarget::server_all("*").is_valid());
    assert!(!McpTarget::new("", TargetKind::Tool, "read").is_valid());
    assert!(!McpTarget::new("files", TargetKind::Tool, "").is_valid());
    assert!(!McpTarget::new("files", TargetKind::All, "read").is_valid());

    // Act: even if a star-server grant is constructed directly, it cannot match.
    let grants =
        PrincipalGrants::from_grants([Grant::mcp(PrincipalLevel::Org, McpTarget::server_all("*"))]);
    let decision = decide(
        &grants,
        &McpRequest::ToolsCall {
            server: "*".into(),
            name: "read".into(),
        },
        &matcher(),
    );

    // Assert
    assert!(decision.is_denied());
}
