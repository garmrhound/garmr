//! A budget's scope in the public vocabulary, apart from the schema's.
//!
//! The schema stores `developer` and `team_default_developer` (`budgets_scope_known`).
//! Users write and read `member` and `team_default_member`; the old names
//! are still accepted as input until Garmr 1.0. The mapping lives here, at
//! the edge: the service and the schema keep their names.

use serde::Deserialize;

use crate::alias::{Rename, SCOPE_MEMBER, SCOPE_TEAM_DEFAULT_MEMBER, Spellings};

/// Whom a budget applies to, as users name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Org,
    Team,
    /// The budget every member of a team gets.
    TeamDefaultMember,
    Member,
    /// One gateway key's own budget inside its member's (milestone 5b slice 2).
    Key,
    /// Org-level plan template for first-sight end-user budgets (5b slice 3).
    EndUserPlan,
    /// One asserted end user's budget (milestone 5b slice 3).
    EndUser,
}

impl Scope {
    /// The name shown in output.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team => "team",
            Self::TeamDefaultMember => "team_default_member",
            Self::Member => "member",
            Self::Key => "key",
            Self::EndUserPlan => "end_user_plan",
            Self::EndUser => "end_user",
        }
    }

    /// The scope stored as `value` in `budgets.scope`, the schema's name.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "org" => Some(Self::Org),
            "team" => Some(Self::Team),
            "team_default_developer" => Some(Self::TeamDefaultMember),
            "developer" => Some(Self::Member),
            "key" => Some(Self::Key),
            "end_user_plan" => Some(Self::EndUserPlan),
            "end_user" => Some(Self::EndUser),
            _ => None,
        }
    }
}

/// What a seed file or an admin request may write for a scope: the public
/// names, and the old ones, read until Garmr 1.0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeInput {
    Org,
    Team,
    TeamDefaultMember,
    Member,
    Key,
    EndUserPlan,
    EndUser,
    /// Deprecated spelling of `TeamDefaultMember`.
    TeamDefaultDeveloper,
    /// Deprecated spelling of `Member`.
    Developer,
}

impl ScopeInput {
    /// The scope this input stands for, and the rename if it was spelled
    /// the old way.
    #[must_use]
    pub fn resolve(self) -> (Scope, Option<Rename>) {
        let scope = match self {
            Self::Org => Scope::Org,
            Self::Team => Scope::Team,
            Self::TeamDefaultMember | Self::TeamDefaultDeveloper => Scope::TeamDefaultMember,
            Self::Member | Self::Developer => Scope::Member,
            Self::Key => Scope::Key,
            Self::EndUserPlan => Scope::EndUserPlan,
            Self::EndUser => Scope::EndUser,
        };
        let old = self
            .spelling()
            .and_then(|(rename, old)| old.then_some(rename));
        (scope, old)
    }

    /// The scope this input stands for, noting in `spellings` which
    /// spelling of its rename was used (see [`Self::spelling`]).
    #[must_use]
    pub fn resolve_noting(self, spellings: &mut Spellings) -> Scope {
        if let Some((rename, old)) = self.spelling() {
            spellings.saw(rename, old);
        }
        self.resolve().0
    }

    /// Which rename this value belongs to and whether it is the old
    /// spelling, for [`crate::alias::Spellings::saw`]: the new spelling
    /// counts too, so a document using both is caught. `None` for `org` and
    /// `team`, which were never renamed.
    #[must_use]
    pub fn spelling(self) -> Option<(Rename, bool)> {
        match self {
            Self::Org | Self::Team | Self::Key | Self::EndUserPlan | Self::EndUser => None,
            Self::TeamDefaultMember => Some((SCOPE_TEAM_DEFAULT_MEMBER, false)),
            Self::TeamDefaultDeveloper => Some((SCOPE_TEAM_DEFAULT_MEMBER, true)),
            Self::Member => Some((SCOPE_MEMBER, false)),
            Self::Developer => Some((SCOPE_MEMBER, true)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct Input {
        scope: ScopeInput,
    }

    fn input(value: &str) -> ScopeInput {
        let parsed: Input = toml::from_str(&format!("scope = \"{value}\"")).expect("parse");
        parsed.scope
    }

    #[test]
    fn the_input_type_reads_the_new_names_and_the_old_ones() {
        // Act
        let resolved = [
            "org",
            "team",
            "team_default_member",
            "member",
            "team_default_developer",
            "developer",
        ]
        .map(input)
        .map(ScopeInput::resolve);

        // Assert: an old spelling is the same scope, flagged with its rename.
        assert_eq!(
            resolved,
            [
                (Scope::Org, None),
                (Scope::Team, None),
                (Scope::TeamDefaultMember, None),
                (Scope::Member, None),
                (Scope::TeamDefaultMember, Some(SCOPE_TEAM_DEFAULT_MEMBER)),
                (Scope::Member, Some(SCOPE_MEMBER)),
            ]
        );
    }

    #[test]
    fn the_input_type_says_which_spelling_of_which_rename_it_is() {
        // Act
        let spellings = [
            "org",
            "team",
            "team_default_member",
            "member",
            "team_default_developer",
            "developer",
        ]
        .map(input)
        .map(ScopeInput::spelling);

        // Assert: `org` and `team` were never renamed.
        assert_eq!(
            spellings,
            [
                None,
                None,
                Some((SCOPE_TEAM_DEFAULT_MEMBER, false)),
                Some((SCOPE_MEMBER, false)),
                Some((SCOPE_TEAM_DEFAULT_MEMBER, true)),
                Some((SCOPE_MEMBER, true)),
            ]
        );
    }

    #[test]
    fn resolving_notes_the_old_spelling_and_only_that() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let scopes = ["org", "member", "team_default_developer"]
            .map(input)
            .map(|scope| scope.resolve_noting(&mut spellings));
        let notices = spellings
            .finish()
            .expect("different renames are independent");

        // Assert: one notice, for the old spelling only.
        assert_eq!(
            scopes,
            [Scope::Org, Scope::Member, Scope::TeamDefaultMember]
        );
        let renames: Vec<_> = notices.iter().map(|notice| notice.rename()).collect();
        assert_eq!(renames, [SCOPE_TEAM_DEFAULT_MEMBER]);
    }

    #[test]
    fn resolving_both_spellings_of_one_scope_is_refused() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let scopes = ["member", "developer"]
            .map(input)
            .map(|scope| scope.resolve_noting(&mut spellings));

        // Assert: the same scope twice, and a refusal for the rename.
        assert_eq!(scopes, [Scope::Member; 2]);
        assert_eq!(spellings.finish().unwrap_err(), SCOPE_MEMBER);
    }

    #[test]
    fn an_unknown_scope_is_refused_by_the_input_type() {
        // Act
        let parsed = toml::from_str::<Input>("scope = \"everyone\"");

        // Assert
        assert!(parsed.is_err());
    }

    #[test]
    fn a_misspelt_scope_error_offers_no_old_name() {
        // Arrange
        let source = "scope = \"membr\"";
        let error = toml::from_str::<Input>(source).expect_err("must fail");

        // Act
        let message = crate::toml_error::RedactedParseError::new(source, &error).message;

        // Assert
        assert_eq!(
            message,
            "unknown variant …, expected one of `org`, `team`, `team_default_member`, `member`, `key`, `end_user_plan`, `end_user`"
        );
    }

    #[test]
    fn labels_use_the_new_names() {
        // Assert
        let labels = [
            Scope::Org,
            Scope::Team,
            Scope::TeamDefaultMember,
            Scope::Member,
        ]
        .map(Scope::label);
        assert_eq!(labels, ["org", "team", "team_default_member", "member"]);
    }

    #[test]
    fn stored_scopes_are_read_by_the_schema_names() {
        // Assert: the values `Resolved::scope()` writes and `budgets_scope_known` allows.
        assert_eq!(Scope::from_stored("org"), Some(Scope::Org));
        assert_eq!(Scope::from_stored("team"), Some(Scope::Team));
        assert_eq!(
            Scope::from_stored("team_default_developer"),
            Some(Scope::TeamDefaultMember)
        );
        assert_eq!(Scope::from_stored("developer"), Some(Scope::Member));
    }

    #[test]
    fn the_new_names_and_stray_values_are_not_stored_scopes() {
        // Assert
        for value in ["member", "team_default_member", "Org", "", "everyone"] {
            assert_eq!(Scope::from_stored(value), None, "{value}");
        }
    }
}
