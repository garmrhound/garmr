//! Two-zone strict, wired (milestone 5a slice 3, part 3b-ii; ADR 0007
//! Decision 3): what the gate and the resync task do with one gateway's
//! [`FarZone`].
//!
//! - **The gate** ([`TwoZone::admit`]) admits a strict request from memory
//!   when the store is up, the last good resync began less than
//!   [`STALE_AFTER`] intervals ago, every limit in force blocks (an `alert`
//!   budget takes the Postgres path, which flags it), and the request fits
//!   the claim on every one of its budgets. Otherwise it takes the Postgres
//!   path (the near zone) as before. Either way it notes the budgets it
//!   wanted, so the resync task can claim them.
//! - **The resync task** ([`TwoZone::after_resync`]), after each resync:
//!   fences the far zone if the resync failed, or if the last good one began
//!   too long ago for its claims to be trusted (others may have deleted them
//!   as dead); unfences it only once every live heartbeat carries a window
//!   and two intervals have passed since this gateway's first good resync;
//!   then claims or renews each budget wanted (the limit read from the
//!   control snapshot *after* the renewal began, so a reload in between voids
//!   it), and releases idle claims.
//! - **A reload** voids every claim ([`FarZone::close_all`], through
//!   `ControlCache::on_replace`), so no budget is admitted past a cap added
//!   or lowered since its claim was written.
//!
//! Freshness is judged from when the last good resync *began*, on this
//! gateway's clock: its heartbeat was written after that, so it stays live
//! for others at least [`LIVE_FOR_INTERVALS`] intervals from then, and the
//! far zone stops [`LIVE_FOR_INTERVALS`] − [`STALE_AFTER`] intervals before
//! any other gateway may stop counting its claims.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use time::UtcDateTime;
use uuid::Uuid;

use super::{
    claims::{BudgetClaims, BudgetKey, Held},
    far_zone::{ClaimOutcome, FarZone, FarZoneStats},
    gate::check_for,
    resync::{LIVE_FOR_INTERVALS, RESYNC_TIMEOUTS, STALE_AFTER},
};
use crate::{
    budget::{BudgetScope, rules::Limit},
    control::ControlCache,
    identity::Identity,
    logging::LogThrottle,
    period::PeriodStarts,
};

// The far zone must stop before others stop counting its claims.
const _: () = assert!(STALE_AFTER < LIVE_FOR_INTERVALS);

/// How many intervals after its resync began a pass may keep claiming,
/// renewing and releasing. Claims wait for hot counters' locks one after
/// another, so many budgets could otherwise keep the pass going past the
/// heartbeat's window. Work under way at the deadline is cut, but its last
/// statement still runs on the server for up to its timeout (at most one
/// interval), holding the resync's only connection; the next resync, which
/// writes the heartbeat, starts at once after a pass this long (a missed
/// tick runs at once), waits for that connection and runs its statement,
/// all within [`RESYNC_TIMEOUTS`] intervals.
const UPKEEP_INTERVALS: u32 = 2;
// The deadline, then the next resync's wait for the cut statement's
// connection and its own statement, must end at least one interval inside
// the window.
const _: () = assert!(UPKEEP_INTERVALS + RESYNC_TIMEOUTS < LIVE_FOR_INTERVALS);

/// At most one "the rest wait for the next one" warning per window of this
/// many wall-clock seconds (windows aligned to the epoch, so two may come a
/// second apart across a boundary).
const CUT_SHORT_LOG_SECS: u64 = 60;

/// One gateway's far zone, as the gate and the resync task share it.
#[derive(Debug)]
pub struct TwoZone {
    zone: Arc<FarZone>,
    interval: Duration,
    state: Mutex<State>,
    /// The "rest wait for the next one" warning, at most one per wall-clock minute.
    cut_short: LogThrottle,
    /// The claim failure warnings, at most one per wall-clock minute (with
    /// how many were left out): with Postgres failing they would otherwise
    /// be one line per budget per pass. The metrics count every failure.
    claim_warnings: LogThrottle,
    /// The release failure warnings, throttled apart from the claims', so a
    /// steady claim failure never hides them.
    release_warnings: LogThrottle,
    /// This gateway's id in `gateway_heartbeats`, which its claims carry:
    /// set once by the resync that keeps them
    /// ([`SpendResync::with_two_zone`](super::SpendResync::with_two_zone)).
    gateway: OnceLock<Uuid>,
}

#[derive(Debug, Default)]
struct State {
    /// When the last good resync began.
    last_good: Option<Instant>,
    /// When the first good resync began.
    first_good: Option<Instant>,
    /// Budgets a request wanted since the resync task last looked, each
    /// with an identity it applies to (to find its limit again).
    wanted: HashMap<BudgetKey, Arc<Identity>>,
    /// Every budget this gateway may hold a claim on, with an identity it
    /// applies to: renewed while used, until the sweep releases it.
    known: HashMap<BudgetKey, Arc<Identity>>,
    /// The cap each budget's latest claim was sized on. A request whose
    /// limit in force differs (a scheduled version took force, or a reload
    /// not yet applied to the claims) takes the Postgres path.
    sized_on: HashMap<BudgetKey, Cap>,
}

/// A budget's cap, per measure, as a claim was sized on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cap {
    micros: Option<i64>,
    tokens: Option<u64>,
}

impl From<&Limit> for Cap {
    fn from(limit: &Limit) -> Self {
        Self {
            micros: limit.micros.map(crate::money::Micros::get),
            tokens: limit.tokens,
        }
    }
}

impl TwoZone {
    /// A far zone for a gateway resyncing every `interval`. It admits
    /// nothing until the resync task opens it.
    #[must_use]
    pub fn new(interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            zone: Arc::new(FarZone::new()),
            interval,
            state: Mutex::new(State::default()),
            cut_short: LogThrottle::per(CUT_SHORT_LOG_SECS),
            claim_warnings: LogThrottle::per(CUT_SHORT_LOG_SECS),
            release_warnings: LogThrottle::per(CUT_SHORT_LOG_SECS),
            gateway: OnceLock::new(),
        })
    }

    /// Records the id this gateway's claims carry. A second id is ignored
    /// (only tests give one far zone two resyncs): the near zone then
    /// counts the second resync's claims as another gateway's, beside this
    /// gateway's holds, which over-counts, never under.
    pub(super) fn attach_gateway(&self, gateway: Uuid) {
        if self.gateway.set(gateway).is_err() {
            tracing::warn!("a far zone was given a second gateway id; keeping the first");
        }
    }

    /// The id this gateway's claims carry, once a resync keeps them.
    pub(super) fn gateway(&self) -> Option<Uuid> {
        self.gateway.get().copied()
    }

    /// The allowances themselves.
    #[must_use]
    pub fn zone(&self) -> &Arc<FarZone> {
        &self.zone
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the last good resync began recently enough for the far zone
    /// to admit.
    fn fresh(&self, now: Instant) -> bool {
        self.state().last_good.is_some_and(|at| {
            now.saturating_duration_since(at) < self.interval.saturating_mul(STALE_AFTER)
        })
    }

    /// Admits request `request_id` from memory, holding `amount` under
    /// every limit in `limits` (each with whether its policy is `alert`) for
    /// `identity` at `at`, or returns `false` for the Postgres path. Notes
    /// the budgets wanted either way.
    pub(super) fn admit(
        &self,
        request_id: &str,
        identity: &Identity,
        limits: &[(Limit, bool)],
        at: UtcDateTime,
        amount: Held,
    ) -> bool {
        // An alert budget admits past its cap, flagged: only the Postgres
        // path judges and flags it. No budget at all: nothing to claim.
        if limits.is_empty()
            || limits
                .iter()
                .any(|(limit, alert)| *alert || limit.scope == BudgetScope::EndUser)
        {
            return false;
        }
        let starts = PeriodStarts::at(at);
        let keys: Vec<BudgetKey> = limits
            .iter()
            .map(|(limit, _)| key_of(limit, identity, starts))
            .collect();
        let now = Instant::now();
        if !self.fresh(now) {
            // Nothing to claim while the resync isn't working; and nothing
            // noted, so a long outage doesn't collect every budget seen.
            return false;
        }
        // The state's lock is held through the admission, so no renewal can
        // size a claim on another cap between the check and the admission
        // (a renewal records its cap under this lock before its claim can
        // open; the zone never takes this lock, so the order is one way).
        let mut state = self.state();
        for key in &keys {
            if !state.wanted.contains_key(key) {
                state.wanted.insert(*key, Arc::new(identity.clone()));
            }
        }
        // A claim counts only for the cap it was sized on: a lower cap since
        // (a scheduled version, or a reload the claims haven't seen) leaves
        // a claim too large for it. Such a claim is voided here, so the next
        // pass claims again on the cap in force (it is wanted), rather than
        // leaving the old row counted against the new cap until the sweep.
        let mut sized_as_in_force = true;
        for (key, (limit, _)) in keys.iter().zip(limits) {
            match state.sized_on.get(key) {
                Some(cap) if *cap == Cap::from(limit) => {}
                Some(_) => {
                    self.zone.void(*key);
                    sized_as_in_force = false;
                }
                None => sized_as_in_force = false,
            }
        }
        sized_as_in_force && self.zone.admit_request(request_id, &keys, amount)
    }

    /// What this gateway holds unsettled from memory on each of `limits`'
    /// budgets for `identity` at `at`, keyed as the counters are: what the
    /// budget headers add to the resync's copy, which doesn't count a
    /// far-zone hold until its settlement commits.
    pub(super) fn own_holds(
        &self,
        identity: &Identity,
        limits: &[(Limit, bool)],
        at: UtcDateTime,
    ) -> Vec<((uuid::Uuid, crate::period::Period), Held)> {
        let starts = PeriodStarts::at(at);
        limits
            .iter()
            .map(|(limit, _)| {
                let key = key_of(limit, identity, starts);
                ((key.subject, key.period), self.zone.held(key))
            })
            .collect()
    }

    /// After one resync, begun at `began`: `replaced` is whether it read
    /// the counters (and wrote the heartbeat); `lapsed_in_postgres` whether
    /// its statement found this gateway's heartbeat already past its window
    /// on Postgres's clock, which this gateway's own clock may not have
    /// counted (a paused VM, the database's clock stepping forward);
    /// `windows_ok` whether every live heartbeat carries a window (asked
    /// only after a good resync). Then claims, renews and releases. Run by
    /// the resync task.
    pub(super) async fn after_resync<W>(
        &self,
        replaced: bool,
        lapsed_in_postgres: bool,
        began: Instant,
        windows_ok: W,
        claims: &BudgetClaims,
        cache: &ControlCache,
    ) where
        W: Future<Output = bool>,
    {
        // Others may have deleted this gateway's claims as dead and used
        // their room: every allowance goes, before anything can open.
        if !replaced || lapsed_in_postgres {
            self.zone.fence();
        }
        if !replaced {
            return;
        }
        let deadline = began + self.interval.saturating_mul(UPKEEP_INTERVALS);
        let ready = {
            let mut state = self.state();
            // A gap long enough to have stopped the far zone: its claims may
            // have been deleted as dead and their room used.
            let lapsed = state.last_good.is_none_or(|at| {
                began.saturating_duration_since(at) >= self.interval.saturating_mul(STALE_AFTER)
            });
            if lapsed {
                self.zone.fence();
            }
            state.last_good = Some(began);
            let first = *state.first_good.get_or_insert(began);
            began.saturating_duration_since(first) >= self.interval.saturating_mul(2)
        };
        // The windows' read is part of the upkeep, bounded by its deadline;
        // cut short, the far zone stays closed.
        let windows_ok = async {
            tokio::time::timeout_at(deadline.into(), windows_ok)
                .await
                .unwrap_or(false)
        };
        if ready && windows_ok.await {
            self.zone.unfence();
            self.renew(claims, cache, deadline).await;
        } else {
            self.zone.fence();
        }
        // Fenced or not, the store answers: claims with nothing held go, so
        // other gateways' near zones stop counting room this one can't use.
        self.release_idle(claims, deadline).await;
    }

    /// Claims or renews every budget that is due, until `deadline`: what is
    /// left waits for the next pass (a budget asked for is asked for
    /// again; a used one keeps what is left of its allowance, and its
    /// claim, which the next heartbeat keeps live).
    async fn renew(&self, claims: &BudgetClaims, cache: &ControlCache, deadline: Instant) {
        // Each budget once: asked for since the last look (claimed if it
        // has no usable claim), first, so a budget with no claim is never
        // kept waiting behind renewals when the deadline cuts the pass
        // short; then those only known (renewed if used since their claim
        // was written).
        let due: Vec<(BudgetKey, Arc<Identity>, bool)> = {
            let mut state = self.state();
            let wanted = std::mem::take(&mut state.wanted);
            let mut due: Vec<_> = wanted
                .iter()
                .map(|(key, identity)| (*key, Arc::clone(identity), true))
                .collect();
            due.extend(
                state
                    .known
                    .iter()
                    .filter(|(key, _)| !wanted.contains_key(key))
                    .map(|(key, identity)| (*key, Arc::clone(identity), false)),
            );
            for (key, identity) in wanted {
                state.known.insert(key, identity);
            }
            due
        };
        let mut due = due.into_iter();
        while let Some((key, identity, asked)) = due.next() {
            let now = Instant::now();
            if now >= deadline {
                // Under steady contention this happens every pass: one line
                // per wall-clock minute, with how many were left out.
                if let Some(suppressed) = self.cut_short.allow() {
                    tracing::warn!(
                        suppressed_since_last = suppressed,
                        "budget claims took the whole pass; the rest wait for the next one"
                    );
                }
                let mut state = self.state();
                for (key, identity, asked) in std::iter::once((key, identity, asked)).chain(due) {
                    if asked {
                        state.wanted.entry(key).or_insert(identity);
                    }
                }
                break;
            }
            // A cap that changed with no reload (a version scheduled with
            // `effective_from` taking force, a budget gone to alert or its
            // period ended) voids the claim sized on the old one, so its
            // row is rewritten or released even if no request comes.
            let sized = self.state().sized_on.get(&key).copied();
            if sized.is_some_and(|sized| {
                limit_now(cache, &identity, key).map(|limit| Cap::from(&limit)) != Some(sized)
            }) {
                self.zone.void(key);
            }
            let renewal = if asked {
                self.zone.begin_renewal(key, now, self.interval)
            } else {
                self.zone.begin_renewal_if_used(key, now, self.interval)
            };
            let Some(renewal) = renewal else {
                continue;
            };
            // Read after the renewal began: a reload from here on voids it.
            let outcome = match limit_now(cache, &identity, key) {
                Some(limit) => {
                    // Before the claim can open (the budget stays closed
                    // while it renews): no admission ever pairs a claim
                    // with a cap it wasn't sized on.
                    self.state().sized_on.insert(key, Cap::from(&limit));
                    let claim = claims.claim(key, &limit, renewal.held());
                    match tokio::time::timeout_at(deadline.into(), claim).await {
                        Ok(Ok(claim)) => ClaimOutcome::Written(claim),
                        Ok(Err(error)) => {
                            if let Some(suppressed) = self.claim_warnings.allow() {
                                tracing::warn!(%error, suppressed_since_last = suppressed, "cannot write a budget claim; that budget takes the Postgres path");
                            }
                            ClaimOutcome::Failed
                        }
                        // Cut short at the pass's deadline: its answer
                        // unknown, the claim is void here, as a failed one.
                        Err(_) => {
                            if let Some(suppressed) = self.claim_warnings.allow() {
                                tracing::warn!(
                                    suppressed_since_last = suppressed,
                                    "a budget claim ran past the pass's deadline; that budget takes the Postgres path"
                                );
                            }
                            ClaimOutcome::Failed
                        }
                    }
                }
                // The budget is gone, now alerts, or its period has ended:
                // no claim. Its row, if any, goes; failing that, the sweep
                // tries again.
                None => {
                    // Nothing is sized on it now: no claim to compare.
                    self.state().sized_on.remove(&key);
                    match tokio::time::timeout_at(deadline.into(), claims.release(key)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            self.zone.release_failed();
                            if let Some(suppressed) = self.release_warnings.allow() {
                                tracing::warn!(%error, suppressed_since_last = suppressed, "cannot release a budget claim");
                            }
                        }
                        Err(_) => {
                            self.zone.release_failed();
                            if let Some(suppressed) = self.release_warnings.allow() {
                                tracing::warn!(
                                    suppressed_since_last = suppressed,
                                    "cannot release a budget claim in time"
                                );
                            }
                        }
                    }
                    ClaimOutcome::NoLimit
                }
            };
            self.zone.finish_renewal(renewal, outcome);
        }
    }

    /// Releases the claims the sweep finds idle, until `deadline`; the
    /// rest are tried again on the next pass.
    async fn release_idle(&self, claims: &BudgetClaims, deadline: Instant) {
        let forgotten = self.zone.forget_closed_periods(time::UtcDateTime::now());
        if forgotten > 0 {
            tracing::warn!(
                requests = forgotten,
                "forgot far-zone holds not yet settled whose budget periods have closed"
            );
        }
        for key in self.zone.sweep(Instant::now(), self.interval) {
            let deleted = if Instant::now() >= deadline {
                false
            } else {
                match tokio::time::timeout_at(deadline.into(), claims.release(key)).await {
                    Ok(Ok(())) => true,
                    Ok(Err(error)) => {
                        self.zone.release_failed();
                        if let Some(suppressed) = self.release_warnings.allow() {
                            tracing::warn!(%error, suppressed_since_last = suppressed, "cannot release a budget claim; trying again later");
                        }
                        false
                    }
                    Err(_) => {
                        self.zone.release_failed();
                        if let Some(suppressed) = self.release_warnings.allow() {
                            tracing::warn!(
                                suppressed_since_last = suppressed,
                                "cannot release a budget claim in time; trying again later"
                            );
                        }
                        false
                    }
                }
            };
            self.zone.finish_release(key, deleted);
        }
        // Whatever the zone no longer keeps needs no renewal.
        let zone = &self.zone;
        let mut state = self.state();
        state.known.retain(|key, _| zone.tracks(*key));
        state.sized_on.retain(|key, _| zone.tracks(*key));
    }

    /// What the metrics show of the far zone, now.
    #[must_use]
    pub fn stats(&self) -> FarZoneStats {
        self.zone.stats()
    }

    /// The control snapshot was replaced: void every claim.
    pub fn reloaded(&self) {
        self.zone.close_all();
    }
}

/// The budget `limit` checks for `identity`, in the period that holds
/// `starts`.
fn key_of(limit: &Limit, identity: &Identity, starts: PeriodStarts) -> BudgetKey {
    let subject = match limit.scope {
        BudgetScope::Org => identity.org_id,
        BudgetScope::Team => identity.team_id,
        BudgetScope::Developer => identity.membership_id,
        BudgetScope::Key => identity.key_id,
        BudgetScope::EndUser => identity.key_id,
    };
    BudgetKey {
        scope: limit.scope,
        subject,
        period: limit.period,
        start: starts.get(limit.period),
    }
}

/// The blocking limit on `key` for `identity` in the current snapshot,
/// now; `None` if there is none (removed, `alert`, or a period since
/// ended).
fn limit_now(cache: &ControlCache, identity: &Identity, key: BudgetKey) -> Option<Limit> {
    let snapshot = cache.snapshot();
    let rules = snapshot.rules(identity.org_id)?;
    let now = UtcDateTime::now();
    let starts = PeriodStarts::at(now);
    check_for(rules, identity, now)
        .limits
        .into_iter()
        .find(|(limit, alert)| !alert && key_of(limit, identity, starts) == key)
        .map(|(limit, _)| limit)
}
