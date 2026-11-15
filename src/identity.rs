//! Who is calling: maps a presented gateway key to a member's membership
//! of a team in an org.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Every gateway key starts with this, so secret scanners (GitHub, gitleaks)
/// can recognise leaked keys. Keys are generated, never chosen by hand.
pub const KEY_PREFIX: &str = "sk-garmr-";
/// Longer keys are rejected before hashing.
pub const MAX_KEY_LEN: usize = 256;

/// The caller behind a gateway key: one key of one membership. Budgets and
/// usage are attributed by the ids; the slugs and label are for logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub key_id: Uuid,
    /// The key's label within its membership, such as `laptop`.
    pub key_label: String,
    /// The member's membership of the team. A member in two teams has
    /// two memberships, each with its own keys and budget.
    pub membership_id: Uuid,
    pub org_id: Uuid,
    pub org: String,
    pub team_id: Uuid,
    pub team: String,
    /// The member's id and slug. The fields keep the schema's name for
    /// members, `developers`.
    pub developer_id: Uuid,
    pub developer: String,
}

/// The key store could not decide whether a key is valid, e.g. its backing
/// API is down. Implementations log the real cause before returning this.
#[derive(Debug, thiserror::Error)]
#[error("key store unavailable")]
pub struct KeyStoreError;

/// Looks up the identity behind a presented key.
///
/// Async and object-safe (`Arc<dyn KeyStore>`), so stores can be swapped
/// without changing callers. The gateway uses `control::ControlCache`.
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

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::control::{ControlCache, ControlSnapshot, KeyRecord};

    pub const ALICE_KEY: &str = "sk-garmr-test-alice";

    /// Alice's laptop key in Payments at Acme, with fixed ids.
    pub fn alice() -> Identity {
        Identity {
            key_id: Uuid::from_u128(0xa1),
            key_label: "laptop".to_string(),
            membership_id: Uuid::from_u128(0xa2),
            org_id: Uuid::from_u128(0xa3),
            org: "acme".to_string(),
            team_id: Uuid::from_u128(0xa4),
            team: "payments".to_string(),
            developer_id: Uuid::from_u128(0xa5),
            developer: "alice".to_string(),
        }
    }

    /// A store that knows only [`ALICE_KEY`], which never expires.
    pub fn alice_store() -> ControlCache {
        ControlCache::new(ControlSnapshot::new([KeyRecord {
            key_sha256: hash_key(ALICE_KEY),
            identity: Arc::new(alice()),
            expires_at: None,
        }]))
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

    #[tokio::test]
    async fn resolve_finds_a_known_key() {
        let result = alice_store().resolve(ALICE_KEY).await;

        assert_eq!(result.unwrap().unwrap().developer, "alice");
    }
}
