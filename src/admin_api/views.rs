//! Response views in the public vocabulary. The admin service's rows keep
//! the schema's words (`developer_id`, `developer`, `on_unknown_model`,
//! `charge_reservation`), because audit documents are written from them and
//! stay as written; these views are the only place the words change, so the
//! API answers in the names users read: member, `member_id`, `member` and
//! `team_default_member` scopes, `on_unpriced_model` and `hold_estimate`.
//!
//! [`public_audit_entry`] does the same for stored audit rows on the way
//! out, so a row of any age reads the same.

use serde::Serialize;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use super::money::usd;
use crate::{
    admin::{Budget, EntityKind, Membership, Policy, RateLimit, Scope, queries::AuditEntry},
    policy::UnknownModel,
};

/// A membership: a member's place in one team.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct MembershipView {
    id: Uuid,
    org_id: Uuid,
    team_id: Uuid,
    member_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    removed_at: Option<OffsetDateTime>,
}

impl MembershipView {
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.id
    }
}

impl From<Membership> for MembershipView {
    fn from(membership: Membership) -> Self {
        Self {
            id: membership.id,
            org_id: membership.org_id,
            team_id: membership.team_id,
            member_id: membership.developer_id,
            created_at: membership.created_at,
            removed_at: membership.removed_at,
        }
    }
}

/// A budget version, with the scope in the public names and `limit_usd`.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct BudgetView {
    id: Uuid,
    org_id: Uuid,
    scope: String,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    end_user_id: Option<Uuid>,
    period: String,
    limit_micros: Option<i64>,
    limit_tokens: Option<i64>,
    enabled: bool,
    #[serde(with = "time::serde::rfc3339")]
    effective_from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    created_by: String,
    limit_usd: Option<String>,
}

impl BudgetView {
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.id
    }
}

impl From<Budget> for BudgetView {
    fn from(budget: Budget) -> Self {
        Self {
            limit_usd: budget.limit_micros.map(usd),
            scope: Scope::from_stored(&budget.scope)
                .map_or(budget.scope, |scope| scope.label().to_owned()),
            id: budget.id,
            org_id: budget.org_id,
            team_id: budget.team_id,
            membership_id: budget.membership_id,
            key_id: budget.key_id,
            end_user_id: budget.end_user_id,
            period: budget.period,
            limit_micros: budget.limit_micros,
            limit_tokens: budget.limit_tokens,
            enabled: budget.enabled,
            effective_from: budget.effective_from,
            created_at: budget.created_at,
            created_by: budget.created_by,
        }
    }
}

/// A rate-limit version, with the scope in the public vocabulary (`member`).
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RateLimitView {
    id: Uuid,
    org_id: Uuid,
    scope: String,
    team_id: Uuid,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    requests_per_minute: Option<i64>,
    tokens_per_minute: Option<i64>,
    enabled: bool,
    #[serde(with = "time::serde::rfc3339")]
    effective_from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    created_by: String,
}

impl RateLimitView {
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.id
    }
}

impl From<RateLimit> for RateLimitView {
    fn from(rl: RateLimit) -> Self {
        let scope = if rl.scope == "developer" {
            "member".to_owned()
        } else {
            rl.scope
        };
        Self {
            id: rl.id,
            org_id: rl.org_id,
            scope,
            team_id: rl.team_id,
            membership_id: rl.membership_id,
            key_id: rl.key_id,
            requests_per_minute: rl.requests_per_minute,
            tokens_per_minute: rl.tokens_per_minute,
            enabled: rl.enabled,
            effective_from: rl.effective_from,
            created_at: rl.created_at,
            created_by: rl.created_by,
        }
    }
}

/// A policy version; a setting that is `null` inherits.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PolicyView {
    id: Uuid,
    org_id: Uuid,
    team_id: Option<Uuid>,
    on_store_unavailable: Option<String>,
    on_budget_exhausted: Option<String>,
    on_unpriced_model: Option<String>,
    enforcement: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    effective_from: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    created_by: String,
}

impl PolicyView {
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.id
    }
}

impl From<Policy> for PolicyView {
    fn from(policy: Policy) -> Self {
        Self {
            on_unpriced_model: policy.on_unknown_model.map(|stored| {
                UnknownModel::from_stored(&stored)
                    .map_or(stored, |setting| setting.label().to_owned())
            }),
            id: policy.id,
            org_id: policy.org_id,
            team_id: policy.team_id,
            on_store_unavailable: policy.on_store_unavailable,
            on_budget_exhausted: policy.on_budget_exhausted,
            enforcement: policy.enforcement,
            effective_from: policy.effective_from,
            created_at: policy.created_at,
            created_by: policy.created_by,
        }
    }
}

/// An audit row as the API shows it: the admin caller is `changed_by`, the
/// way `created_by` names who made a budget or a policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditEntryView {
    id: i64,
    #[serde(with = "time::serde::rfc3339")]
    at: OffsetDateTime,
    changed_by: String,
    action: String,
    entity_kind: String,
    entity_id: Uuid,
    before: Option<Value>,
    after: Option<Value>,
    request_id: Option<String>,
}

impl AuditEntryView {
    #[must_use]
    pub fn id(&self) -> i64 {
        self.id
    }
}

/// The audit row as the API shows it. Rows are stored once, in the schema's
/// words, and translated here on every read, so none ever needs rewriting:
/// the `developer` entity kind and its `developer.*` actions are a member's,
/// and the top-level keys of the before and after documents are renamed
/// (`developer_id`, `on_unknown_model` with its `charge_reservation` value,
/// and a budget's `scope`). The stored `actor` is shown as `changed_by`,
/// its value as written. Nothing else is touched: a slug that happens to be
/// `developer` stays.
#[must_use]
pub fn public_audit_entry(entry: AuditEntry) -> AuditEntryView {
    let kind = EntityKind::from_stored(&entry.entity_kind);
    AuditEntryView {
        id: entry.id,
        at: entry.at,
        changed_by: entry.caller,
        action: public_action(&entry.action),
        entity_kind: kind.map_or(entry.entity_kind, |kind| kind.label().to_owned()),
        entity_id: entry.entity_id,
        before: entry.before.map(|document| public_document(kind, document)),
        after: entry.after.map(|document| public_document(kind, document)),
        request_id: entry.request_id,
    }
}

/// `developer.create` is `member.create`; any other action is as stored.
fn public_action(action: &str) -> String {
    action
        .strip_prefix("developer.")
        .map_or_else(|| action.to_owned(), |verb| format!("member.{verb}"))
}

/// A stored document with its top-level keys (and the values under the
/// renamed settings) in the public names. Anything but an object is as
/// stored.
fn public_document(kind: Option<EntityKind>, document: Value) -> Value {
    let Value::Object(fields) = document else {
        return document;
    };
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| public_field(kind, key, value))
            .collect(),
    )
}

fn public_field(kind: Option<EntityKind>, key: String, value: Value) -> (String, Value) {
    match key.as_str() {
        "developer_id" => ("member_id".to_owned(), value),
        "on_unknown_model" => (
            "on_unpriced_model".to_owned(),
            relabelled(value, |stored| {
                UnknownModel::from_stored(stored).map(UnknownModel::label)
            }),
        ),
        "scope" if matches!(kind, Some(EntityKind::Budget | EntityKind::RateLimit)) => (
            key,
            relabelled(value, |stored| match stored {
                "developer" => Some("member"),
                other => Scope::from_stored(other).map(Scope::label),
            }),
        ),
        _ => (key, value),
    }
}

/// A string `value` replaced by its public name, if `label` knows it;
/// anything else as stored.
fn relabelled(value: Value, label: impl Fn(&str) -> Option<&'static str>) -> Value {
    value
        .as_str()
        .and_then(label)
        .map_or(value, |label| Value::String(label.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};
    use time::macros::datetime;
    use uuid::Uuid;

    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn json_of(view: &impl serde::Serialize) -> Value {
        serde_json::to_value(view).expect("serialize")
    }

    fn membership() -> Membership {
        Membership {
            id: id(1),
            org_id: id(2),
            team_id: id(3),
            developer_id: id(4),
            created_at: datetime!(2026-11-16 12:00 UTC),
            removed_at: None,
        }
    }

    fn budget(scope: &str) -> Budget {
        Budget {
            id: id(1),
            org_id: id(2),
            scope: scope.to_owned(),
            team_id: None,
            membership_id: Some(id(3)),
            key_id: None,
            end_user_id: None,
            period: "monthly".to_owned(),
            limit_micros: Some(12_500_000),
            limit_tokens: None,
            enabled: true,
            effective_from: datetime!(2026-11-16 12:00 UTC),
            created_at: datetime!(2026-11-16 12:00:01 UTC),
            created_by: "bootstrap-admin".to_owned(),
        }
    }

    fn policy(unpriced: Option<&str>) -> Policy {
        Policy {
            id: id(1),
            org_id: id(2),
            team_id: None,
            on_store_unavailable: Some("block".to_owned()),
            on_budget_exhausted: None,
            on_unknown_model: unpriced.map(str::to_owned),
            enforcement: Some("strict".to_owned()),
            effective_from: datetime!(2026-11-16 12:00 UTC),
            created_at: datetime!(2026-11-16 12:00:01 UTC),
            created_by: "bootstrap-admin".to_owned(),
        }
    }

    fn entry(action: &str, kind: &str, before: Option<Value>, after: Option<Value>) -> AuditEntry {
        AuditEntry {
            id: 7,
            at: datetime!(2026-11-16 12:00 UTC),
            caller: "bootstrap-admin".to_owned(),
            action: action.to_owned(),
            entity_kind: kind.to_owned(),
            entity_id: id(9),
            before,
            after,
            request_id: Some("req_garmr_1".to_owned()),
        }
    }

    #[test]
    fn a_membership_names_its_member_as_member_id() {
        // Act
        let view = json_of(&MembershipView::from(membership()));

        // Assert
        assert_eq!(
            view,
            json!({
                "id": id(1),
                "org_id": id(2),
                "team_id": id(3),
                "member_id": id(4),
                "created_at": "2026-11-16T12:00:00Z",
                "removed_at": null,
            })
        );
    }

    #[test]
    fn a_removed_membership_shows_when() {
        // Arrange
        let removed = Membership {
            removed_at: Some(datetime!(2026-11-17 08:30 UTC)),
            ..membership()
        };

        // Act
        let view = json_of(&MembershipView::from(removed));

        // Assert
        assert_eq!(view["removed_at"], "2026-11-17T08:30:00Z");
        assert_eq!(MembershipView::from(membership()).id(), id(1));
    }

    #[test]
    fn a_budget_shows_its_scope_in_the_public_names() {
        // Arrange
        let stored_and_shown = [
            ("org", "org"),
            ("team", "team"),
            ("team_default_developer", "team_default_member"),
            ("developer", "member"),
        ];

        for (stored, shown) in stored_and_shown {
            // Act
            let view = json_of(&BudgetView::from(budget(stored)));

            // Assert
            assert_eq!(view["scope"], shown, "{stored}");
        }
    }

    #[test]
    fn a_budget_lists_every_field_with_its_dollar_twin() {
        // Act
        let view = json_of(&BudgetView::from(budget("developer")));

        // Assert
        assert_eq!(
            view,
            json!({
                "id": id(1),
                "org_id": id(2),
                "scope": "member",
                "team_id": null,
                "membership_id": id(3),
                "key_id": null,
                "end_user_id": null,
                "period": "monthly",
                "limit_micros": 12_500_000,
                "limit_tokens": null,
                "enabled": true,
                "effective_from": "2026-11-16T12:00:00Z",
                "created_at": "2026-11-16T12:00:01Z",
                "created_by": "bootstrap-admin",
                "limit_usd": "12.50",
            })
        );
        assert_eq!(BudgetView::from(budget("org")).id(), id(1));
    }

    #[test]
    fn a_budget_without_a_dollar_limit_has_no_dollar_twin() {
        // Arrange
        let tokens_only = Budget {
            limit_micros: None,
            limit_tokens: Some(5000),
            ..budget("org")
        };

        // Act
        let view = json_of(&BudgetView::from(tokens_only));

        // Assert
        assert_eq!(view["limit_usd"], Value::Null);
        assert_eq!(view["limit_tokens"], 5000);
    }

    #[test]
    fn a_policy_shows_its_unpriced_model_setting_under_the_public_name() {
        // Act
        let held = json_of(&PolicyView::from(policy(Some("charge_reservation"))));
        let blocked = json_of(&PolicyView::from(policy(Some("block"))));
        let inherited = json_of(&PolicyView::from(policy(None)));

        // Assert
        assert_eq!(
            held,
            json!({
                "id": id(1),
                "org_id": id(2),
                "team_id": null,
                "on_store_unavailable": "block",
                "on_budget_exhausted": null,
                "on_unpriced_model": "hold_estimate",
                "enforcement": "strict",
                "effective_from": "2026-11-16T12:00:00Z",
                "created_at": "2026-11-16T12:00:01Z",
                "created_by": "bootstrap-admin",
            })
        );
        assert_eq!(blocked["on_unpriced_model"], "block");
        assert_eq!(inherited["on_unpriced_model"], Value::Null);
        assert_eq!(PolicyView::from(policy(None)).id(), id(1));
    }

    #[test]
    fn no_view_has_an_old_name() {
        // Arrange
        let views = [
            json_of(&MembershipView::from(membership())),
            json_of(&BudgetView::from(budget("team_default_developer"))),
            json_of(&PolicyView::from(policy(Some("charge_reservation")))),
        ];

        for view in views {
            // Assert
            let text = view.to_string();
            for old in [
                "developer",
                "on_unknown_model",
                "charge_reservation",
                "team_default_developer",
            ] {
                assert!(!text.contains(old), "{old} in {text}");
            }
        }
    }

    #[test]
    fn an_audit_entry_for_a_developer_is_a_member_entry() {
        // Arrange
        let stored = entry("developer.create", "developer", None, None);

        // Act
        let shown = public_audit_entry(stored.clone());

        // Assert
        assert_eq!(shown.action, "member.create");
        assert_eq!(shown.entity_kind, "member");
        assert_eq!(
            (
                shown.id,
                shown.at,
                &shown.changed_by,
                shown.entity_id,
                &shown.before,
                &shown.after,
                &shown.request_id,
            ),
            (
                stored.id,
                stored.at,
                &stored.caller,
                stored.entity_id,
                &stored.before,
                &stored.after,
                &stored.request_id,
            ),
            "nothing else about the entry changes"
        );
    }

    #[test]
    fn an_audit_entry_shows_its_caller_as_changed_by_and_no_actor() {
        // Arrange
        let stored = entry("org.create", "org", None, None);

        // Act
        let shown = json_of(&public_audit_entry(stored));

        // Assert
        assert_eq!(shown["changed_by"], "bootstrap-admin");
        for gone in ["actor", "caller"] {
            assert!(shown.get(gone).is_none(), "{gone} in {shown}");
        }
    }

    #[test]
    fn only_a_developer_action_prefix_is_translated() {
        let cases = [
            ("developer.update", "member.update"),
            ("membership.add", "membership.add"),
            ("org.create", "org.create"),
            ("developers.create", "developers.create"),
            ("developer", "developer"),
        ];
        for (stored, shown) in cases {
            // Act
            let public = public_audit_entry(entry(stored, "org", None, None));

            // Assert
            assert_eq!(public.action, shown, "{stored}");
        }
    }

    #[test]
    fn other_entity_kinds_keep_their_names() {
        for kind in [
            "org",
            "team",
            "membership",
            "key",
            "budget",
            "policy",
            "price_override",
            "admin_key",
            "something_new",
        ] {
            // Act
            let public = public_audit_entry(entry("x.y", kind, None, None));

            // Assert
            assert_eq!(public.entity_kind, kind);
        }
    }

    #[test]
    fn a_membership_document_names_its_member_as_member_id() {
        // Arrange
        let document = json!({"id": id(1), "developer_id": id(4), "team_id": id(3)});

        // Act
        let public =
            public_audit_entry(entry("membership.add", "membership", None, Some(document)));

        // Assert
        assert_eq!(
            public.after,
            Some(json!({"id": id(1), "member_id": id(4), "team_id": id(3)}))
        );
    }

    #[test]
    fn a_policy_document_shows_the_unpriced_model_setting_under_the_public_name() {
        // Arrange
        let before = json!({"on_unknown_model": "block", "enforcement": "strict"});
        let after = json!({"on_unknown_model": "charge_reservation", "enforcement": null});

        // Act
        let public = public_audit_entry(entry("policy.set", "policy", Some(before), Some(after)));

        // Assert
        assert_eq!(
            public.before,
            Some(json!({"on_unpriced_model": "block", "enforcement": "strict"}))
        );
        assert_eq!(
            public.after,
            Some(json!({"on_unpriced_model": "hold_estimate", "enforcement": null}))
        );
    }

    #[test]
    fn an_inherited_unpriced_model_setting_stays_null_under_the_new_key() {
        // Act
        let public = public_audit_entry(entry(
            "policy.set",
            "policy",
            None,
            Some(json!({"on_unknown_model": null})),
        ));

        // Assert
        assert_eq!(public.after, Some(json!({"on_unpriced_model": null})));
    }

    #[test]
    fn a_budget_document_shows_its_scope_in_the_public_names() {
        for (stored, shown) in [
            ("developer", "member"),
            ("team_default_developer", "team_default_member"),
            ("team", "team"),
            ("org", "org"),
        ] {
            // Arrange
            let document = json!({"scope": stored, "period": "daily"});

            // Act
            let public = public_audit_entry(entry(
                "budget.create",
                "budget",
                Some(document.clone()),
                Some(document),
            ));

            // Assert
            let expected = Some(json!({"scope": shown, "period": "daily"}));
            assert_eq!(public.before, expected, "{stored}");
            assert_eq!(public.after, expected, "{stored}");
        }
    }

    #[test]
    fn a_scope_outside_a_budget_document_is_left_alone() {
        // Arrange
        let document = json!({"scope": "developer"});

        // Act
        let public = public_audit_entry(entry("team.update", "team", None, Some(document.clone())));

        // Assert
        assert_eq!(public.after, Some(document));
    }

    #[test]
    fn a_value_that_merely_looks_like_an_old_name_is_left_alone() {
        // Arrange: a slug and a display name that happen to be old names.
        let document = json!({
            "slug": "developer",
            "display_name": "charge_reservation",
            "name": "on_unknown_model",
        });

        // Act
        let public = public_audit_entry(entry("team.create", "team", None, Some(document.clone())));

        // Assert
        assert_eq!(public.after, Some(document));
    }

    #[test]
    fn only_top_level_keys_are_translated() {
        // Arrange
        let document =
            json!({"nested": {"developer_id": 1, "on_unknown_model": "charge_reservation"}});

        // Act
        let public = public_audit_entry(entry("x.y", "policy", None, Some(document.clone())));

        // Assert
        assert_eq!(public.after, Some(document));
    }

    #[test]
    fn an_unknown_stored_setting_is_shown_as_stored() {
        // Act
        let public = public_audit_entry(entry(
            "policy.set",
            "policy",
            None,
            Some(json!({"on_unknown_model": "later", "scope": 5})),
        ));

        // Assert
        assert_eq!(
            public.after,
            Some(json!({"on_unpriced_model": "later", "scope": 5}))
        );
    }

    #[test]
    fn a_document_that_is_not_an_object_passes_through() {
        // Act
        let public = public_audit_entry(entry(
            "x.y",
            "policy",
            Some(json!(["developer_id"])),
            Some(json!("on_unknown_model")),
        ));

        // Assert
        assert_eq!(public.before, Some(json!(["developer_id"])));
        assert_eq!(public.after, Some(json!("on_unknown_model")));
    }

    #[test]
    fn translating_is_the_same_for_a_row_of_any_age() {
        // Arrange: a row as stored today, and one already in the public
        // names.
        let document = json!({"slug": "alice"});
        let stored = entry(
            "developer.update",
            "developer",
            Some(document.clone()),
            Some(document.clone()),
        );
        let public = entry(
            "member.update",
            "member",
            Some(document.clone()),
            Some(document),
        );

        // Act
        let from_stored = public_audit_entry(stored);
        let from_public = public_audit_entry(public);

        // Assert: the public names are not stored names, so nothing shifts.
        assert_eq!(from_stored, from_public);
        assert_eq!(from_public.entity_kind, "member");
    }

    /// The keys `value` serialises with.
    fn keys_of(value: &impl Serialize) -> BTreeSet<String> {
        match json_of(value) {
            Value::Object(fields) => fields.into_iter().map(|(key, _)| key).collect(),
            other => panic!("not an object: {other}"),
        }
    }

    /// What `view` lacks of `row`, and what it adds: the row's keys under
    /// their public names (`renamed`: row key, view key), against the
    /// view's keys but for those that exist only in the view (`view_only`).
    fn parity_gaps(
        row: &impl Serialize,
        view: &impl Serialize,
        renamed: &[(&str, &str)],
        view_only: &[&str],
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let expected: BTreeSet<String> = keys_of(row)
            .into_iter()
            .map(|key| {
                renamed
                    .iter()
                    .find(|(row_key, _)| *row_key == key)
                    .map_or(key, |(_, view_key)| (*view_key).to_owned())
            })
            .collect();
        let shown: BTreeSet<String> = keys_of(view)
            .into_iter()
            .filter(|key| !view_only.contains(&key.as_str()))
            .collect();
        (
            expected.difference(&shown).cloned().collect(),
            shown.difference(&expected).cloned().collect(),
        )
    }

    fn assert_parity(
        row: &impl Serialize,
        view: &impl Serialize,
        renamed: &[(&str, &str)],
        view_only: &[&str],
    ) {
        let (missing, added) = parity_gaps(row, view, renamed, view_only);
        assert!(
            missing.is_empty() && added.is_empty(),
            "the view lacks {missing:?} and adds {added:?}"
        );
    }

    #[test]
    fn a_membership_view_has_every_column_of_its_row() {
        // Arrange: every optional column set, so none is missing from the
        // row's keys for being empty.
        let row = Membership {
            removed_at: Some(datetime!(2026-11-17 08:30 UTC)),
            ..membership()
        };

        // Act + Assert
        assert_parity(
            &row,
            &MembershipView::from(row.clone()),
            &[("developer_id", "member_id")],
            &[],
        );
    }

    #[test]
    fn a_budget_view_has_every_column_of_its_row_and_the_dollar_twin() {
        // Arrange
        let row = Budget {
            team_id: Some(id(5)),
            limit_tokens: Some(1_000),
            ..budget("developer")
        };

        // Act + Assert
        assert_parity(&row, &BudgetView::from(row.clone()), &[], &["limit_usd"]);
    }

    #[test]
    fn a_policy_view_has_every_column_of_its_row() {
        // Arrange
        let row = Policy {
            team_id: Some(id(5)),
            on_budget_exhausted: Some("block".to_owned()),
            ..policy(Some("charge_reservation"))
        };

        // Act + Assert
        assert_parity(
            &row,
            &PolicyView::from(row.clone()),
            &[("on_unknown_model", "on_unpriced_model")],
            &[],
        );
    }

    #[test]
    fn an_audit_view_has_every_field_of_its_entry() {
        // Arrange: both documents set, so neither is missing for being null.
        let row = entry(
            "x.y",
            "org",
            Some(json!({"slug": "a"})),
            Some(json!({"slug": "b"})),
        );

        // Act + Assert
        assert_parity(
            &row,
            &public_audit_entry(row.clone()),
            &[("caller", "changed_by")],
            &[],
        );
    }

    #[derive(Serialize)]
    struct ToyRow {
        id: u8,
        old_name: u8,
        added_later: u8,
    }

    #[derive(Serialize)]
    struct ToyView {
        id: u8,
        new_name: u8,
        total_usd: u8,
    }

    #[test]
    fn the_parity_check_reports_a_column_the_view_does_not_have() {
        // Arrange
        let row = ToyRow {
            id: 1,
            old_name: 2,
            added_later: 3,
        };
        let view = ToyView {
            id: 1,
            new_name: 2,
            total_usd: 4,
        };

        // Act
        let (missing, added) =
            parity_gaps(&row, &view, &[("old_name", "new_name")], &["total_usd"]);

        // Assert: a column added to the row is reported until the view has it.
        assert_eq!(missing, BTreeSet::from(["added_later".to_owned()]));
        assert!(added.is_empty(), "{added:?}");
    }

    #[test]
    fn the_parity_check_reports_a_renamed_key_nobody_mapped_and_a_stray_view_key() {
        // Arrange
        let row = ToyRow {
            id: 1,
            old_name: 2,
            added_later: 3,
        };
        let view = ToyView {
            id: 1,
            new_name: 2,
            total_usd: 4,
        };

        // Act: the rename and the view-only key are not declared.
        let (missing, added) = parity_gaps(&row, &view, &[], &[]);

        // Assert
        assert_eq!(
            missing,
            BTreeSet::from(["added_later".to_owned(), "old_name".to_owned()])
        );
        assert_eq!(
            added,
            BTreeSet::from(["new_name".to_owned(), "total_usd".to_owned()])
        );
    }
}
