//! In-memory sliding-window rate limiter for model-gateway requests
//! (milestone 5b, slice 1).
//!
//! Enforces requests per minute (RPM) and tokens per minute (TPM) per key,
//! per member (membership), and per team, plus a shared per-provider TPM
//! ceiling. Limits are per gateway instance until milestone 7 shares them
//! across instances.
//!
//! - **Atomic multi-scope admission:** every applicable bucket is checked
//!   under one lock before any entry is recorded, so a refusal at a wider
//!   scope (team or provider) never consumes a narrower bucket's quota.
//! - **Estimate at admission, real tokens at settlement:** admission counts
//!   the request's token estimate; settlement replaces that entry's token
//!   count in place, freeing any unused difference within the same minute.
//! - **Exactly-once via ownership:** [`RateLimitHold`] is an RAII guard.
//!   Any refusal after the rate-limit check (callout denial, budget refusal,
//!   rewrite failure, or a client leaving before send) drops or releases
//!   the hold, freeing both the request count and its estimated tokens.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use uuid::Uuid;

use crate::error::GatewayError;

/// Sliding window length for RPM and TPM limits.
pub const WINDOW: Duration = Duration::from_secs(60);

/// Largest `requests_per_minute` accepted in the schema and admin API.
pub const MAX_REQUESTS_PER_MINUTE: u64 = 1_000_000_000;

/// Largest `tokens_per_minute` accepted in the schema, config, and admin API.
pub const MAX_TOKENS_PER_MINUTE: u64 = 1_000_000_000_000_000;

/// Which level of rate limit refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitScope {
    Key,
    Member,
    Team,
    Provider,
}

impl RateLimitScope {
    /// Static client-facing refusal message for this scope.
    #[must_use]
    pub const fn refusal_message(self) -> &'static str {
        match self {
            Self::Key => "rate limit exceeded for this key; retry shortly",
            Self::Member => "rate limit exceeded for this member; retry shortly",
            Self::Team => "rate limit exceeded for this team; retry shortly",
            Self::Provider => "rate limit exceeded for this provider; retry shortly",
        }
    }
}

/// The limits in force on one bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateLimitSpec {
    pub requests_per_minute: Option<u64>,
    pub tokens_per_minute: Option<u64>,
}

impl RateLimitSpec {
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.requests_per_minute.is_none() && self.tokens_per_minute.is_none()
    }
}

/// Which bucket to check and record into.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BucketKey {
    Key(Uuid),
    Member(Uuid),
    Team(Uuid),
    Provider(String),
}

impl BucketKey {
    #[must_use]
    pub const fn scope(&self) -> RateLimitScope {
        match self {
            Self::Key(_) => RateLimitScope::Key,
            Self::Member(_) => RateLimitScope::Member,
            Self::Team(_) => RateLimitScope::Team,
            Self::Provider(_) => RateLimitScope::Provider,
        }
    }
}

/// One bucket and its active limits to evaluate for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitCheck {
    pub bucket: BucketKey,
    pub spec: RateLimitSpec,
}

/// Refusal returned when at least one rate limit would be exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitExceeded {
    pub scope: RateLimitScope,
    pub retry_after_secs: u64,
}

impl RateLimitExceeded {
    /// Converts this refusal into a retryable 429 [`GatewayError`].
    #[must_use]
    pub const fn into_gateway_error(self) -> GatewayError {
        GatewayError::RateLimited {
            message: self.scope.refusal_message(),
            retry_after_secs: self.retry_after_secs,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    ticket_id: u64,
    at: Instant,
    tokens: u64,
}

#[derive(Debug, Default)]
struct Bucket {
    entries: VecDeque<Entry>,
    total_tokens: u64,
}

impl Bucket {
    fn evict(&mut self, now: Instant) {
        while let Some(&front) = self.entries.front() {
            if now.saturating_duration_since(front.at) >= WINDOW {
                self.entries.pop_front();
                self.total_tokens = self.total_tokens.saturating_sub(front.tokens);
            } else {
                break;
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn check(&self, now: Instant, spec: RateLimitSpec, estimated_tokens: u64) -> Result<(), u64> {
        let mut wait_secs: Option<u64> = None;

        if let Some(rpm) = spec.requests_per_minute {
            let count = self.entries.len() as u64;
            if count >= rpm {
                let needed = if rpm == 0 {
                    WINDOW.as_secs()
                } else {
                    // Wait until enough oldest entries expire to leave < rpm entries.
                    let idx = (count - rpm) as usize;
                    self.entries
                        .get(idx)
                        .map_or(WINDOW.as_secs(), |entry| remaining_secs(entry.at, now))
                };
                wait_secs = Some(wait_secs.map_or(needed, |w| w.max(needed)));
            }
        }

        if let Some(tpm) = spec.tokens_per_minute
            && self.total_tokens.saturating_add(estimated_tokens) > tpm
        {
            let needed = if estimated_tokens > tpm {
                WINDOW.as_secs()
            } else {
                let excess = self.total_tokens.saturating_add(estimated_tokens) - tpm;
                let mut freed = 0u64;
                let mut until = WINDOW.as_secs();
                for entry in &self.entries {
                    freed = freed.saturating_add(entry.tokens);
                    if freed >= excess {
                        until = remaining_secs(entry.at, now);
                        break;
                    }
                }
                until
            };
            wait_secs = Some(wait_secs.map_or(needed, |w| w.max(needed)));
        }

        match wait_secs {
            Some(secs) => Err(secs.clamp(1, WINDOW.as_secs())),
            None => Ok(()),
        }
    }

    fn insert(&mut self, ticket_id: u64, at: Instant, tokens: u64) {
        self.entries.push_back(Entry {
            ticket_id,
            at,
            tokens,
        });
        self.total_tokens = self.total_tokens.saturating_add(tokens);
    }

    fn remove(&mut self, ticket_id: u64) {
        if let Some(pos) = self.entries.iter().position(|e| e.ticket_id == ticket_id)
            && let Some(removed) = self.entries.remove(pos)
        {
            self.total_tokens = self.total_tokens.saturating_sub(removed.tokens);
        }
    }

    fn settle(&mut self, ticket_id: u64, actual_tokens: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.ticket_id == ticket_id) {
            self.total_tokens = self
                .total_tokens
                .saturating_sub(entry.tokens)
                .saturating_add(actual_tokens);
            entry.tokens = actual_tokens;
        }
    }
}

/// Whole seconds remaining until `at + WINDOW`, rounded up, at least 1.
fn remaining_secs(at: Instant, now: Instant) -> u64 {
    let elapsed = now.saturating_duration_since(at);
    let left = WINDOW.saturating_sub(elapsed);
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    secs.clamp(1, WINDOW.as_secs())
}

#[derive(Debug, Default)]
struct State {
    next_ticket: u64,
    buckets: HashMap<BucketKey, Bucket>,
}

/// Per-instance in-memory sliding-window rate limiter.
#[derive(Debug, Default)]
pub struct RateLimiter {
    state: Mutex<State>,
}

impl RateLimiter {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks every bucket in `checks` atomically. If all pass, records one
    /// request and `estimated_tokens` into each checked bucket and returns
    /// an RAII [`RateLimitHold`]. If `checks` has no active limits, returns
    /// `Ok(None)`.
    ///
    /// # Errors
    /// Returns [`RateLimitExceeded`] if any checked bucket would exceed its
    /// RPM or TPM limit; nothing is recorded on refusal.
    pub fn check_and_admit(
        self: &Arc<Self>,
        now: Instant,
        checks: &[RateLimitCheck],
        estimated_tokens: u64,
    ) -> Result<Option<RateLimitHold>, RateLimitExceeded> {
        let active: Vec<&RateLimitCheck> = checks.iter().filter(|c| !c.spec.is_empty()).collect();
        if active.is_empty() {
            return Ok(None);
        }

        let mut state = self.lock();
        let mut refused: Option<RateLimitExceeded> = None;

        for check in &active {
            if let Some(bucket) = state.buckets.get_mut(&check.bucket) {
                bucket.evict(now);
            }
            let result = match state.buckets.get(&check.bucket) {
                Some(bucket) => bucket.check(now, check.spec, estimated_tokens),
                None => Bucket::default().check(now, check.spec, estimated_tokens),
            };
            if let Err(retry_after_secs) = result {
                refused = Some(match refused {
                    Some(prev) => RateLimitExceeded {
                        scope: prev.scope,
                        retry_after_secs: prev.retry_after_secs.max(retry_after_secs),
                    },
                    None => RateLimitExceeded {
                        scope: check.bucket.scope(),
                        retry_after_secs,
                    },
                });
            }
        }

        if let Some(exceeded) = refused {
            return Err(exceeded);
        }

        state.next_ticket = state.next_ticket.wrapping_add(1);
        let ticket_id = state.next_ticket;
        let mut keys = Vec::with_capacity(active.len());
        for check in active {
            state
                .buckets
                .entry(check.bucket.clone())
                .or_default()
                .insert(ticket_id, now, estimated_tokens);
            keys.push(check.bucket.clone());
        }

        Ok(Some(RateLimitHold {
            limiter: Arc::clone(self),
            ticket_id,
            buckets: keys,
            estimated_tokens,
            finished: false,
        }))
    }

    /// Checks every bucket in `checks` without recording anything (used by
    /// `/garmr/v1/estimate/*`).
    ///
    /// # Errors
    /// Returns [`RateLimitExceeded`] if the real request would be refused now.
    pub fn preview(
        &self,
        now: Instant,
        checks: &[RateLimitCheck],
        estimated_tokens: u64,
    ) -> Result<(), RateLimitExceeded> {
        let active: Vec<&RateLimitCheck> = checks.iter().filter(|c| !c.spec.is_empty()).collect();
        if active.is_empty() {
            return Ok(());
        }

        let mut state = self.lock();
        let mut refused: Option<RateLimitExceeded> = None;

        for check in &active {
            if let Some(bucket) = state.buckets.get_mut(&check.bucket) {
                bucket.evict(now);
            }
            let result = match state.buckets.get(&check.bucket) {
                Some(bucket) => bucket.check(now, check.spec, estimated_tokens),
                None => Bucket::default().check(now, check.spec, estimated_tokens),
            };
            if let Err(retry_after_secs) = result {
                refused = Some(match refused {
                    Some(prev) => RateLimitExceeded {
                        scope: prev.scope,
                        retry_after_secs: prev.retry_after_secs.max(retry_after_secs),
                    },
                    None => RateLimitExceeded {
                        scope: check.bucket.scope(),
                        retry_after_secs,
                    },
                });
            }
        }

        match refused {
            Some(exceeded) => Err(exceeded),
            None => Ok(()),
        }
    }

    fn release_ticket(&self, ticket_id: u64, buckets: &[BucketKey]) {
        let mut state = self.lock();
        for key in buckets {
            if let Some(bucket) = state.buckets.get_mut(key) {
                bucket.remove(ticket_id);
                if bucket.is_empty() {
                    state.buckets.remove(key);
                }
            }
        }
    }

    fn settle_ticket(&self, ticket_id: u64, buckets: &[BucketKey], actual_tokens: u64) {
        let mut state = self.lock();
        for key in buckets {
            if let Some(bucket) = state.buckets.get_mut(key) {
                bucket.settle(ticket_id, actual_tokens);
            }
        }
    }
}

/// An active rate-limit hold for one request.
///
/// Dropping it without calling [`Self::settle`] releases both the request
/// count and its estimated tokens immediately.
#[derive(Debug)]
pub struct RateLimitHold {
    limiter: Arc<RateLimiter>,
    ticket_id: u64,
    buckets: Vec<BucketKey>,
    estimated_tokens: u64,
    finished: bool,
}

impl RateLimitHold {
    /// Replaces the held token estimate with the real settled tokens in place,
    /// freeing any unused difference within the same minute.
    pub fn settle(mut self, actual_tokens: u64) {
        self.finished = true;
        self.limiter
            .settle_ticket(self.ticket_id, &self.buckets, actual_tokens);
    }

    /// Settles an uncertain completion at the larger of the estimate and any
    /// observed tokens, keeping the request counted in the window.
    pub fn settle_uncertain(mut self, observed_tokens: u64) {
        self.finished = true;
        let final_tokens = self.estimated_tokens.max(observed_tokens);
        self.limiter
            .settle_ticket(self.ticket_id, &self.buckets, final_tokens);
    }

    /// Releases the hold completely (both request count and estimated tokens),
    /// used when a request is refused or aborted before reaching upstream.
    pub fn release(mut self) {
        self.finished = true;
        self.limiter.release_ticket(self.ticket_id, &self.buckets);
    }
}

impl Drop for RateLimitHold {
    fn drop(&mut self) {
        if !self.finished {
            self.limiter.release_ticket(self.ticket_id, &self.buckets);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_check(id: Uuid, rpm: Option<u64>, tpm: Option<u64>) -> RateLimitCheck {
        RateLimitCheck {
            bucket: BucketKey::Key(id),
            spec: RateLimitSpec {
                requests_per_minute: rpm,
                tokens_per_minute: tpm,
            },
        }
    }

    #[test]
    fn rpm_limit_refuses_past_cap_and_allows_again_after_window() {
        // Arrange
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [key_check(key, Some(2), None)];
        let t0 = Instant::now();

        // Act: admit two requests at t0 and t0 + 10s
        let h1 = limiter.check_and_admit(t0, &checks, 100).unwrap().unwrap();
        let h2 = limiter
            .check_and_admit(t0 + Duration::from_secs(10), &checks, 100)
            .unwrap()
            .unwrap();
        h1.settle(100);
        h2.settle(100);

        // Assert: third request at t0 + 15s is refused with retry_after = 45s
        let err = limiter
            .check_and_admit(t0 + Duration::from_secs(15), &checks, 100)
            .unwrap_err();
        assert_eq!(err.scope, RateLimitScope::Key);
        assert_eq!(err.retry_after_secs, 45);

        // Once t0's entry expires at t0 + 60s, a new request is admitted.
        let h3 = limiter
            .check_and_admit(t0 + Duration::from_secs(60), &checks, 100)
            .unwrap()
            .unwrap();
        h3.settle(100);
    }

    #[test]
    fn settlement_below_estimate_frees_difference_within_same_minute() {
        // Arrange: TPM limit of 1,000; first request estimates 900 tokens.
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [key_check(key, None, Some(1_000))];
        let t0 = Instant::now();

        let h1 = limiter.check_and_admit(t0, &checks, 900).unwrap().unwrap();

        // Act: while h1 is in flight, a 500-token request is refused.
        let err = limiter
            .check_and_admit(t0 + Duration::from_secs(5), &checks, 500)
            .unwrap_err();
        assert_eq!(err.scope, RateLimitScope::Key);
        assert_eq!(err.retry_after_secs, 55);

        // Settle h1 at 200 real tokens -> 700 tokens freed immediately.
        h1.settle(200);

        // Assert: a 500-token request now fits within the same minute (200 + 500 <= 1000).
        let h2 = limiter
            .check_and_admit(t0 + Duration::from_secs(6), &checks, 500)
            .unwrap()
            .unwrap();
        h2.settle(500);

        // A 400-token request exceeds 700 + 400 > 1000.
        assert!(
            limiter
                .check_and_admit(t0 + Duration::from_secs(7), &checks, 400)
                .is_err()
        );
    }

    #[test]
    fn settlement_above_estimate_counts_actual_tokens() {
        // Arrange
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [key_check(key, None, Some(1_000))];
        let t0 = Instant::now();

        // Act: estimate 400, settle at 800
        let h1 = limiter.check_and_admit(t0, &checks, 400).unwrap().unwrap();
        h1.settle(800);

        // Assert: 300 more tokens exceeds 800 + 300 > 1000, but 200 fits.
        assert!(
            limiter
                .check_and_admit(t0 + Duration::from_secs(1), &checks, 300)
                .is_err()
        );
        let h2 = limiter
            .check_and_admit(t0 + Duration::from_secs(1), &checks, 200)
            .unwrap()
            .unwrap();
        h2.settle(200);
    }

    #[test]
    fn release_and_drop_free_both_request_and_token_count_immediately() {
        // Arrange: RPM=1, TPM=500
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [key_check(key, Some(1), Some(500))];
        let t0 = Instant::now();

        // Act: admit and explicitly release
        let h1 = limiter.check_and_admit(t0, &checks, 500).unwrap().unwrap();
        assert!(limiter.check_and_admit(t0, &checks, 1).is_err());
        h1.release();

        // Assert: freed immediately; next admission succeeds and dropping it also frees it.
        {
            let _h2 = limiter.check_and_admit(t0, &checks, 500).unwrap().unwrap();
            assert!(limiter.check_and_admit(t0, &checks, 1).is_err());
        }
        let h3 = limiter.check_and_admit(t0, &checks, 500).unwrap().unwrap();
        h3.settle(500);
    }

    #[test]
    fn multi_scope_check_is_atomic_when_a_later_scope_refuses() {
        // Arrange: key allows 1000 TPM, provider ceiling allows 500 TPM.
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [
            key_check(key, Some(10), Some(1_000)),
            RateLimitCheck {
                bucket: BucketKey::Provider("anthropic".to_owned()),
                spec: RateLimitSpec {
                    requests_per_minute: None,
                    tokens_per_minute: Some(500),
                },
            },
        ];
        let t0 = Instant::now();

        // Act: 600 tokens exceeds provider ceiling.
        let err = limiter.check_and_admit(t0, &checks, 600).unwrap_err();
        assert_eq!(err.scope, RateLimitScope::Provider);
        assert_eq!(err.retry_after_secs, 60);

        // Assert: key bucket was NOT charged by the refused request.
        let key_only = [key_check(key, Some(1), Some(1_000))];
        let h = limiter
            .check_and_admit(t0, &key_only, 1_000)
            .unwrap()
            .unwrap();
        h.settle(1_000);
    }

    #[test]
    fn preview_reports_refusal_without_counting_anything() {
        // Arrange: RPM=1
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [key_check(key, Some(1), Some(500))];
        let t0 = Instant::now();

        // Act: multiple previews succeed and count nothing.
        assert!(limiter.preview(t0, &checks, 500).is_ok());
        assert!(limiter.preview(t0, &checks, 500).is_ok());

        // Real admission still fits.
        let h = limiter.check_and_admit(t0, &checks, 500).unwrap().unwrap();
        h.settle(500);

        // Now preview reports refusal with retry-after.
        let err = limiter
            .preview(t0 + Duration::from_secs(20), &checks, 100)
            .unwrap_err();
        assert_eq!(err.scope, RateLimitScope::Key);
        assert_eq!(err.retry_after_secs, 40);
    }

    #[test]
    fn burst_of_200_admissions_holds_within_cap() {
        // Arrange: 200 requests each estimating 100 tokens against a 5,000 TPM cap.
        let limiter = RateLimiter::new();
        let key = Uuid::new_v4();
        let checks = [key_check(key, None, Some(5_000))];
        let t0 = Instant::now();

        // Act
        let mut admitted = 0usize;
        let mut refused = 0usize;
        let mut holds = Vec::new();
        for _ in 0..200 {
            match limiter.check_and_admit(t0, &checks, 100) {
                Ok(Some(hold)) => {
                    admitted += 1;
                    holds.push(hold);
                }
                Ok(None) => unreachable!(),
                Err(_) => refused += 1,
            }
        }
        for hold in holds {
            hold.settle(100);
        }

        // Assert: exactly 50 admitted (50 * 100 == 5,000), 150 refused.
        assert_eq!(admitted, 50);
        assert_eq!(refused, 150);
    }
}
