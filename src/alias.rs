//! Renamed names, read as aliases until Garmr 1.0.
//!
//! A name renamed in the vocabulary freeze is accepted in its old spelling,
//! with a notice, and refused when one document spells it both ways. Plain
//! `#[serde(alias = …)]` can't do that (it can't say which spelling was
//! read, and its duplicate-field check stops at one struct), so each
//! surface (the config file, the seed file, an admin API request) declares
//! both spellings and resolves them here with a [`Spellings`].
//!
//! Output never uses an old name. A [`Deprecation`] notice is the one
//! exception: it names the old spelling so the operator can find it.

use std::fmt;

/// One renamed name: the old spelling, read until Garmr 1.0, and its
/// replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rename {
    pub old: &'static str,
    pub new: &'static str,
    /// The refusal when a document uses both: static, names both, never a
    /// value from the document. Every rename has one, but a rename that no
    /// document can spell both ways never shows it; those say so
    /// ([`UPSTREAM_TABLE`], [`ORG_MEMBERS_PATH`], [`MEMBER_PATH`]).
    pub both: &'static str,
    /// For a name read from TOML (the config and the seed): the old
    /// spelling bare, as serde prints it in an "expected …" list, which
    /// [`DEPRECATED_SPELLINGS`] must hold. `None` for a name only the admin
    /// API reads.
    pub old_toml: Option<&'static str>,
}

/// `[metrics] per_developer`, in the config.
pub const PER_MEMBER: Rename = Rename {
    old: "[metrics] per_developer",
    new: "[metrics] per_member",
    both: "[metrics] sets both per_member and per_developer (deprecated): keep per_member",
    old_toml: Some("per_developer"),
};

/// The `[upstream]` table, in the config. Both forms are refused where the
/// providers are validated, with the entry named, so nothing records the new
/// spelling of this rename and its `both` text is never shown: it is here
/// because every rename has one.
pub const UPSTREAM_TABLE: Rename = Rename {
    old: "[upstream]",
    new: "a [[providers]] entry with slug = \"anthropic\"",
    both: "the anthropic provider is set by both [upstream] (deprecated) and a [[providers]] \
           entry: keep the [[providers]] entry",
    old_toml: Some("upstream"),
};

/// `[[developers]]`, in the seed file.
pub const MEMBERS_TABLE: Rename = Rename {
    old: "[[developers]]",
    new: "[[members]]",
    both: "the seed has both [[members]] and [[developers]] (deprecated): keep [[members]]",
    old_toml: Some("developers"),
};

/// `developer = "…"` in a seed entry.
pub const MEMBER_KEY: Rename = Rename {
    old: "the seed key developer",
    new: "the seed key member",
    both: "the seed uses both member and developer (deprecated) as a key: keep member",
    old_toml: Some("developer"),
};

/// `scope = "developer"`, in the seed file and the admin API.
pub const SCOPE_MEMBER: Rename = Rename {
    old: "scope = \"developer\"",
    new: "scope = \"member\"",
    both: "scope \"member\" and scope \"developer\" (deprecated) are both used: keep \"member\"",
    old_toml: Some("developer"),
};

/// `scope = "team_default_developer"`, in the seed file and the admin API.
pub const SCOPE_TEAM_DEFAULT_MEMBER: Rename = Rename {
    old: "scope = \"team_default_developer\"",
    new: "scope = \"team_default_member\"",
    both: "scope \"team_default_member\" and scope \"team_default_developer\" (deprecated) are \
           both used: keep \"team_default_member\"",
    old_toml: Some("team_default_developer"),
};

/// `on_unknown_model`, the policy key, in the seed file and the admin API.
pub const ON_UNPRICED_MODEL: Rename = Rename {
    old: "on_unknown_model",
    new: "on_unpriced_model",
    both: "on_unpriced_model and on_unknown_model (deprecated) are both used: keep \
           on_unpriced_model",
    old_toml: Some("on_unknown_model"),
};

/// The policy value `charge_reservation`, in the seed file and the admin API.
pub const HOLD_ESTIMATE: Rename = Rename {
    old: "the value charge_reservation",
    new: "hold_estimate",
    both: "hold_estimate and charge_reservation (deprecated) are both used: keep hold_estimate",
    old_toml: Some("charge_reservation"),
};

/// The admin API body field `developer_id`.
pub const MEMBER_ID: Rename = Rename {
    old: "developer_id",
    new: "member_id",
    both: "member_id and developer_id (deprecated) are both set: keep member_id",
    old_toml: None,
};

/// The admin API path `/admin/v1/orgs/{id}/developers`. A path is not a
/// document: it is deprecated by being called (`Deprecation::from`), never
/// picked or recorded in a [`Spellings`], so its `both` text is never shown;
/// it is here because every rename has one.
pub const ORG_MEMBERS_PATH: Rename = Rename {
    old: "/admin/v1/orgs/{id}/developers",
    new: "/admin/v1/orgs/{id}/members",
    both: "the path uses both members and developers (deprecated): keep members",
    old_toml: None,
};

/// The admin API path `/admin/v1/developers/{id}`. As [`ORG_MEMBERS_PATH`],
/// its `both` text is never shown.
pub const MEMBER_PATH: Rename = Rename {
    old: "/admin/v1/developers/{id}",
    new: "/admin/v1/members/{id}",
    both: "the path uses both members and developers (deprecated): keep members",
    old_toml: None,
};

/// Every deprecated spelling a TOML field or variant list can offer, bare as
/// serde prints it: the [`Rename::old_toml`] of each rename read from TOML
/// (a test holds the two in step, both ways). `toml_error` filters them out
/// of "expected …" tails, so an error never suggests an old name.
pub const DEPRECATED_SPELLINGS: &[&str] = &[
    "per_developer",
    "upstream",
    "developers",
    "developer",
    "team_default_developer",
    "on_unknown_model",
    "charge_reservation",
];

/// A deprecation notice: shown once per load (config, seed) or logged once
/// per admin call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deprecation(Rename);

impl Deprecation {
    #[must_use]
    pub fn rename(self) -> Rename {
        self.0
    }
}

/// The notice for a rename used outside a document's own parse: a path alias
/// is deprecated by being called.
impl From<Rename> for Deprecation {
    fn from(rename: Rename) -> Self {
        Self(rename)
    }
}

impl fmt::Display for Deprecation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is deprecated: use {} (the old name is read until Garmr 1.0)",
            self.0.old, self.0.new
        )
    }
}

/// Logs each notice once, with the old and the new spelling as fields.
pub fn warn_deprecated(notices: &[Deprecation]) {
    for notice in notices {
        tracing::warn!(
            deprecated = notice.rename().old,
            replacement = notice.rename().new,
            "{notice}"
        );
    }
}

/// Which spellings of each rename a document used, in first-use order. Owned
/// by one parse (or one admin request) and consumed by [`Self::finish`].
#[derive(Debug, Default)]
pub struct Spellings {
    seen: Vec<Seen>,
}

#[derive(Debug)]
struct Seen {
    rename: Rename,
    old: bool,
    new: bool,
}

impl Spellings {
    /// The one value of a name written as `new` or `old` in one place. Both
    /// set in the same place is `Err(rename)`.
    ///
    /// # Errors
    /// Both spellings carry a value.
    pub fn pick<T>(
        &mut self,
        rename: Rename,
        new: Option<T>,
        old: Option<T>,
    ) -> Result<Option<T>, Rename> {
        match (new, old) {
            (Some(_), Some(_)) => Err(rename),
            (Some(value), None) => {
                self.saw(rename, false);
                Ok(Some(value))
            }
            (None, Some(value)) => {
                self.saw(rename, true);
                Ok(Some(value))
            }
            (None, None) => Ok(None),
        }
    }

    /// Records a spelling seen without a value to pick (a table name, an
    /// enum variant): the old one if `old`, else the new one.
    pub fn saw(&mut self, rename: Rename, old: bool) {
        let index = self
            .seen
            .iter()
            .position(|seen| seen.rename == rename)
            .unwrap_or_else(|| {
                self.seen.push(Seen {
                    rename,
                    old: false,
                    new: false,
                });
                self.seen.len() - 1
            });
        let seen = &mut self.seen[index];
        if old {
            seen.old = true;
        } else {
            seen.new = true;
        }
    }

    /// The notices, each rename once, in first-use order.
    ///
    /// # Errors
    /// The document used both spellings of one rename, in one place or in
    /// different ones: the first such rename.
    pub fn finish(self) -> Result<Vec<Deprecation>, Rename> {
        let mut notices = Vec::new();
        for seen in self.seen {
            if seen.old && seen.new {
                return Err(seen.rename);
            }
            if seen.old {
                notices.push(Deprecation(seen.rename));
            }
        }
        Ok(notices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Rename; 11] = [
        PER_MEMBER,
        UPSTREAM_TABLE,
        MEMBERS_TABLE,
        MEMBER_KEY,
        SCOPE_MEMBER,
        SCOPE_TEAM_DEFAULT_MEMBER,
        ON_UNPRICED_MODEL,
        HOLD_ESTIMATE,
        MEMBER_ID,
        ORG_MEMBERS_PATH,
        MEMBER_PATH,
    ];

    #[test]
    fn pick_returns_the_new_spelling_without_a_notice() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let picked = spellings.pick(PER_MEMBER, Some(true), None);

        // Assert
        assert_eq!(picked, Ok(Some(true)));
        assert_eq!(spellings.finish(), Ok(vec![]));
    }

    #[test]
    fn pick_returns_the_old_spelling_with_one_notice() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let picked = spellings.pick(PER_MEMBER, None, Some(false));

        // Assert
        assert_eq!(picked, Ok(Some(false)));
        assert_eq!(spellings.finish(), Ok(vec![Deprecation(PER_MEMBER)]));
    }

    #[test]
    fn pick_of_neither_spelling_finds_nothing_and_records_nothing() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let picked: Result<Option<bool>, _> = spellings.pick(PER_MEMBER, None, None);

        // Assert
        assert_eq!(picked, Ok(None));
        assert_eq!(spellings.finish(), Ok(vec![]));
    }

    #[test]
    fn pick_refuses_both_spellings_in_one_place() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let picked = spellings.pick(PER_MEMBER, Some(true), Some(false));

        // Assert
        assert_eq!(picked, Err(PER_MEMBER));
    }

    #[test]
    fn saw_the_old_spelling_makes_a_notice_and_the_new_one_does_not() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        spellings.saw(MEMBERS_TABLE, true);
        spellings.saw(HOLD_ESTIMATE, false);

        // Assert
        assert_eq!(spellings.finish(), Ok(vec![Deprecation(MEMBERS_TABLE)]));
    }

    #[test]
    fn finish_gives_each_rename_one_notice_however_often_it_was_used() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        for _ in 0..3 {
            spellings.saw(MEMBER_KEY, true);
        }
        spellings.pick(MEMBER_KEY, None, Some("alice")).unwrap();

        // Assert
        assert_eq!(spellings.finish(), Ok(vec![Deprecation(MEMBER_KEY)]));
    }

    #[test]
    fn finish_keeps_first_use_order() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        spellings.saw(ON_UNPRICED_MODEL, true);
        spellings.saw(MEMBERS_TABLE, true);
        spellings.saw(ON_UNPRICED_MODEL, true);
        spellings.saw(HOLD_ESTIMATE, true);

        // Assert
        let notices = spellings.finish().unwrap();
        let renames: Vec<_> = notices.into_iter().map(Deprecation::rename).collect();
        assert_eq!(renames, [ON_UNPRICED_MODEL, MEMBERS_TABLE, HOLD_ESTIMATE]);
    }

    #[test]
    fn finish_refuses_a_rename_spelled_both_ways_in_different_places() {
        // Arrange
        let mut spellings = Spellings::default();
        spellings.pick(MEMBER_KEY, None, Some("alice")).unwrap();
        spellings.saw(MEMBERS_TABLE, true);

        // Act
        spellings.pick(MEMBER_KEY, Some("bob"), None).unwrap();

        // Assert
        assert_eq!(spellings.finish(), Err(MEMBER_KEY));
    }

    #[test]
    fn finish_refuses_a_value_seen_in_both_spellings_without_a_pick() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        spellings.saw(HOLD_ESTIMATE, false);
        spellings.saw(HOLD_ESTIMATE, true);

        // Assert
        assert_eq!(spellings.finish(), Err(HOLD_ESTIMATE));
    }

    #[test]
    fn different_renames_are_independent() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act: the new key with the old value, and the old table with the new key.
        spellings.saw(ON_UNPRICED_MODEL, false);
        spellings.saw(HOLD_ESTIMATE, true);
        spellings.saw(MEMBERS_TABLE, true);
        spellings.saw(MEMBER_KEY, false);

        // Assert
        let notices = spellings.finish().unwrap();
        let renames: Vec<_> = notices.into_iter().map(Deprecation::rename).collect();
        assert_eq!(renames, [HOLD_ESTIMATE, MEMBERS_TABLE]);
    }

    #[test]
    fn a_notice_names_the_old_spelling_and_its_replacement() {
        // Act
        let text = Deprecation(PER_MEMBER).to_string();

        // Assert
        assert_eq!(
            text,
            "[metrics] per_developer is deprecated: use [metrics] per_member (the old name is \
             read until Garmr 1.0)"
        );
    }

    #[test]
    fn a_rename_makes_its_own_notice() {
        // Act
        let notice = Deprecation::from(MEMBER_PATH);

        // Assert
        assert_eq!(notice.rename(), MEMBER_PATH);
        assert_eq!(notice, Deprecation(MEMBER_PATH));
    }

    #[test]
    fn every_rename_is_distinct_and_has_a_static_refusal() {
        for (index, rename) in ALL.iter().enumerate() {
            assert_ne!(rename.old, rename.new, "{rename:?}");
            assert!(rename.both.contains("keep"), "{rename:?}");
            assert!(
                ALL[..index].iter().all(|earlier| earlier != rename),
                "{rename:?}"
            );
        }
    }

    #[test]
    fn every_deprecated_spelling_is_named_by_a_rename() {
        for spelling in DEPRECATED_SPELLINGS {
            assert!(
                ALL.iter().any(|rename| rename.old_toml == Some(*spelling)),
                "{spelling}"
            );
        }
    }

    #[test]
    fn every_rename_read_from_toml_has_its_old_name_among_the_deprecated_spellings() {
        for rename in ALL {
            let Some(name) = rename.old_toml else {
                continue;
            };
            assert!(DEPRECATED_SPELLINGS.contains(&name), "{rename:?}");
            // The bare name is part of the old spelling the notice shows.
            assert!(rename.old.contains(name), "{rename:?}");
        }
    }

    #[test]
    fn only_the_names_the_admin_api_alone_reads_have_no_toml_name() {
        // Act
        let admin_only: Vec<_> = ALL
            .iter()
            .filter(|rename| rename.old_toml.is_none())
            .collect();

        // Assert: a new rename that is read from TOML must say so.
        assert_eq!(admin_only, [&MEMBER_ID, &ORG_MEMBERS_PATH, &MEMBER_PATH]);
    }
}
