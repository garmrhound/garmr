//! `garmr keygen`: creates a gateway key and the seed-file entry for it.
//!
//! Keys carry 256 bits from the operating system's CSPRNG. That entropy is
//! what makes storing a plain (unsalted, fast) SHA-256 safe: there is nothing
//! to brute-force. Hand-made keys are therefore not supported.

use std::fmt;

use crate::identity::{KEY_PREFIX, hash_key};

/// Random bytes per key: 256 bits.
const KEY_RANDOM_BYTES: usize = 32;

/// A freshly generated gateway key. Only its hash is ever stored.
pub struct GeneratedKey {
    key: String,
    sha256: [u8; 32],
    sha256_hex: String,
}

impl GeneratedKey {
    /// A gateway key.
    ///
    /// # Errors
    /// The operating system's random source failed.
    pub fn generate() -> Result<Self, getrandom::Error> {
        Self::generate_with_prefix(KEY_PREFIX)
    }

    /// A key of another kind, such as an admin key, told apart by `prefix`.
    ///
    /// # Errors
    /// The operating system's random source failed.
    pub fn generate_with_prefix(prefix: &str) -> Result<Self, getrandom::Error> {
        let mut random = [0u8; KEY_RANDOM_BYTES];
        getrandom::fill(&mut random)?;
        let key = format!("{prefix}{}", hex::encode(random));
        let sha256 = hash_key(&key);
        let sha256_hex = hex::encode(sha256);
        Ok(Self {
            key,
            sha256,
            sha256_hex,
        })
    }

    /// The key to hand to its owner. Shown once, never stored.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The key's SHA-256, as stored in the database.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// What goes into `key_sha256` in the seed file.
    #[must_use]
    pub fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }
}

/// Redacted, so a key never lands in logs by accident.
impl fmt::Debug for GeneratedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GeneratedKey(***)")
    }
}

/// What `garmr keygen` prints.
#[must_use]
pub fn keygen_output(key: &GeneratedKey) -> String {
    format!(
        r#"Gateway key (give it to its owner; it is shown only once and never stored):

    {key}

Add this entry to the seed file, replacing the CHANGE-ME values with the
slugs of an org, team and member in the seed, and a label for the key:

[[keys]]
org = "CHANGE-ME"
team = "CHANGE-ME"
member = "CHANGE-ME"
label = "CHANGE-ME"         # e.g. "laptop"
key_sha256 = "{hash}"
"#,
        key = key.key(),
        hash = key.sha256_hex(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{
        admin::seed::Seed,
        auth::presented_key,
        identity::{KEY_PREFIX, hash_key},
    };

    #[test]
    fn key_has_prefix_and_256_bits_of_hex() {
        let key = GeneratedKey::generate().unwrap();

        let random_part = key.key().strip_prefix(KEY_PREFIX).unwrap();
        assert_eq!(random_part.len(), 64);
        assert!(random_part.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn hash_matches_what_the_gateway_computes() {
        let key = GeneratedKey::generate().unwrap();

        assert_eq!(key.sha256_hex(), hex::encode(hash_key(key.key())));
    }

    #[test]
    fn generated_keys_are_accepted_by_auth() {
        let key = GeneratedKey::generate().unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-api-key", key.key().parse().unwrap());

        assert_eq!(presented_key(&headers).unwrap(), key.key());
    }

    #[test]
    fn generated_keys_differ() {
        let keys: HashSet<String> = (0..100)
            .map(|_| GeneratedKey::generate().unwrap().key().to_string())
            .collect();

        assert_eq!(keys.len(), 100);
    }

    #[test]
    fn debug_output_hides_the_key() {
        let key = GeneratedKey::generate().unwrap();

        assert!(!format!("{key:?}").contains(key.key()));
    }

    #[test]
    fn output_shows_the_key_and_a_seed_entry_that_parses() {
        // Arrange
        let key = GeneratedKey::generate().unwrap();
        let tenant = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
                      [[teams]]\norg = \"acme\"\nslug = \"payments\"\nname = \"Payments\"\n\
                      [[members]]\norg = \"acme\"\nslug = \"alice\"\ndisplay_name = \"Alice\"\n\
                      [[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"alice\"\n";

        // Act
        let output = keygen_output(&key);

        // Assert
        assert!(output.contains(key.key()));
        assert!(!output.contains("developer"), "{output}");
        assert!(output.contains("member = \"CHANGE-ME\""), "{output}");
        let entry = &output[output.find("[[keys]]").unwrap()..];
        assert!(entry.contains(&format!(
            "key_sha256 = \"{}\"",
            hex::encode(hash_key(key.key()))
        )));
        let filled = ["acme", "payments", "alice", "laptop"]
            .into_iter()
            .fold(entry.to_string(), |text, value| {
                text.replacen("CHANGE-ME", value, 1)
            });
        let seed =
            Seed::parse(&format!("{tenant}{filled}")).expect("the entry is a valid seed key");
        assert_eq!(seed.deprecations(), [], "the entry uses the current names");
    }
}
