//! Who is calling: maps a presented gateway key to a developer, team and org.

use std::{collections::HashMap, sync::Arc};

use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};

use crate::config::KeyEntry;

/// Every gateway key starts with this, so secret scanners (GitHub, gitleaks)
/// can recognise leaked keys. Keys are generated, never chosen by hand.
pub const KEY_PREFIX: &str = "sk-garmr-";
/// Longer keys are rejected before hashing.
pub const MAX_KEY_LEN: usize = 256;

/// The caller behind a gateway key. Budgets and usage are attributed to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// Config id of the key, e.g. `alice-laptop`. One developer may hold several keys.
    pub key_id: String,
    pub developer: String,
    pub team: String,
    pub org: String,
}

/// The key store could not decide whether a key is valid, e.g. its backing
/// API is down. Implementations log the real cause before returning this.
#[derive(Debug, thiserror::Error)]
#[error("key store unavailable")]
pub struct KeyStoreError;

/// Looks up the identity behind a presented key.
///
/// Async and object-safe (`Arc<dyn KeyStore>`) so the cache-plus-API store in
/// milestone 2 can replace the config-file store without changing callers.
pub trait KeyStore: Send + Sync {
    /// `presented_key` is the raw key from the request, not its hash; each
    /// store decides how it indexes keys.
    ///
    /// - `Ok(Some(_))`: the key is valid.
    /// - `Ok(None)`: the key is definitely unknown (the caller answers 401).
    /// - `Err(_)`: the store could not decide (the caller answers 503).
    fn resolve<'a>(
        &'a self,
        presented_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Arc<Identity>>, KeyStoreError>>;
}

/// SHA-256 of a presented key: the only form in which keys are stored.
/// Matches `printf '<key>' | shasum -a 256`.
pub fn hash_key(presented_key: &str) -> [u8; 32] {
    Sha256::digest(presented_key.as_bytes()).into()
}

/// Key store built from the `[[keys]]` entries in the config file.
///
/// Indexed by key hash, so each lookup is one hash plus one map access,
/// regardless of how many keys exist. Lookup timing depends only on the
/// SHA-256 of the attacker's input, which they cannot steer towards a stored
/// hash, so no constant-time comparison is needed.
pub struct ConfigKeyStore {
    by_hash: HashMap<[u8; 32], Arc<Identity>>,
}

impl ConfigKeyStore {
    /// Builds the index. Config validation already guarantees unique hashes.
    pub fn new(entries: &[KeyEntry]) -> Self {
        let by_hash = entries
            .iter()
            .map(|entry| {
                let identity = Identity {
                    key_id: entry.id.clone(),
                    developer: entry.developer.clone(),
                    team: entry.team.clone(),
                    org: entry.org.clone(),
                };
                (entry.key_sha256, Arc::new(identity))
            })
            .collect();
        Self { by_hash }
    }

    /// Synchronous lookup; this store can never fail.
    pub fn lookup(&self, presented_key: &str) -> Option<Arc<Identity>> {
        self.by_hash.get(&hash_key(presented_key)).cloned()
    }
}

impl KeyStore for ConfigKeyStore {
    fn resolve<'a>(
        &'a self,
        presented_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Arc<Identity>>, KeyStoreError>> {
        Box::pin(std::future::ready(Ok(self.lookup(presented_key))))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub const ALICE_KEY: &str = "sk-garmr-test-alice";

    pub fn alice_entry() -> KeyEntry {
        KeyEntry {
            id: "alice-laptop".to_string(),
            key_sha256: hash_key(ALICE_KEY),
            developer: "alice".to_string(),
            team: "payments".to_string(),
            org: "acme".to_string(),
        }
    }

    pub fn alice_store() -> ConfigKeyStore {
        ConfigKeyStore::new(&[alice_entry()])
    }

    /// A store whose backend is always down.
    pub struct FailingStore;

    impl KeyStore for FailingStore {
        fn resolve<'a>(
            &'a self,
            _presented_key: &'a str,
        ) -> BoxFuture<'a, Result<Option<Arc<Identity>>, KeyStoreError>> {
            Box::pin(std::future::ready(Err(KeyStoreError)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};

    #[test]
    fn hash_key_matches_shasum_output() {
        // printf 'sk-garmr-test-alice' | shasum -a 256
        let expected = "ef9c9ef338ef62512cd00314f324e8ed27b5aaa7bae7ec786bf2de347359f842";

        assert_eq!(hex::encode(hash_key(ALICE_KEY)), expected);
    }

    #[test]
    fn known_key_looks_up_its_identity() {
        let identity = alice_store().lookup(ALICE_KEY).unwrap();

        assert_eq!(identity.key_id, "alice-laptop");
        assert_eq!(identity.developer, "alice");
        assert_eq!(identity.team, "payments");
        assert_eq!(identity.org, "acme");
    }

    #[test]
    fn unknown_key_looks_up_nothing() {
        assert_eq!(alice_store().lookup("sk-garmr-test-mallory"), None);
    }

    #[test]
    fn empty_key_looks_up_nothing() {
        assert_eq!(alice_store().lookup(""), None);
    }

    #[test]
    fn store_with_no_keys_looks_up_nothing() {
        assert_eq!(ConfigKeyStore::new(&[]).lookup(ALICE_KEY), None);
    }

    #[tokio::test]
    async fn resolve_never_fails_for_config_store() {
        let result = alice_store().resolve(ALICE_KEY).await;

        assert_eq!(result.unwrap().unwrap().developer, "alice");
    }
}
