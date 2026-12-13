//! Active MCP allowlist grants held inside [`super::ControlSnapshot`].
//!
//! Indexed by principal (org, team, member, key) so the MCP endpoint can
//! assemble a caller's [`PrincipalGrants`] in four hash-map lookups without
//! touching Postgres.

use std::collections::HashMap;

use uuid::Uuid;

use crate::{
    identity::Identity,
    mcp::grants::{Grant, PrincipalGrants, PrincipalLevel, Target},
};

/// Which principal an allowlist grant is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrantPrincipal {
    Org { org_id: Uuid },
    Team { org_id: Uuid, team_id: Uuid },
    Member { org_id: Uuid, developer_id: Uuid },
    Key { org_id: Uuid, key_id: Uuid },
}

impl GrantPrincipal {
    /// The [`PrincipalLevel`] corresponding to this principal.
    #[must_use]
    pub const fn level(self) -> PrincipalLevel {
        match self {
            Self::Org { .. } => PrincipalLevel::Org,
            Self::Team { .. } => PrincipalLevel::Team,
            Self::Member { .. } => PrincipalLevel::Member,
            Self::Key { .. } => PrincipalLevel::Key,
        }
    }
}

/// Every active MCP allowlist grant in a [`super::ControlSnapshot`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct McpGrants {
    by_org: HashMap<Uuid, Vec<Grant>>,
    by_team: HashMap<(Uuid, Uuid), Vec<Grant>>,
    by_member: HashMap<(Uuid, Uuid), Vec<Grant>>,
    by_key: HashMap<(Uuid, Uuid), Vec<Grant>>,
    count: usize,
    refused_rows: usize,
}

impl McpGrants {
    /// An empty grant store (denies everything).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one stored row that failed Rust-side validation on snapshot load
    /// (replaced with a never-matching sentinel so its level still narrows).
    pub fn record_refused(&mut self) {
        self.refused_rows += 1;
    }

    /// Number of stored rows that failed Rust-side validation when this grant
    /// store was loaded.
    #[must_use]
    pub const fn refused_rows(&self) -> usize {
        self.refused_rows
    }

    /// Records one active grant for `principal`.
    pub fn push(&mut self, principal: GrantPrincipal, id: Option<String>, target: Target) {
        let grant = Grant {
            id,
            level: principal.level(),
            target,
        };
        match principal {
            GrantPrincipal::Org { org_id } => {
                self.by_org.entry(org_id).or_default().push(grant);
            }
            GrantPrincipal::Team { org_id, team_id } => {
                self.by_team
                    .entry((org_id, team_id))
                    .or_default()
                    .push(grant);
            }
            GrantPrincipal::Member {
                org_id,
                developer_id,
            } => {
                self.by_member
                    .entry((org_id, developer_id))
                    .or_default()
                    .push(grant);
            }
            GrantPrincipal::Key { org_id, key_id } => {
                self.by_key.entry((org_id, key_id)).or_default().push(grant);
            }
        }
        self.count += 1;
    }

    /// Total number of active grants held.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Whether no grants are held.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Assembles the caller's [`PrincipalGrants`] across all four levels
    /// (org, team, member, key).
    #[must_use]
    pub fn for_identity(&self, identity: &Identity) -> PrincipalGrants {
        let org = self.by_org.get(&identity.org_id).into_iter().flatten();
        let team = self
            .by_team
            .get(&(identity.org_id, identity.team_id))
            .into_iter()
            .flatten();
        let member = self
            .by_member
            .get(&(identity.org_id, identity.developer_id))
            .into_iter()
            .flatten();
        let key = self
            .by_key
            .get(&(identity.org_id, identity.key_id))
            .into_iter()
            .flatten();
        PrincipalGrants::from_grants(org.chain(team).chain(member).chain(key).cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::ControlSnapshot,
        identity::test_support::alice,
        mcp::grants::{McpTarget, TargetKind},
    };

    #[test]
    fn grants_for_identity_combines_all_four_levels_for_that_caller_only() {
        // Arrange
        let caller = alice();
        let other_org = Uuid::from_u128(0x9999);
        let other_team = Uuid::from_u128(0x8888);
        let other_dev = Uuid::from_u128(0x7777);
        let other_key = Uuid::from_u128(0x6666);

        let mut grants = McpGrants::new();
        grants.push(
            GrantPrincipal::Org {
                org_id: caller.org_id,
            },
            Some("g-org".to_owned()),
            Target::Mcp(McpTarget::server_all("files")),
        );
        grants.push(
            GrantPrincipal::Team {
                org_id: caller.org_id,
                team_id: caller.team_id,
            },
            Some("g-team".to_owned()),
            Target::Mcp(McpTarget::kind_all("files", TargetKind::Tool)),
        );
        grants.push(
            GrantPrincipal::Member {
                org_id: caller.org_id,
                developer_id: caller.developer_id,
            },
            Some("g-member".to_owned()),
            Target::Mcp(McpTarget::tool("files", "read")),
        );
        grants.push(
            GrantPrincipal::Key {
                org_id: caller.org_id,
                key_id: caller.key_id,
            },
            Some("g-key".to_owned()),
            Target::Mcp(McpTarget::tool("files", "read")),
        );
        // Unrelated grants that must not leak to `caller`.
        grants.push(
            GrantPrincipal::Org { org_id: other_org },
            Some("g-other-org".to_owned()),
            Target::Mcp(McpTarget::server_all("secret")),
        );
        grants.push(
            GrantPrincipal::Team {
                org_id: caller.org_id,
                team_id: other_team,
            },
            Some("g-other-team".to_owned()),
            Target::Mcp(McpTarget::tool("files", "delete")),
        );
        grants.push(
            GrantPrincipal::Member {
                org_id: caller.org_id,
                developer_id: other_dev,
            },
            Some("g-other-dev".to_owned()),
            Target::Mcp(McpTarget::tool("files", "delete")),
        );
        grants.push(
            GrantPrincipal::Key {
                org_id: caller.org_id,
                key_id: other_key,
            },
            Some("g-other-key".to_owned()),
            Target::Mcp(McpTarget::tool("files", "delete")),
        );
        let snapshot = ControlSnapshot::default().with_mcp_grants(grants);

        // Act
        let resolved = snapshot.grants_for(&caller);

        // Assert
        assert_eq!(snapshot.mcp_grants().len(), 8);
        assert_eq!(resolved.entries().len(), 4);
        assert_eq!(
            resolved
                .entries()
                .iter()
                .map(|grant| (grant.level, grant.id.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (PrincipalLevel::Org, Some("g-org")),
                (PrincipalLevel::Team, Some("g-team")),
                (PrincipalLevel::Member, Some("g-member")),
                (PrincipalLevel::Key, Some("g-key")),
            ]
        );
    }

    #[test]
    fn default_snapshot_has_empty_mcp_grants() {
        // Arrange
        let snapshot = ControlSnapshot::default();

        // Act
        let resolved = snapshot.grants_for(&alice());

        // Assert
        assert!(snapshot.mcp_grants().is_empty());
        assert!(resolved.entries().is_empty());
    }
}
