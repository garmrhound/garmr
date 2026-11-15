//! Naming a row by its id or by its name: an org, team or developer slug, a
//! gateway key's label, an admin key's name. Read-only.
//!
//! A path segment in a UUID's hyphenated form (36 characters, any case) is
//! always an id; anything else is a name. Slugs can never take that form
//! (`garmr_slug_format`), and the admin service refuses it for key labels
//! and admin key names ([`refuse_uuid_shaped`]), so a name is never read as
//! an id. A 32-digit hex slug, which a UUID parser would accept, stays a
//! name.
//!
//! An org slug and an admin key name are unique. A team or developer slug is
//! unique only within its org, and a key label within its membership: a
//! name more than one row shares is [`AdminError::Ambiguous`].

use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{AdminError, EntityKind};

/// Length of a UUID in its hyphenated form.
const HYPHENATED_UUID_LEN: usize = 36;

/// A row named by its id or by its name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum EntityRef {
    Id(Uuid),
    Name(String),
}

impl EntityRef {
    /// An id when `text` is a hyphenated UUID, else a name.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        Self::from(text.to_owned())
    }
}

impl From<String> for EntityRef {
    fn from(text: String) -> Self {
        match uuid_shaped(&text) {
            Some(id) => Self::Id(id),
            None => Self::Name(text),
        }
    }
}

/// The UUID `text` spells in hyphenated form, if it does.
fn uuid_shaped(text: &str) -> Option<Uuid> {
    if text.len() != HYPHENATED_UUID_LEN {
        return None;
    }
    Uuid::try_parse(text).ok()
}

/// Refuses a name that would be read as an id: `constraint` names the rule.
///
/// # Errors
/// [`AdminError::Invalid`] for a hyphenated UUID, in any case.
pub(super) fn refuse_uuid_shaped(name: &str, constraint: &str) -> Result<(), AdminError> {
    match uuid_shaped(name) {
        Some(_) => Err(AdminError::Invalid {
            constraint: constraint.to_owned(),
        }),
        None => Ok(()),
    }
}

/// The id of the row `sql` (taking `$1`, the name; at most two rows) finds.
async fn one_by_name(
    conn: &mut PgConnection,
    sql: &'static str,
    name: &str,
    kind: EntityKind,
) -> Result<Uuid, AdminError> {
    let ids: Vec<Uuid> = sqlx::query_scalar(sql).bind(name).fetch_all(conn).await?;
    match ids.as_slice() {
        [] => Err(AdminError::NotFound(kind)),
        [id] => Ok(*id),
        _ => Err(AdminError::Ambiguous(kind)),
    }
}

async fn resolve(
    conn: &mut PgConnection,
    entity: &EntityRef,
    sql: &'static str,
    kind: EntityKind,
) -> Result<Uuid, AdminError> {
    match entity {
        // Whether the row exists is the caller's check, as before.
        EntityRef::Id(id) => Ok(*id),
        EntityRef::Name(name) => one_by_name(conn, sql, name, kind).await,
    }
}

// `$1::text`: compared as text, so a name the column's domain would refuse
// matches nothing instead of raising an error.

/// # Errors
/// [`AdminError::NotFound`] for a slug no org has.
pub async fn org_id(conn: &mut PgConnection, org: &EntityRef) -> Result<Uuid, AdminError> {
    const SQL: &str = "SELECT id FROM orgs WHERE slug = $1::text LIMIT 2";
    resolve(conn, org, SQL, EntityKind::Org).await
}

/// # Errors
/// [`AdminError::NotFound`] for a slug no team has, or
/// [`AdminError::Ambiguous`] for one teams in several orgs share.
pub async fn team_id(conn: &mut PgConnection, team: &EntityRef) -> Result<Uuid, AdminError> {
    const SQL: &str = "SELECT id FROM teams WHERE slug = $1::text LIMIT 2";
    resolve(conn, team, SQL, EntityKind::Team).await
}

/// # Errors
/// As [`team_id`], for developers.
pub async fn developer_id(
    conn: &mut PgConnection,
    developer: &EntityRef,
) -> Result<Uuid, AdminError> {
    const SQL: &str = "SELECT id FROM developers WHERE slug = $1::text LIMIT 2";
    resolve(conn, developer, SQL, EntityKind::Developer).await
}

/// # Errors
/// As [`team_id`], for key labels (unique per membership).
pub async fn key_id(conn: &mut PgConnection, key: &EntityRef) -> Result<Uuid, AdminError> {
    const SQL: &str = "SELECT id FROM keys WHERE label = $1::text LIMIT 2";
    resolve(conn, key, SQL, EntityKind::Key).await
}

/// # Errors
/// [`AdminError::NotFound`] for a name no admin key has.
pub async fn admin_key_id(conn: &mut PgConnection, key: &EntityRef) -> Result<Uuid, AdminError> {
    const SQL: &str = "SELECT id FROM admin_keys WHERE name = $1::text LIMIT 2";
    resolve(conn, key, SQL, EntityKind::AdminKey).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0f8e2a1c-1111-4222-8333-444455556666";

    #[test]
    fn a_hyphenated_uuid_in_any_case_is_an_id() {
        // Arrange
        let expected = Uuid::parse_str(ID).unwrap();

        // Act + Assert
        assert_eq!(EntityRef::parse(ID), EntityRef::Id(expected));
        assert_eq!(
            EntityRef::parse(&ID.to_uppercase()),
            EntityRef::Id(expected)
        );
    }

    #[test]
    fn other_uuid_spellings_and_slugs_are_names() {
        for text in [
            "acme",
            "0f8e2a1c111142228333444455556666",
            "{0f8e2a1c-1111-4222-8333-444455556666}",
            "urn:uuid:0f8e2a1c-1111-4222-8333-444455556666",
            "0f8e2a1c-1111-4222-8333-44445555666z",
            "",
        ] {
            // Act
            let entity = EntityRef::parse(text);

            // Assert
            assert_eq!(entity, EntityRef::Name(text.to_owned()), "{text}");
        }
    }

    #[test]
    fn a_uuid_shaped_name_is_refused_with_its_rule() {
        // Act
        let refused = refuse_uuid_shaped(&ID.to_uppercase(), "keys_label_not_uuid");

        // Assert
        assert!(
            matches!(refused, Err(AdminError::Invalid { constraint }) if constraint == "keys_label_not_uuid")
        );
        assert!(refuse_uuid_shaped("laptop", "keys_label_not_uuid").is_ok());
        assert!(refuse_uuid_shaped("0f8e2a1c111142228333444455556666", "x").is_ok());
    }
}
