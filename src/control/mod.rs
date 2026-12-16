//! The gateway's in-memory view of the control plane.
//!
//! Authentication reads only this, never the database: a request costs one
//! SHA-256 and one hash-map lookup, and keeps working while Postgres is down.
//! `store::refresh` swaps in a whole new [`ControlSnapshot`] when the control
//! plane changes (`NOTIFY garmr_control`), after a reconnect, and on a timer.

pub mod dev;
#[cfg(feature = "mcp")]
mod grants;

#[cfg(feature = "mcp")]
pub use grants::{GrantPrincipal, McpGrants};

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, OnceLock, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use time::OffsetDateTime;

use uuid::Uuid;

#[cfg(feature = "mcp")]
use crate::mcp::grants::PrincipalGrants;
use crate::{
    budget::rules::OrgRules,
    identity::{Identity, KeyStore, KeyStoreError, hash_key},
    metrics::{Event, Metrics},
};

/// One usable key: active, and its membership, team, member and org all
/// live when the snapshot was loaded.
#[derive(Debug, Clone)]
pub struct KeyRecord {
    pub key_sha256: [u8; 32],
    pub identity: Arc<Identity>,
    /// Checked on every lookup, so a key stops working the moment it
    /// expires, not at the next reload.
    pub expires_at: Option<OffsetDateTime>,
}

/// Everything the request path needs from the control plane, loaded at one
/// moment. Never changed after it is built: a change means a new snapshot.
#[derive(Debug)]
pub struct ControlSnapshot {
    keys: HashMap<[u8; 32], KeyRecord>,
    /// Budgets, policies and prices, for orgs that have any.
    rules: HashMap<Uuid, Arc<OrgRules>>,
    /// Whether any org in `rules` has at least one rate-limit version.
    has_rate_limits: bool,
    /// Active gateway key ids marked `trusted = true` (may assert an end user).
    trusted_keys: HashSet<Uuid>,
    /// Active MCP allowlist grants, indexed by principal.
    #[cfg(feature = "mcp")]
    mcp_grants: Arc<McpGrants>,
    /// When it was built: its age is a metric, since a stale snapshot keeps
    /// revoked keys working.
    loaded_at: Instant,
}

impl Default for ControlSnapshot {
    /// No keys and no rules, built now.
    fn default() -> Self {
        Self::new([])
    }
}

impl ControlSnapshot {
    /// Indexes `keys` by hash. The database keeps hashes unique; if two
    /// records did share one, the later would win.
    pub fn new(keys: impl IntoIterator<Item = KeyRecord>) -> Self {
        let keys = keys
            .into_iter()
            .map(|record| (record.key_sha256, record))
            .collect();
        Self {
            keys,
            rules: HashMap::new(),
            has_rate_limits: false,
            trusted_keys: HashSet::new(),
            #[cfg(feature = "mcp")]
            mcp_grants: Arc::new(McpGrants::default()),
            loaded_at: Instant::now(),
        }
    }

    /// How long ago this snapshot was built.
    #[must_use]
    pub fn age(&self) -> Duration {
        self.loaded_at.elapsed()
    }

    /// The same snapshot, with each org's budgets, policies and prices.
    #[must_use]
    pub fn with_rules(self, rules: HashMap<Uuid, Arc<OrgRules>>) -> Self {
        let has_rate_limits = rules.values().any(|org| org.has_rate_limits());
        Self {
            rules,
            has_rate_limits,
            ..self
        }
    }

    /// Whether any org in this snapshot has rate limits configured.
    #[must_use]
    pub fn has_rate_limits(&self) -> bool {
        self.has_rate_limits
    }

    /// The same snapshot, with the set of gateway key ids marked `trusted`.
    #[must_use]
    pub fn with_trusted_keys(self, trusted_keys: impl IntoIterator<Item = Uuid>) -> Self {
        Self {
            trusted_keys: trusted_keys.into_iter().collect(),
            ..self
        }
    }

    /// Whether `key_id` is marked trusted to assert an end user via header.
    #[must_use]
    pub fn is_trusted_key(&self, key_id: Uuid) -> bool {
        self.trusted_keys.contains(&key_id)
    }

    /// An org's rules; `None` if it has no budgets, policies or overrides.
    #[must_use]
    pub fn rules(&self, org_id: Uuid) -> Option<&Arc<OrgRules>> {
        self.rules.get(&org_id)
    }

    /// The same snapshot, with its active MCP allowlist grants.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_mcp_grants(self, mcp_grants: McpGrants) -> Self {
        Self {
            mcp_grants: Arc::new(mcp_grants),
            ..self
        }
    }

    /// All active MCP allowlist grants in this snapshot.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn mcp_grants(&self) -> &McpGrants {
        &self.mcp_grants
    }

    /// The MCP allowlist grants applicable to `identity` across org, team,
    /// member and key levels.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn grants_for(&self, identity: &Identity) -> PrincipalGrants {
        self.mcp_grants.for_identity(identity)
    }

    #[must_use]
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }

    /// How many orgs have rules (every live org does).
    #[must_use]
    pub fn org_count(&self) -> usize {
        self.rules.len()
    }

    /// The identity behind a key hash, if the key is known and not expired
    /// at `now`.
    #[must_use]
    pub fn lookup(&self, key_sha256: &[u8; 32], now: OffsetDateTime) -> Option<Arc<Identity>> {
        let record = self.keys.get(key_sha256)?;
        let expired = record
            .expires_at
            .is_some_and(|expires_at| expires_at <= now);
        (!expired).then(|| Arc::clone(&record.identity))
    }
}

/// Something set once at startup was set a second time; the first stays.
/// Startup stops on it: the second would silently do nothing.
#[derive(Debug, thiserror::Error)]
#[error("{what} was already set; a second one would never be used")]
pub struct AlreadySet {
    what: &'static str,
}

impl AlreadySet {
    pub(crate) const fn new(what: &'static str) -> Self {
        Self { what }
    }
}

/// The current [`ControlSnapshot`], replaced whole on reload.
///
/// Readers clone an `Arc` under a read lock and never wait for a reload: the
/// new snapshot is built first, then swapped in.
#[derive(Debug)]
pub struct ControlCache {
    current: RwLock<Arc<ControlSnapshot>>,
    /// Cached copy of `current.has_rate_limits()` so the unconfigured request
    /// path skips taking the read lock or cloning the snapshot.
    has_rate_limits: AtomicBool,
    /// Where the refresher counts its failures, once `main` attaches it.
    metrics: OnceLock<Arc<Metrics>>,
    /// Called after each [`ControlCache::replace`], once set.
    on_replace: OnceLock<ReloadHook>,
}

/// What [`ControlCache::on_replace`] calls.
struct ReloadHook(Box<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for ReloadHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReloadHook")
    }
}

impl ControlCache {
    #[must_use]
    pub fn new(snapshot: ControlSnapshot) -> Self {
        let has_rate_limits = AtomicBool::new(snapshot.has_rate_limits());
        Self {
            current: RwLock::new(Arc::new(snapshot)),
            has_rate_limits,
            metrics: OnceLock::new(),
            on_replace: OnceLock::new(),
        }
    }

    /// Whether any org in the current snapshot has rate limits configured.
    #[must_use]
    pub fn has_rate_limits(&self) -> bool {
        self.has_rate_limits.load(Ordering::Acquire)
    }

    /// Calls `hook` on every snapshot replaced from now on, just before the
    /// swap and again once the new one is current (strict's far zone voids
    /// its claims there: a renewal begun between the two reads the new
    /// limits or is voided). Set once.
    ///
    /// # Errors
    ///
    /// A hook is already set. The first stays: a second would never run,
    /// so a far zone relying on it would keep claims past a lowered cap,
    /// and startup must stop.
    pub fn on_replace(&self, hook: Box<dyn Fn() + Send + Sync>) -> Result<(), AlreadySet> {
        self.on_replace
            .set(ReloadHook(hook))
            .map_err(|_| AlreadySet::new("a reload hook on the control cache"))
    }

    /// Counts the refresher's failures in `metrics` from now on.
    pub fn attach_metrics(&self, metrics: Arc<Metrics>) {
        if self.metrics.set(metrics).is_err() {
            tracing::error!("metrics were attached to the control cache twice; keeping the first");
        }
    }

    /// Counts a failure, if metrics are attached.
    pub fn event(&self, event: Event) {
        if let Some(metrics) = self.metrics.get() {
            metrics.event(event);
        }
    }

    /// The snapshot in use now.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ControlSnapshot> {
        // A poisoned lock still holds a whole snapshot: the only write is
        // one pointer swap, which can't be left half done.
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&current)
    }

    /// Makes `snapshot` current. Requests already holding the old one finish
    /// with it.
    pub fn replace(&self, snapshot: ControlSnapshot) {
        let has_rate_limits = snapshot.has_rate_limits();
        let snapshot = Arc::new(snapshot);
        // Before the swap too: a request planned on the new snapshot must
        // find no claim written under the old one.
        if let Some(ReloadHook(hook)) = self.on_replace.get() {
            hook();
        }
        let old = {
            let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
            self.has_rate_limits
                .store(has_rate_limits, Ordering::Release);
            std::mem::replace(&mut *current, snapshot)
        };
        if let Some(ReloadHook(hook)) = self.on_replace.get() {
            hook();
        }
        // Freed (if this was the last reference) after the lock is released,
        // so readers never wait for a large map to be deallocated.
        drop(old);
    }
}

impl KeyStore for ControlCache {
    /// Never fails: the cache always holds a snapshot, so an unknown or
    /// expired key is a definite no.
    fn resolve<'a>(
        &'a self,
        presented_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Arc<Identity>>, KeyStoreError>> {
        let identity = self
            .snapshot()
            .lookup(&hash_key(presented_key), OffsetDateTime::now_utc());
        Box::pin(std::future::ready(Ok(identity)))
    }
}

#[cfg(test)]
mod tests {
    use time::{Duration, macros::datetime};

    use super::*;
    use crate::identity::test_support::{ALICE_KEY, alice};

    const NOW: OffsetDateTime = datetime!(2026-11-05 12:00 UTC);

    #[test]
    fn a_second_reload_hook_is_refused_and_the_first_still_runs() {
        // Arrange
        let cache = ControlCache::new(ControlSnapshot::default());
        let first = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (a, b) = (Arc::clone(&first), Arc::clone(&second));
        cache
            .on_replace(Box::new(move || {
                a.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }))
            .expect("the first hook");

        // Act
        let refused = cache.on_replace(Box::new(move || {
            b.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        cache.replace(ControlSnapshot::default());

        // Assert: an error to stop startup, not a log line; the first hook
        // ran (before and after the swap), the second never.
        let error = refused.expect_err("a second hook");
        assert!(error.to_string().contains("reload hook"), "{error}");
        assert_eq!(first.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(second.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    fn record(key: &str, expires_at: Option<OffsetDateTime>) -> KeyRecord {
        KeyRecord {
            key_sha256: hash_key(key),
            identity: Arc::new(alice()),
            expires_at,
        }
    }

    #[test]
    fn a_known_key_finds_its_identity() {
        // Arrange
        let snapshot = ControlSnapshot::new([record(ALICE_KEY, None)]);

        // Act
        let identity = snapshot.lookup(&hash_key(ALICE_KEY), NOW);

        // Assert
        assert_eq!(identity.as_deref(), Some(&alice()));
        assert_eq!(snapshot.key_count(), 1);
    }

    #[test]
    fn an_unknown_key_finds_nothing() {
        // Arrange
        let snapshot = ControlSnapshot::new([record(ALICE_KEY, None)]);

        // Act + Assert
        assert_eq!(snapshot.lookup(&hash_key("sk-garmr-mallory"), NOW), None);
        assert_eq!(
            ControlSnapshot::default().lookup(&hash_key(ALICE_KEY), NOW),
            None
        );
    }

    #[test]
    fn a_key_stops_working_at_its_expiry() {
        // Arrange
        let snapshot = ControlSnapshot::new([record(ALICE_KEY, Some(NOW))]);
        let hash = hash_key(ALICE_KEY);

        // Act
        let just_before = snapshot.lookup(&hash, NOW - Duration::nanoseconds(1));
        let at_expiry = snapshot.lookup(&hash, NOW);

        // Assert
        assert!(just_before.is_some());
        assert_eq!(at_expiry, None);
    }

    #[tokio::test]
    async fn the_cache_serves_the_snapshot_it_was_last_given() {
        // Arrange
        let cache = ControlCache::new(ControlSnapshot::new([record(ALICE_KEY, None)]));
        let bob = KeyRecord {
            identity: Arc::new(Identity {
                key_id: Uuid::from_u128(0xb0b),
                developer: "bob".to_string(),
                ..alice()
            }),
            ..record("sk-garmr-bob", None)
        };

        // Act
        let before = cache.resolve("sk-garmr-bob").await.unwrap();
        cache.replace(ControlSnapshot::new([bob]));
        let bob_after = cache.resolve("sk-garmr-bob").await.unwrap();
        let alice_after = cache.resolve(ALICE_KEY).await.unwrap();

        // Assert
        assert_eq!(before, None);
        assert_eq!(bob_after.unwrap().developer, "bob");
        assert_eq!(
            alice_after, None,
            "a key missing from the new snapshot is gone"
        );
        assert_eq!(cache.snapshot().key_count(), 1);
    }

    #[tokio::test]
    async fn the_cache_rejects_an_expired_key() {
        // Arrange
        let expired = OffsetDateTime::now_utc() - Duration::seconds(1);
        let cache = ControlCache::new(ControlSnapshot::new([record(ALICE_KEY, Some(expired))]));

        // Act
        let result = cache.resolve(ALICE_KEY).await;

        // Assert
        assert_eq!(result.unwrap(), None);
    }
}
