//! `garmr keygen`: creates a gateway key and the config entry for it.
//!
//! Keys carry 256 bits from the operating system's CSPRNG. That entropy is
//! what makes storing a plain (unsalted, fast) SHA-256 safe: there is nothing
//! to brute-force. Hand-made keys are therefore not supported.

use std::fmt;

use crate::identity::{KEY_PREFIX, hash_key};

/// Random bytes per key: 256 bits.
const KEY_RANDOM_BYTES: usize = 32;

/// A freshly generated gateway key. Only the hash goes into the config.
pub struct GeneratedKey {
    key: String,
    sha256: [u8; 32],
    sha256_hex: String,
}

impl GeneratedKey {
    /// # Errors
    /// The operating system's random source failed.
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut random = [0u8; KEY_RANDOM_BYTES];
        getrandom::fill(&mut random)?;
        let key = format!("{KEY_PREFIX}{}", hex::encode(random));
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

    /// What goes into `key_sha256` in the config.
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

Add this entry to the gateway config, replacing the CHANGE-ME labels:

[[keys]]
id = "CHANGE-ME"         # unique name for this key, e.g. "alice-laptop"
key_sha256 = "{hash}"
developer = "CHANGE-ME"
team = "CHANGE-ME"
org = "CHANGE-ME"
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
        auth::presented_key,
        config::{ANTHROPIC_API_KEY_ENV, Config},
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
    fn output_shows_the_key_and_a_config_entry_that_parses() {
        let key = GeneratedKey::generate().unwrap();

        let output = keygen_output(&key);

        assert!(output.contains(key.key()));
        let entry_start = output.find("[[keys]]").unwrap();
        let config = format!(
            "[server]\nlisten_addr = \"127.0.0.1:8080\"\n{}",
            &output[entry_start..]
        );
        let parsed = Config::parse(&config, |name| {
            (name == ANTHROPIC_API_KEY_ENV).then(|| "sk-ant-test".to_string())
        })
        .unwrap();
        assert_eq!(parsed.keys[0].key_sha256, hash_key(key.key()));
    }
}
