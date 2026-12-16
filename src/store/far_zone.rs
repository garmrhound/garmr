//! The far zone's allowances (milestone 5a slice 3, part 3a; ADR 0007
//! Decision 3): what one gateway may still admit from memory under each
//! budget claim it holds, and when it must ask Postgres again.
//!
//! [`BudgetClaims::claim`](super::BudgetClaims::claim) is the locked rule
//! that writes a claim; this module is the in-memory side of it, and holds
//! no connection. It is pure bookkeeping under one lock, so every rule here
//! is a unit test. Settlement keeps its side of the contracts below (part
//! 3b-i: the writer settles a request's hold once its settlement is in
//! Postgres, `Outage::settlement_committed`); admission and the resync
//! task take it in the next part, and must keep the rest.
//!
//! The rules, each the answer to a finding of slice 3's reviews:
//!
//! - **The allowance is spent once per claim.** Every far-zone admission
//!   adds its hold to `spent`, and a settlement never takes it back: only a
//!   renewal refills it. A gateway's exposure under a claim is `spent`,
//!   which is never below what it still holds unsettled.
//! - **A renewal closes the budget's far zone while it is in flight**, so
//!   the holds passed to the claim's transaction (`H`) are the most that
//!   can be unsettled when it commits. The claim is sized at least `H`, and
//!   exposure restarts from `H` itself, not from what is unsettled when the
//!   answer arrives: a hold that settled in between may already be in the
//!   counter the claim was checked against, and must not be forgotten by
//!   both. Counting it twice is the safe side. Requests meanwhile take the
//!   Postgres path; nothing is refused for it.
//! - **A settlement leaves memory only once Postgres has it.** The caller
//!   calls [`FarZone::settle`] after the settlement's counter change has
//!   committed (a buffered one after its replay), never when it is queued:
//!   until then it is still held, so a renewal's `H` and the sweep see it.
//! - **A renewal whose outcome is not known voids the claim.** A failed
//!   claim may or may not have committed (a lost `COMMIT` answer), so the
//!   gateway admits nothing more from memory on that budget until a later
//!   claim commits. Whatever Postgres kept is at least the holds, which
//!   every other gateway counts: unknown is treated as the smallest claim.
//!   A written claim smaller than `H` in a capped measure, which the locked
//!   rule never writes, is treated the same way.
//! - **A fence closes the far zone and voids every claim.** A gateway
//!   whose resync failed or is late, or whose heartbeat lapsed, may have had
//!   its claims deleted as dead while others used that room.
//!   [`FarZone::fence`] voids them all and bumps a generation, so a renewal
//!   that started before the fence and finishes after it opens nothing.
//!   Nothing is admitted or claimed until [`FarZone::unfence`], which the
//!   caller calls only after a resync succeeds within its deadline, every
//!   live heartbeat carries a window, and two intervals have passed since
//!   this gateway's first heartbeat. A new `FarZone` starts fenced.
//!   Unsettled holds are kept: they are still owed and size the next claim.
//! - **A reload voids every claim, and keeps the far zone open.** A cap
//!   added or lowered must not be admitted past on a claim written before
//!   it: [`FarZone::close_all`] voids the claims (and renewals in flight),
//!   and the next request claims again under the new limits.
//! - **A lost settlement's hold ends with its period.** A request whose
//!   settlement never commits keeps its hold, keeping that room out of the
//!   next claims, until its budget's period has closed (plus a grace for
//!   gateways whose clocks run behind): no admission or claim uses that
//!   period again, so [`FarZone::forget_closed_periods`] drops the hold
//!   there and the budget can be swept.
//! - **Releasing a claim closes the budget until the row is gone.** The
//!   sweep marks an idle budget releasing and names it; no claim begins on
//!   it until [`FarZone::finish_release`], so a late `DELETE` can never
//!   remove a claim written after it. Every budget that may have a row (any
//!   claim begun, whatever its outcome) is named, so none is left behind.
//! - **Renewal is rate limited.** At most once per interval per budget, and
//!   only for a budget this gateway admitted to from memory since its claim
//!   was last written, or that has no usable claim yet.

use std::{
    collections::HashMap,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use time::UtcDateTime;

use super::claims::{BudgetKey, Claim, Held};

/// How long after a period ends its holds are still kept: a gateway whose
/// clock runs behind may still admit under that period for a moment.
const CLOSED_PERIOD_GRACE: time::Duration = time::Duration::minutes(10);

/// One gateway's far-zone allowances, one per hard-cap budget. Starts
/// fenced: see [`FarZone::unfence`].
#[derive(Debug, Default)]
pub struct FarZone {
    inner: Mutex<Inner>,
    /// The holds admitted for requests not yet settled, by request ID: the
    /// writer settles each once its settlement has committed
    /// ([`FarZone::settle_request`]). A request whose settlement is lost
    /// keeps its hold, which keeps its room out of this gateway's next
    /// claims: the safe side, as Postgres never counts that spend. Only
    /// once a budget's period has closed does the hold leave that budget
    /// ([`FarZone::forget_closed_periods`]), so a lost settlement holds
    /// nothing for longer than its longest period.
    requests: Mutex<HashMap<String, FarHold>>,
    /// Requests admitted from memory, ever.
    admitted: AtomicU64,
    /// Hard-cap requests admitted through Postgres beside this far zone,
    /// ever: with `admitted`, every strict admission outside an outage.
    near_admitted: AtomicU64,
    /// Claims whose write failed (committed or not, unknown), ever.
    claim_failures: AtomicU64,
    /// Claim deletes that failed or ran out of time, ever.
    release_failures: AtomicU64,
}

/// What the metrics show of a far zone, read at scrape time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FarZoneStats {
    /// Whether it may admit at all (unfenced).
    pub open: bool,
    /// Budgets with a usable claim now.
    pub claims: usize,
    /// Requests admitted from memory whose settlement isn't in Postgres
    /// yet. One that never settles (its settlement lost) stays here,
    /// keeping its room out of the next claims, until every budget it was
    /// admitted under has reached a new period.
    pub unsettled_requests: usize,
    /// Requests admitted from memory, ever.
    pub admitted_total: u64,
    /// Hard-cap requests admitted through Postgres, ever (outside an
    /// outage): the far zone's share is `admitted_total` over the two.
    pub near_admitted_total: u64,
    /// Claim writes that failed, ever.
    pub claim_failures_total: u64,
    /// Budgets whose claim is being written, renewed or released now:
    /// closed to the far zone until it answers.
    pub renewals_in_flight: usize,
    /// Claim deletes that failed or ran out of time, ever: the row stays,
    /// so other gateways keep counting its room until a later release.
    pub release_failures_total: u64,
}

#[derive(Debug, Default)]
struct Inner {
    /// Bumped by every fence and reload: a renewal started under an older
    /// generation opens nothing.
    generation: u64,
    /// Whether the far zone may admit or claim at all. `false` by default.
    unfenced: bool,
    budgets: HashMap<BudgetKey, Allowance>,
}

#[derive(Debug, Default)]
struct Allowance {
    /// The claim this gateway may admit within, per measure (`None` in a
    /// measure the budget doesn't cap). `None` as a whole: no usable claim
    /// (never claimed, closed, failed, voided or fenced).
    claim: Option<Limits>,
    /// Admitted from memory since the claim was written: the exposure.
    spent: Held,
    /// Admitted from memory and not yet settled in Postgres.
    held: Held,
    renewing: bool,
    releasing: bool,
    /// Whether Postgres may hold a row for this budget: a claim was begun.
    may_have_row: bool,
    admitted_since_write: bool,
    /// Whether its row may have been sized on a cap no longer in force (a
    /// reload, or [`void`](FarZone::void) for a cap that changed) while
    /// requests it admitted are still unsettled: rewrite it on the next
    /// pass even if unused, so a row with no value in a measure since
    /// capped doesn't refuse the near zone until the holds settle. Cleared
    /// when a renewal begins, set again if that rewrite fails; an idle
    /// budget's row is deleted by the sweep instead. A fence alone sets
    /// nothing: it changes no cap.
    rewrite_due: bool,
    /// When a claim was last asked for (written or not).
    attempted_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    micros: Option<i64>,
    tokens: Option<i64>,
}

impl Limits {
    fn fits(self, spent: Held, amount: Held) -> bool {
        let fits = |limit: Option<i64>, spent: i64, amount: i64| {
            limit.is_none_or(|limit| {
                spent
                    .checked_add(amount)
                    .is_some_and(|total| total <= limit)
            })
        };
        fits(self.micros, spent.micros, amount.micros)
            && fits(self.tokens, spent.tokens, amount.tokens)
    }

    /// Whether the claim covers `held` in every measure it caps.
    fn covers(self, held: Held) -> bool {
        self.micros.is_none_or(|limit| limit >= held.micros)
            && self.tokens.is_none_or(|limit| limit >= held.tokens)
    }
}

fn add(a: Held, b: Held) -> Held {
    Held {
        micros: a.micros.saturating_add(b.micros),
        tokens: a.tokens.saturating_add(b.tokens),
    }
}

fn sub(a: Held, b: Held) -> Held {
    debug_assert!(
        a.micros >= b.micros && a.tokens >= b.tokens,
        "a far-zone hold settled twice, or after its budget was forgotten"
    );
    Held {
        micros: a.micros.saturating_sub(b.micros).max(0),
        tokens: a.tokens.saturating_sub(b.tokens).max(0),
    }
}

/// Holds admitted from memory for one request, on every budget it was
/// admitted under. Hand it back to [`FarZone::settle`] exactly once, after
/// its settlement has committed.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a far-zone hold must be settled"]
pub struct FarHold {
    keys: Vec<BudgetKey>,
    amount: Held,
}

impl FarHold {
    /// What was held on each budget.
    #[must_use]
    pub fn amount(&self) -> Held {
        self.amount
    }
}

/// A claim to write: pass [`Renewal::held`] to
/// [`BudgetClaims::claim`](super::BudgetClaims::claim), then hand the
/// outcome to [`FarZone::finish_renewal`].
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a renewal keeps the budget's far zone closed until it is finished"]
pub struct Renewal {
    key: BudgetKey,
    held: Held,
    generation: u64,
    /// Begun to rewrite a row sized on a cap no longer in force.
    rewrite: bool,
}

impl Renewal {
    /// The budget to claim.
    #[must_use]
    pub fn key(&self) -> BudgetKey {
        self.key
    }

    /// The unsettled far-zone holds the claim must cover.
    #[must_use]
    pub fn held(&self) -> Held {
        self.held
    }
}

/// How a claim's transaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// It committed, with this claim.
    Written(Claim),
    /// It failed: committed or not, unknown.
    Failed,
    /// None was written: the budget no longer has a blocking limit
    /// (removed, now `alert`, or its period ended), and its row was
    /// released. Leaves no usable claim, and is not a failure.
    NoLimit,
}

impl FarZone {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Every update below leaves the state whole before anything can
        // panic, so a poisoned lock's state is still consistent.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Admits `amount` from memory under every budget in `keys`, or none:
    /// the far zone must be unfenced, and each budget must have a usable
    /// claim, no renewal or release in flight, and room left in its
    /// allowance in every capped measure. `None`: take the Postgres path.
    pub fn try_admit(&self, keys: &[BudgetKey], amount: Held) -> Option<FarHold> {
        if keys.is_empty() || amount.micros < 0 || amount.tokens < 0 {
            return None;
        }
        let mut inner = self.lock();
        if !inner.unfenced {
            return None;
        }
        let fits = keys.iter().all(|key| {
            inner.budgets.get(key).is_some_and(|budget| {
                !budget.renewing
                    && !budget.releasing
                    && budget
                        .claim
                        .is_some_and(|claim| claim.fits(budget.spent, amount))
            })
        });
        if !fits {
            return None;
        }
        // At most twelve keys per request: a linear check is enough.
        let mut unique: Vec<BudgetKey> = Vec::with_capacity(keys.len());
        for key in keys {
            if !unique.contains(key) {
                unique.push(*key);
            }
        }
        let costs_something = amount != Held::default();
        for key in &unique {
            if let Some(budget) = inner.budgets.get_mut(key) {
                budget.spent = add(budget.spent, amount);
                budget.held = add(budget.held, amount);
                // A request that holds nothing spends no allowance, so it
                // is no reason for a locked write on the hot rows.
                budget.admitted_since_write |= costs_something;
            }
        }
        Some(FarHold {
            keys: unique,
            amount,
        })
    }

    /// Settles a far-zone hold. Call it only once the settlement's counter
    /// change has committed in Postgres (a buffered one after its replay):
    /// until then the hold must still count in a renewal. The allowance is
    /// not given back; only a renewal refills it.
    pub fn settle(&self, hold: FarHold) {
        let mut inner = self.lock();
        for key in &hold.keys {
            if let Some(budget) = inner.budgets.get_mut(key) {
                budget.held = sub(budget.held, hold.amount);
            }
        }
    }

    /// [`try_admit`](Self::try_admit) for request `request_id`, keeping
    /// the hold until [`settle_request`](Self::settle_request). Returns
    /// whether it was admitted from memory.
    pub fn admit_request(&self, request_id: &str, keys: &[BudgetKey], amount: Held) -> bool {
        let Some(hold) = self.try_admit(keys, amount) else {
            return false;
        };
        let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        // Request IDs are generated by the gateway, so a repeat needs a
        // bug; the earlier hold then stays held for good (the safe side).
        debug_assert!(
            !requests.contains_key(request_id),
            "a request admitted from memory twice"
        );
        requests.insert(request_id.to_owned(), hold);
        self.admitted.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Settles the hold kept for `request_id`, if any. Call it only once
    /// that request's settlement has committed in Postgres (a buffered one
    /// after its replay), as for [`settle`](Self::settle).
    pub fn settle_request(&self, request_id: &str) {
        let hold = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id);
        if let Some(hold) = hold {
            self.settle(hold);
        }
    }

    /// Forgets, budget by budget, the holds of unsettled requests whose
    /// period has closed: [`CLOSED_PERIOD_GRACE`] after `at`'s period
    /// began, a budget of an earlier period can no longer be admitted
    /// under or claimed, so a hold whose settlement was lost no longer
    /// needs to keep room there. A request leaves once none of its budgets
    /// is left; a settlement arriving later settles what remains. Returns
    /// how many requests left.
    pub fn forget_closed_periods(&self, at: UtcDateTime) -> usize {
        let judged = at.checked_sub(CLOSED_PERIOD_GRACE).unwrap_or(at);
        let closed = |key: &BudgetKey| key.period.start(judged) > key.start;
        let mut released: Vec<(BudgetKey, Held)> = Vec::new();
        let forgotten = {
            let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
            let before = requests.len();
            requests.retain(|_, hold| {
                let amount = hold.amount;
                hold.keys.retain(|key| {
                    let gone = closed(key);
                    if gone {
                        released.push((*key, amount));
                    }
                    !gone
                });
                !hold.keys.is_empty()
            });
            before - requests.len()
        };
        if !released.is_empty() {
            let mut inner = self.lock();
            for (key, amount) in released {
                if let Some(budget) = inner.budgets.get_mut(&key) {
                    budget.held = sub(budget.held, amount);
                }
            }
        }
        forgotten
    }

    /// Starts a claim on `key` if one is due: the far zone is unfenced, the
    /// budget is not being released, has no claim in flight, and has no
    /// usable claim or was admitted to from memory since its claim was
    /// written; and no claim was asked for in the last `interval`. Closes
    /// the budget's far zone until [`finish_renewal`](Self::finish_renewal).
    pub fn begin_renewal(
        &self,
        key: BudgetKey,
        now: Instant,
        interval: Duration,
    ) -> Option<Renewal> {
        self.begin(key, now, interval, true)
    }

    /// As [`begin_renewal`](Self::begin_renewal), but only for a budget
    /// admitted to from memory since its claim was written: no request
    /// asked for this budget lately, so one with no usable claim is left
    /// alone (and the sweep releases it once idle).
    pub fn begin_renewal_if_used(
        &self,
        key: BudgetKey,
        now: Instant,
        interval: Duration,
    ) -> Option<Renewal> {
        self.begin(key, now, interval, false)
    }

    /// Whether this zone keeps anything for `key`.
    #[must_use]
    pub fn tracks(&self, key: BudgetKey) -> bool {
        self.lock().budgets.contains_key(&key)
    }

    fn begin(
        &self,
        key: BudgetKey,
        now: Instant,
        interval: Duration,
        asked: bool,
    ) -> Option<Renewal> {
        let mut inner = self.lock();
        if !inner.unfenced || (!asked && !inner.budgets.contains_key(&key)) {
            return None;
        }
        let generation = inner.generation;
        let budget = inner.budgets.entry(key).or_default();
        let wanted = (asked && budget.claim.is_none())
            || budget.admitted_since_write
            || (budget.rewrite_due && budget.held != Held::default());
        let rested = budget
            .attempted_at
            .is_none_or(|at| now.saturating_duration_since(at) >= interval);
        if budget.renewing || budget.releasing || !wanted || !rested {
            return None;
        }
        budget.renewing = true;
        budget.may_have_row = true;
        budget.attempted_at = Some(now);
        // A void from here on marks it again; a failure, below, too.
        let rewrite = std::mem::take(&mut budget.rewrite_due);
        Some(Renewal {
            key,
            held: budget.held,
            generation,
            rewrite,
        })
    }

    /// Ends a claim begun by [`begin_renewal`](Self::begin_renewal). A
    /// written, open claim that covers the holds it was sized on, from the
    /// current generation, becomes the budget's allowance, its exposure
    /// restarting from those holds; anything else (closed, failed, too
    /// small, or fenced or reloaded since it began) leaves the budget with
    /// no usable claim. Returns whether the budget now admits from memory.
    pub fn finish_renewal(&self, renewal: Renewal, outcome: ClaimOutcome) -> bool {
        if matches!(outcome, ClaimOutcome::Failed) {
            self.claim_failures.fetch_add(1, Ordering::Relaxed);
        }
        let mut inner = self.lock();
        let current = inner.generation == renewal.generation;
        let Some(budget) = inner.budgets.get_mut(&renewal.key) else {
            return false;
        };
        budget.renewing = false;
        budget.admitted_since_write = false;
        // A failed rewrite rolled back: the old row stays as it was.
        budget.rewrite_due |= renewal.rewrite && matches!(outcome, ClaimOutcome::Failed);
        budget.claim = match outcome {
            ClaimOutcome::Written(claim) if current && claim.open => {
                let limits = Limits {
                    micros: claim.micros,
                    tokens: claim.tokens,
                };
                limits.covers(renewal.held).then_some(limits)
            }
            ClaimOutcome::Written(_) | ClaimOutcome::Failed | ClaimOutcome::NoLimit => None,
        };
        budget.spent = renewal.held;
        budget.claim.is_some()
    }

    /// What the metrics show, now.
    pub fn stats(&self) -> FarZoneStats {
        let (open, claims, renewals_in_flight) = {
            let inner = self.lock();
            let count = |test: fn(&Allowance) -> bool| {
                inner.budgets.values().filter(|budget| test(budget)).count()
            };
            (
                inner.unfenced,
                count(|budget| budget.claim.is_some()),
                count(|budget| budget.renewing),
            )
        };
        let unsettled_requests = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        FarZoneStats {
            open,
            claims,
            unsettled_requests,
            admitted_total: self.admitted.load(Ordering::Relaxed),
            near_admitted_total: self.near_admitted.load(Ordering::Relaxed),
            claim_failures_total: self.claim_failures.load(Ordering::Relaxed),
            renewals_in_flight,
            release_failures_total: self.release_failures.load(Ordering::Relaxed),
        }
    }

    /// Counts a hard-cap request admitted through Postgres (the near zone,
    /// or the far zone closed to it), for `/metrics`.
    pub fn near_admitted(&self) {
        self.near_admitted.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a claim delete that failed or ran out of time (shown on
    /// `/metrics`; the caller logs the cause).
    pub fn release_failed(&self) {
        self.release_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Closes the far zone and voids every claim: after a failed or late
    /// resync, or a lapsed heartbeat. Renewals in flight open nothing, and
    /// nothing is admitted or claimed until [`unfence`](Self::unfence).
    pub fn fence(&self) {
        let mut inner = self.lock();
        inner.unfenced = false;
        Self::void_all(&mut inner, false);
    }

    /// Opens the far zone. The caller's contract: a resync has just
    /// succeeded within its deadline, every live heartbeat carries a window
    /// (no gateway from before claims is running), and two resync intervals
    /// have passed since this gateway's first heartbeat.
    pub fn unfence(&self) {
        self.lock().unfenced = true;
    }

    /// Voids every claim, and renewals in flight, without closing the far
    /// zone: after a reload, so no budget is admitted past a cap added or
    /// lowered since its claim was written.
    pub fn close_all(&self) {
        Self::void_all(&mut self.lock(), true);
    }

    /// Voids `key`'s claim (not a renewal in flight, which opens only on
    /// what it was sized on), so the next pass claims it again: its cap in
    /// force is no longer the one the claim was sized on.
    pub fn void(&self, key: BudgetKey) {
        if let Some(budget) = self.lock().budgets.get_mut(&key)
            && !budget.renewing
        {
            budget.claim = None;
            budget.attempted_at = None;
            budget.rewrite_due |= budget.may_have_row;
        }
    }

    /// Voids every claim; `rewrite`: the caps may have changed, so a row
    /// with holds open is rewritten even unused.
    fn void_all(inner: &mut Inner, rewrite: bool) {
        inner.generation = inner.generation.wrapping_add(1);
        for budget in inner.budgets.values_mut() {
            budget.claim = None;
            budget.attempted_at = None;
            budget.rewrite_due |= rewrite && budget.may_have_row;
        }
    }

    /// Finds budgets with nothing unsettled, no renewal or release in flight
    /// and no claim asked for in the last `interval`. Those that never began
    /// a claim are forgotten; the rest are marked releasing and returned:
    /// delete their rows, then call [`finish_release`](Self::finish_release)
    /// for each.
    pub fn sweep(&self, now: Instant, interval: Duration) -> Vec<BudgetKey> {
        let mut inner = self.lock();
        let mut releasing = Vec::new();
        inner.budgets.retain(|key, budget| {
            let idle = budget.held == Held::default()
                && !budget.renewing
                && !budget.releasing
                && budget
                    .attempted_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= interval);
            if !idle {
                return true;
            }
            if !budget.may_have_row {
                return false;
            }
            budget.releasing = true;
            budget.claim = None;
            releasing.push(*key);
            true
        });
        releasing
    }

    /// Ends a release begun by [`sweep`](Self::sweep): forgets the budget
    /// once its row is deleted, or leaves it for the next sweep if the
    /// delete failed.
    pub fn finish_release(&self, key: BudgetKey, deleted: bool) {
        let mut inner = self.lock();
        if deleted {
            if inner
                .budgets
                .get(&key)
                .is_some_and(|budget| budget.releasing)
            {
                inner.budgets.remove(&key);
            }
        } else if let Some(budget) = inner.budgets.get_mut(&key) {
            budget.releasing = false;
        }
    }

    /// What this gateway holds unsettled from memory on `key`.
    #[must_use]
    pub fn held(&self, key: BudgetKey) -> Held {
        self.lock()
            .budgets
            .get(&key)
            .map_or_else(Held::default, |budget| budget.held)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::{date, datetime};
    use uuid::Uuid;

    use super::*;
    use crate::{budget::BudgetScope, period::Period};

    const INTERVAL: Duration = Duration::from_secs(1);

    fn key(n: u128) -> BudgetKey {
        BudgetKey {
            scope: BudgetScope::Developer,
            subject: Uuid::from_u128(n),
            period: Period::Daily,
            start: date!(2026 - 12 - 03),
        }
    }

    fn usd(micros: i64) -> Held {
        Held { micros, tokens: 0 }
    }

    fn claim(micros: i64) -> Claim {
        Claim {
            micros: Some(micros),
            tokens: None,
            open: true,
        }
    }

    /// An unfenced zone, as after a gateway's first good resyncs.
    fn open_zone() -> FarZone {
        let zone = FarZone::new();
        zone.unfence();
        zone
    }

    /// Claims `micros` on `key` at `now`, as a gateway's first claim does.
    fn claimed(zone: &FarZone, key: BudgetKey, micros: i64, now: Instant) {
        let renewal = zone
            .begin_renewal(key, now, INTERVAL)
            .expect("a first claim is due");
        assert!(zone.finish_renewal(renewal, ClaimOutcome::Written(claim(micros))));
    }

    #[test]
    fn nothing_is_admitted_from_memory_without_a_claim() {
        // Arrange
        let zone = open_zone();

        // Act
        let admitted = zone.try_admit(&[key(1)], usd(1));

        // Assert
        assert_eq!(admitted, None);
    }

    #[test]
    fn admissions_fill_the_claim_and_stop_at_it() {
        // Arrange
        let zone = open_zone();
        claimed(&zone, key(1), 100, Instant::now());

        // Act
        let first = zone.try_admit(&[key(1)], usd(60));
        let second = zone.try_admit(&[key(1)], usd(40));
        let third = zone.try_admit(&[key(1)], usd(1));

        // Assert
        assert!(first.is_some());
        assert!(second.is_some());
        assert_eq!(third, None, "the claim is used up exactly at its size");
        assert_eq!(zone.held(key(1)), usd(100));
    }

    #[test]
    fn a_settlement_does_not_give_the_allowance_back() {
        // Arrange: the second review's high, a $100 claim spent three times.
        let zone = open_zone();
        claimed(&zone, key(1), 100, Instant::now());
        let hold = zone.try_admit(&[key(1)], usd(100)).expect("fits");

        // Act
        zone.settle(hold);
        let again = zone.try_admit(&[key(1)], usd(1));

        // Assert
        assert_eq!(again, None);
        assert_eq!(zone.held(key(1)), Held::default());
    }

    #[test]
    fn a_renewal_refills_from_the_holds_still_unsettled() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let settled = zone.try_admit(&[key(1)], usd(70)).expect("fits");
        let _open = zone.try_admit(&[key(1)], usd(30)).expect("fits");
        zone.settle(settled);

        // Act
        let renewal = zone
            .begin_renewal(key(1), start + INTERVAL, INTERVAL)
            .expect("admitted since the claim, and an interval later");
        let held = renewal.held();
        let opened = zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100)));

        // Assert: the claim covers the 30 still open, so 70 more fit.
        assert_eq!(held, usd(30));
        assert!(opened);
        assert!(zone.try_admit(&[key(1)], usd(70)).is_some());
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
    }

    #[test]
    fn a_renewal_in_flight_closes_the_far_zone() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _hold = zone.try_admit(&[key(1)], usd(10)).expect("fits");
        let renewal = zone
            .begin_renewal(key(1), start + INTERVAL, INTERVAL)
            .expect("due");

        // Act
        let during = zone.try_admit(&[key(1)], usd(1));

        // Assert: what the claim was sized on can't grow before it commits.
        assert_eq!(during, None);
        assert_eq!(renewal.held(), usd(10));
        assert!(zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100))));
        assert!(zone.try_admit(&[key(1)], usd(1)).is_some());
    }

    #[test]
    fn a_failed_renewal_voids_the_claim() {
        // Arrange: a lost COMMIT answer, new size unknown.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _hold = zone.try_admit(&[key(1)], usd(10)).expect("fits");
        let renewal = zone
            .begin_renewal(key(1), start + INTERVAL, INTERVAL)
            .expect("due");

        // Act
        let opened = zone.finish_renewal(renewal, ClaimOutcome::Failed);

        // Assert: not even the old claim's room is used any more.
        assert!(!opened);
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
        assert_eq!(zone.held(key(1)), usd(10), "the open hold is still owed");
    }

    #[test]
    fn a_closed_claim_sends_the_budget_to_postgres() {
        // Arrange
        let zone = open_zone();
        let renewal = zone
            .begin_renewal(key(1), Instant::now(), INTERVAL)
            .expect("due");

        // Act
        let opened = zone.finish_renewal(
            renewal,
            ClaimOutcome::Written(Claim {
                micros: Some(0),
                tokens: None,
                open: false,
            }),
        );

        // Assert
        assert!(!opened);
        assert_eq!(zone.try_admit(&[key(1)], usd(0)), None);
    }

    #[test]
    fn a_fence_voids_every_claim_and_keeps_the_holds() {
        // Arrange
        let now = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, now);
        claimed(&zone, key(2), 100, now);
        let _hold = zone.try_admit(&[key(1)], usd(10)).expect("fits");

        // Act
        zone.fence();

        // Assert
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
        assert_eq!(zone.try_admit(&[key(2)], usd(1)), None);
        assert_eq!(zone.held(key(1)), usd(10));
        assert_eq!(
            zone.begin_renewal(key(1), now, INTERVAL),
            None,
            "fenced: no claims"
        );
        zone.unfence();
        let renewal = zone
            .begin_renewal(key(1), now, INTERVAL)
            .expect("unfenced, a voided budget may claim again at once");
        assert_eq!(
            renewal.held(),
            usd(10),
            "the next claim covers the open hold"
        );
    }

    #[test]
    fn a_renewal_begun_before_a_fence_opens_nothing() {
        // Arrange: part 2's high, a claim deleted as dead while the resync
        // was in flight, then the gateway un-fenced.
        let zone = open_zone();
        let renewal = zone
            .begin_renewal(key(1), Instant::now(), INTERVAL)
            .expect("due");
        zone.fence();

        // Act
        let opened = zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100)));

        // Assert
        assert!(!opened);
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
    }

    #[test]
    fn renewals_are_at_most_one_per_interval_and_only_when_used() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);

        // Act
        let unused = zone.begin_renewal(key(1), start + INTERVAL, INTERVAL);
        let _hold = zone.try_admit(&[key(1)], usd(1)).expect("fits");
        let too_soon = zone.begin_renewal(key(1), start + INTERVAL / 2, INTERVAL);
        let due = zone.begin_renewal(key(1), start + INTERVAL, INTERVAL);
        let twice = zone.begin_renewal(key(1), start + INTERVAL * 3, INTERVAL);

        // Assert
        assert_eq!(unused, None, "nothing admitted since the claim");
        assert_eq!(too_soon, None);
        assert!(due.is_some());
        assert_eq!(twice, None, "one renewal in flight at a time");
    }

    #[test]
    fn a_request_is_admitted_under_every_budget_or_none() {
        // Arrange: the member's claim has room, the team's doesn't.
        let now = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, now);
        claimed(&zone, key(2), 5, now);

        // Act
        let both = zone.try_admit(&[key(1), key(2)], usd(10));

        // Assert
        assert_eq!(both, None);
        assert_eq!(
            zone.held(key(1)),
            Held::default(),
            "nothing held on the one that fit"
        );
    }

    #[test]
    fn a_budget_named_twice_is_held_once() {
        // Arrange
        let zone = open_zone();
        claimed(&zone, key(1), 100, Instant::now());

        // Act
        let hold = zone.try_admit(&[key(1), key(1)], usd(10)).expect("fits");
        zone.settle(hold);

        // Assert
        assert_eq!(zone.held(key(1)), Held::default());
        assert!(zone.try_admit(&[key(1)], usd(90)).is_some());
    }

    #[test]
    fn an_uncapped_measure_does_not_limit_and_a_capped_one_does() {
        // Arrange: tokens capped at 1,000, dollars not.
        let zone = open_zone();
        let renewal = zone
            .begin_renewal(key(1), Instant::now(), INTERVAL)
            .expect("due");
        assert!(zone.finish_renewal(
            renewal,
            ClaimOutcome::Written(Claim {
                micros: None,
                tokens: Some(1_000),
                open: true,
            }),
        ));

        // Act
        let rich = zone.try_admit(
            &[key(1)],
            Held {
                micros: i64::MAX,
                tokens: 1_000,
            },
        );
        let more = zone.try_admit(
            &[key(1)],
            Held {
                micros: 0,
                tokens: 1,
            },
        );

        // Assert
        assert!(rich.is_some());
        assert_eq!(more, None);
    }

    #[test]
    fn an_amount_that_would_overflow_or_is_negative_is_not_admitted() {
        // Arrange
        let zone = open_zone();
        claimed(&zone, key(1), i64::MAX, Instant::now());
        let _hold = zone.try_admit(&[key(1)], usd(i64::MAX)).expect("fits");

        // Act
        let overflow = zone.try_admit(&[key(1)], usd(1));
        let negative = open_zone().try_admit(&[key(1)], usd(-1));

        // Assert
        assert_eq!(overflow, None);
        assert_eq!(negative, None);
    }

    #[test]
    fn a_sweep_releases_idle_claims_and_keeps_open_holds() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        claimed(&zone, key(2), 100, start);
        let _open = zone.try_admit(&[key(2)], usd(1)).expect("fits");

        // Act
        let early = zone.sweep(start, INTERVAL);
        let later = zone.sweep(start + INTERVAL, INTERVAL);

        // Assert
        assert!(early.is_empty(), "a claim just asked for is kept");
        assert_eq!(later, vec![key(1)], "a budget with an open hold is kept");
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
        assert!(zone.try_admit(&[key(2)], usd(1)).is_some());
    }

    #[test]
    fn no_claim_begins_while_its_release_is_in_flight() {
        // Arrange: the review's high, a late DELETE removing a new claim.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let released = zone.sweep(start + INTERVAL, INTERVAL);
        assert_eq!(released, vec![key(1)]);

        // Act
        let during = zone.begin_renewal(key(1), start + INTERVAL * 2, INTERVAL);
        zone.finish_release(key(1), true);
        let after = zone.begin_renewal(key(1), start + INTERVAL * 2, INTERVAL);

        // Assert
        assert_eq!(during, None);
        assert!(after.is_some(), "a forgotten budget claims afresh");
    }

    #[test]
    fn a_failed_release_is_tried_again() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        assert_eq!(zone.sweep(start + INTERVAL, INTERVAL), vec![key(1)]);

        // Act
        zone.finish_release(key(1), false);
        let again = zone.sweep(start + INTERVAL * 2, INTERVAL);

        // Assert
        assert_eq!(again, vec![key(1)]);
    }

    #[test]
    fn every_budget_that_may_have_a_row_is_released() {
        // Arrange: a failed claim may have committed; a fenced one may still
        // be there; a closed one with holds writes a row the size of them.
        let start = Instant::now();
        let zone = open_zone();
        let failed = zone.begin_renewal(key(1), start, INTERVAL).expect("due");
        let _ = zone.finish_renewal(failed, ClaimOutcome::Failed);
        claimed(&zone, key(2), 100, start);
        zone.close_all();
        let _never = zone.held(key(3));

        // Act
        let mut released = zone.sweep(start + INTERVAL, INTERVAL);
        released.sort_by_key(|key| key.subject);

        // Assert
        assert_eq!(released, vec![key(1), key(2)]);
    }

    #[test]
    fn a_renewal_counts_a_hold_that_settles_while_it_is_in_flight() {
        // Arrange: the review's critical. The claim is sized on 30 held; the
        // hold settles (and its counter commits) before the answer arrives.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let hold = zone.try_admit(&[key(1)], usd(30)).expect("fits");
        let renewal = zone
            .begin_renewal(key(1), start + INTERVAL, INTERVAL)
            .expect("due");
        zone.settle(hold);

        // Act
        assert!(zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100))));

        // Assert: exposure restarts from the 30 the claim covered, so only
        // 70 more fit, not 100.
        assert!(zone.try_admit(&[key(1)], usd(70)).is_some());
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
    }

    #[test]
    fn a_written_claim_smaller_than_its_holds_is_not_used() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _hold = zone.try_admit(&[key(1)], usd(50)).expect("fits");
        let renewal = zone
            .begin_renewal(key(1), start + INTERVAL, INTERVAL)
            .expect("due");

        // Act
        let opened = zone.finish_renewal(renewal, ClaimOutcome::Written(claim(40)));

        // Assert
        assert!(!opened);
        assert_eq!(zone.try_admit(&[key(1)], usd(0)), None);
    }

    #[test]
    fn a_new_zone_is_fenced_until_told_otherwise() {
        // Arrange
        let zone = FarZone::new();

        // Act
        let claim = zone.begin_renewal(key(1), Instant::now(), INTERVAL);

        // Assert
        assert_eq!(claim, None);
    }

    #[test]
    fn a_fenced_zone_admits_nothing_until_unfenced_and_claimed_again() {
        // Arrange
        let now = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, now);
        zone.fence();

        // Act
        zone.unfence();
        let before_claim = zone.try_admit(&[key(1)], usd(1));
        claimed(&zone, key(1), 100, now);
        let after_claim = zone.try_admit(&[key(1)], usd(1));

        // Assert
        assert_eq!(before_claim, None);
        assert!(after_claim.is_some());
    }

    #[test]
    fn a_reload_voids_claims_and_renewals_in_flight() {
        // Arrange: a cap lowered since the claim was written.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let renewal = zone.begin_renewal(key(2), start, INTERVAL).expect("due");

        // Act
        zone.close_all();
        let opened = zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100)));

        // Assert
        assert!(!opened);
        assert_eq!(zone.try_admit(&[key(1)], usd(1)), None);
        assert!(
            zone.begin_renewal(key(1), start, INTERVAL).is_some(),
            "still unfenced: claims again under the new limits at once"
        );
    }

    #[test]
    fn a_reload_rewrites_the_row_of_a_budget_holding_unsettled_requests() {
        // Arrange: Rosa's #49 LOW 7. A budget with holds still open, renewed
        // since its last admission, so nothing marks it used; a reload (a
        // cap added to a measure, say) leaves its row as written before.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _open = zone.try_admit(&[key(1)], usd(30)).expect("fits");
        let renewal = zone
            .begin_renewal_if_used(key(1), start + INTERVAL, INTERVAL)
            .expect("used since its claim");
        zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100)));

        // Act
        zone.close_all();
        let unasked = zone.begin_renewal_if_used(key(1), start + 2 * INTERVAL, INTERVAL);

        // Assert: its row is rewritten on the next pass, not left until a
        // request asks or the holds settle.
        let renewal = unasked.expect("a reload makes a row with holds due");
        zone.finish_renewal(renewal, ClaimOutcome::Written(claim(100)));
        assert!(
            zone.begin_renewal_if_used(key(1), start + 3 * INTERVAL, INTERVAL)
                .is_none(),
            "rewritten once, then only when used"
        );
    }

    #[test]
    fn a_reload_leaves_an_idle_budget_to_the_sweep() {
        // Arrange: nothing held, so the sweep deletes the row instead.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);

        // Act
        zone.close_all();
        let renewal = zone.begin_renewal_if_used(key(1), start + INTERVAL, INTERVAL);
        let released = zone.sweep(start + INTERVAL, INTERVAL);

        // Assert
        assert!(renewal.is_none());
        assert_eq!(released, vec![key(1)]);
    }

    #[test]
    fn a_renewal_begun_before_a_reload_does_not_clear_the_rewrite() {
        // Arrange: the renewal in flight read the old cap.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _open = zone.try_admit(&[key(1)], usd(30)).expect("fits");
        let stale = zone
            .begin_renewal_if_used(key(1), start + INTERVAL, INTERVAL)
            .expect("used since its claim");

        // Act
        zone.close_all();
        zone.finish_renewal(stale, ClaimOutcome::Written(claim(100)));
        let again = zone.begin_renewal_if_used(key(1), start + 2 * INTERVAL, INTERVAL);

        // Assert
        assert!(again.is_some(), "the row may still hold the old cap");
    }

    #[test]
    fn a_failed_rewrite_is_tried_again() {
        // Arrange: a reload marks a budget with holds open for a rewrite.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _open = zone.try_admit(&[key(1)], usd(30)).expect("fits");
        let used = zone
            .begin_renewal_if_used(key(1), start + INTERVAL, INTERVAL)
            .expect("used since its claim");
        zone.finish_renewal(used, ClaimOutcome::Written(claim(100)));
        zone.close_all();
        let rewrite = zone
            .begin_renewal_if_used(key(1), start + 2 * INTERVAL, INTERVAL)
            .expect("due for a rewrite");

        // Act: the claim's transaction fails; the old row stays.
        zone.finish_renewal(rewrite, ClaimOutcome::Failed);
        let again = zone.begin_renewal_if_used(key(1), start + 3 * INTERVAL, INTERVAL);

        // Assert
        assert!(again.is_some(), "the old row may still be unbounded");
    }

    #[test]
    fn a_fence_alone_does_not_rewrite_rows() {
        // Arrange: a fence voids claims Postgres may have deleted; it
        // changes no cap, so an unused budget waits to be asked for.
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _open = zone.try_admit(&[key(1)], usd(30)).expect("fits");
        let used = zone
            .begin_renewal_if_used(key(1), start + INTERVAL, INTERVAL)
            .expect("used since its claim");
        zone.finish_renewal(used, ClaimOutcome::Written(claim(100)));

        // Act
        zone.fence();
        zone.unfence();
        let unasked = zone.begin_renewal_if_used(key(1), start + 2 * INTERVAL, INTERVAL);

        // Assert
        assert!(unasked.is_none());
    }

    #[test]
    fn a_failed_renewal_from_before_a_fence_opens_nothing() {
        // Arrange
        let zone = open_zone();
        let renewal = zone
            .begin_renewal(key(1), Instant::now(), INTERVAL)
            .expect("due");
        zone.fence();
        zone.unfence();

        // Act
        let opened = zone.finish_renewal(renewal, ClaimOutcome::Failed);

        // Assert
        assert!(!opened);
        assert_eq!(zone.try_admit(&[key(1)], usd(0)), None);
    }

    #[test]
    fn a_request_that_holds_nothing_does_not_make_a_renewal_due() {
        // Arrange
        let start = Instant::now();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let _free = zone.try_admit(&[key(1)], Held::default()).expect("fits");

        // Act
        let renewal = zone.begin_renewal(key(1), start + INTERVAL, INTERVAL);

        // Assert
        assert_eq!(renewal, None);
    }

    #[test]
    fn both_measures_are_checked_together() {
        // Arrange
        let zone = open_zone();
        let renewal = zone
            .begin_renewal(key(1), Instant::now(), INTERVAL)
            .expect("due");
        assert!(zone.finish_renewal(
            renewal,
            ClaimOutcome::Written(Claim {
                micros: Some(100),
                tokens: Some(1_000),
                open: true,
            }),
        ));

        // Act
        let tokens_over = zone.try_admit(
            &[key(1)],
            Held {
                micros: 1,
                tokens: 1_001,
            },
        );
        let dollars_over = zone.try_admit(
            &[key(1)],
            Held {
                micros: 101,
                tokens: 1,
            },
        );
        let both_fit = zone.try_admit(
            &[key(1)],
            Held {
                micros: 100,
                tokens: 1_000,
            },
        );

        // Assert
        assert_eq!(tokens_over, None);
        assert_eq!(dollars_over, None);
        assert!(both_fit.is_some());
    }

    #[test]
    fn two_periods_of_one_budget_are_separate_claims() {
        // Arrange
        let now = Instant::now();
        let zone = open_zone();
        let today = key(1);
        let tomorrow = BudgetKey {
            start: date!(2026 - 12 - 04),
            ..today
        };
        claimed(&zone, today, 100, now);

        // Act
        let used = zone.try_admit(&[today], usd(100));
        let next = zone.try_admit(&[tomorrow], usd(1));

        // Assert
        assert!(used.is_some());
        assert_eq!(next, None, "a new period needs its own claim");
    }

    #[test]
    fn concurrent_admissions_never_pass_the_claim() {
        // Arrange
        let zone = std::sync::Arc::new(open_zone());
        claimed(&zone, key(1), 1_000, Instant::now());

        // Act
        let admitted: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let zone = std::sync::Arc::clone(&zone);
                    scope.spawn(move || {
                        (0..500)
                            .filter_map(|_| zone.try_admit(&[key(1)], usd(3)))
                            .map(std::mem::forget)
                            .count()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("no panic"))
                .sum()
        });

        // Assert: 333 holds of 3 fit in 1,000, and not one more.
        assert_eq!(admitted, 333);
        assert_eq!(zone.held(key(1)), usd(999));
    }

    #[test]
    fn a_request_s_hold_is_kept_until_its_settlement_and_settled_once() {
        // Arrange
        let zone = open_zone();
        let now = Instant::now();
        claimed(&zone, key(1), 1_000, now);

        // Act
        let admitted = zone.admit_request("req-a", &[key(1)], usd(300));
        let held_before = zone.held(key(1));
        zone.settle_request("req-a");
        zone.settle_request("req-a");

        // Assert
        assert!(admitted);
        assert_eq!(held_before, usd(300));
        assert_eq!(zone.held(key(1)), Held::default());
    }

    fn weekly(n: u128) -> BudgetKey {
        BudgetKey {
            period: Period::Weekly,
            // The Monday of key()'s week.
            start: date!(2026 - 11 - 30),
            ..key(n)
        }
    }

    fn utc(at: time::PrimitiveDateTime) -> UtcDateTime {
        at.as_utc()
    }

    #[test]
    fn a_lost_settlement_s_hold_is_forgotten_once_its_period_has_closed() {
        // Arrange: req-a's settlement is lost, so it is never settled.
        let zone = open_zone();
        claimed(&zone, key(1), 1_000, Instant::now());
        assert!(zone.admit_request("req-a", &[key(1)], usd(300)));

        // Act: well into the next day.
        let forgotten = zone.forget_closed_periods(utc(datetime!(2026-12-04 01:00)));

        // Assert
        assert_eq!(forgotten, 1);
        assert_eq!(zone.held(key(1)), Held::default());
        assert_eq!(zone.stats().unsettled_requests, 0);
    }

    #[test]
    fn a_hold_is_kept_while_its_period_is_open_or_just_closed() {
        // Arrange
        let zone = open_zone();
        claimed(&zone, key(1), 1_000, Instant::now());
        assert!(zone.admit_request("req-a", &[key(1)], usd(300)));

        // Act: the same day, then just past midnight (inside the grace).
        let same_day = zone.forget_closed_periods(utc(datetime!(2026-12-03 23:59)));
        let just_after = zone.forget_closed_periods(utc(datetime!(2026-12-04 00:01)));

        // Assert
        assert_eq!((same_day, just_after), (0, 0));
        assert_eq!(zone.held(key(1)), usd(300));
        assert_eq!(zone.stats().unsettled_requests, 1);
    }

    #[test]
    fn a_hold_leaves_each_budget_as_that_budget_s_period_closes() {
        // Arrange: one request under a daily and a weekly budget.
        let zone = open_zone();
        let now = Instant::now();
        claimed(&zone, key(1), 1_000, now);
        claimed(&zone, weekly(1), 1_000, now);
        assert!(zone.admit_request("req-a", &[key(1), weekly(1)], usd(300)));

        // Act: the day has closed, the week has not.
        let forgotten = zone.forget_closed_periods(utc(datetime!(2026-12-04 01:00)));

        // Assert: the daily budget no longer counts it; the weekly still does.
        assert_eq!(forgotten, 0);
        assert_eq!(zone.held(key(1)), Held::default());
        assert_eq!(zone.held(weekly(1)), usd(300));
        assert_eq!(zone.stats().unsettled_requests, 1);

        // Act: a settlement arriving now settles what is left, once.
        zone.settle_request("req-a");

        // Assert
        assert_eq!(zone.held(weekly(1)), Held::default());
        assert_eq!(zone.held(key(1)), Held::default());
        assert_eq!(zone.stats().unsettled_requests, 0);
    }

    #[test]
    fn a_settlement_after_its_hold_was_forgotten_changes_nothing() {
        // Arrange
        let zone = open_zone();
        claimed(&zone, key(1), 1_000, Instant::now());
        assert!(zone.admit_request("req-a", &[key(1)], usd(300)));
        zone.forget_closed_periods(utc(datetime!(2026-12-04 01:00)));

        // Act
        zone.settle_request("req-a");

        // Assert
        assert_eq!(zone.held(key(1)), Held::default());
    }

    #[test]
    fn a_budget_whose_closed_holds_are_forgotten_can_be_swept() {
        // Arrange
        let zone = open_zone();
        let now = Instant::now();
        claimed(&zone, key(1), 1_000, now);
        assert!(zone.admit_request("req-a", &[key(1)], usd(300)));
        let later = now + INTERVAL;
        assert!(zone.sweep(later, INTERVAL).is_empty(), "held: kept");

        // Act
        zone.forget_closed_periods(utc(datetime!(2026-12-04 01:00)));
        let released = zone.sweep(later, INTERVAL);

        // Assert
        assert_eq!(released, vec![key(1)]);
    }

    #[test]
    fn a_request_not_admitted_from_memory_keeps_nothing_to_settle() {
        // Arrange
        let zone = open_zone();
        let now = Instant::now();
        claimed(&zone, key(1), 100, now);
        assert!(zone.admit_request("req-a", &[key(1)], usd(100)));

        // Act
        let admitted = zone.admit_request("req-b", &[key(1)], usd(1));
        zone.settle_request("req-b");

        // Assert: req-b took the Postgres path, and req-a's hold stands.
        assert!(!admitted);
        assert_eq!(zone.held(key(1)), usd(100));
    }

    #[test]
    fn an_unused_budget_is_renewed_only_when_asked_for() {
        // Arrange: a claim voided by a reload, and no request since.
        let zone = open_zone();
        let now = Instant::now();
        claimed(&zone, key(1), 1_000, now);
        zone.close_all();
        let later = now + INTERVAL;

        // Act
        let unasked = zone.begin_renewal_if_used(key(1), later, INTERVAL);
        let never_seen = zone.begin_renewal_if_used(key(2), later, INTERVAL);
        let asked = zone.begin_renewal(key(1), later, INTERVAL);

        // Assert
        assert!(unasked.is_none());
        assert!(never_seen.is_none());
        assert!(!zone.tracks(key(2)));
        let renewal = asked.expect("a request asked for it");
        assert!(!zone.finish_renewal(renewal, ClaimOutcome::Failed));
    }

    #[test]
    fn a_used_budget_is_renewed_unasked() {
        // Arrange
        let zone = open_zone();
        let now = Instant::now();
        claimed(&zone, key(1), 1_000, now);
        assert!(zone.try_admit(&[key(1)], usd(10)).is_some());

        // Act
        let renewal = zone.begin_renewal_if_used(key(1), now + INTERVAL, INTERVAL);

        // Assert
        assert_eq!(renewal.expect("used since written").held(), usd(10));
    }

    #[test]
    fn stats_count_what_the_metrics_show() {
        // Arrange
        let start = Instant::now();
        let fenced = FarZone::new();
        let zone = open_zone();
        claimed(&zone, key(1), 100, start);
        let failing = zone
            .begin_renewal(key(2), start, INTERVAL)
            .expect("a first claim is due");
        zone.finish_renewal(failing, ClaimOutcome::Failed);

        let in_flight = zone
            .begin_renewal(key(3), start, INTERVAL)
            .expect("a first claim is due");

        // Act
        assert!(zone.admit_request("req-1", &[key(1)], usd(10)));
        assert!(zone.admit_request("req-2", &[key(1)], usd(10)));
        assert!(!zone.admit_request("req-3", &[key(2)], usd(10)));
        zone.settle_request("req-1");
        zone.release_failed();
        zone.near_admitted();
        let stats = zone.stats();
        zone.finish_renewal(in_flight, ClaimOutcome::NoLimit);
        let finished = zone.stats();

        // Assert
        assert_eq!(
            stats,
            FarZoneStats {
                open: true,
                claims: 1,
                unsettled_requests: 1,
                admitted_total: 2,
                near_admitted_total: 1,
                claim_failures_total: 1,
                renewals_in_flight: 1,
                release_failures_total: 1,
            }
        );
        assert_eq!(finished.renewals_in_flight, 0, "{finished:?}");
        assert_eq!(
            fenced.stats(),
            FarZoneStats {
                open: false,
                ..FarZoneStats::default()
            }
        );
        zone.fence();
        let after = zone.stats();
        assert!(!after.open);
        assert_eq!(after.claims, 0, "a fence voids every claim");
        assert_eq!(after.admitted_total, 2, "counters never go down");
    }
}
