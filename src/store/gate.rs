//! `PgBudgetGate`: admission against the budgets in Postgres.
//!
//! The limits and policies come from the in-memory control snapshot; only
//! the spend counters are read from (and, in strict mode, written to) the
//! database, once per request:
//! - **strict**: one transaction locks the request's twelve counters (four
//!   subjects × three periods) in primary-key order, refuses if the estimate
//!   doesn't fit a limit, adds it to all twelve, and writes the `reserve`
//!   ledger entry;
//! - **loose**: refused only if a budget is already used up, judged by the
//!   in-memory counters while the spend resync is fresh ([`super::resync`]),
//!   else by one read of the twelve counters. Nothing is written until the
//!   response settles.
//!
//! **Policies.** The org cap is checked under the org's own policies; the
//! team and developer budgets, and the request's strategy, under the
//! stricter of the org's and the team's (a team can only tighten).
//!
//! Every counter is kept current even without a budget, so a budget added
//! mid-period sees the real spend.
//!
//! **Outages.** A connection failure marks the store down (`outage`);
//! until a probe reaches it, requests skip Postgres: under
//! `on_store_unavailable = allow` they are judged against the in-memory
//! counters (strict holds there too, and its hold is buffered), flagged
//! `during_outage`; under `block` they get a 503. While the buffer replays
//! (`Recovering`), requests are written to Postgres again but judged by the
//! in-memory counters, which include the buffered spend. A timeout or an
//! exhausted pool is a 503 for that request, and asks the writer to probe:
//! only a failed probe marks the store down. Any other database error is a
//! 503 for that request only.
//!
//! **A commit with no answer.** Once a reservation's `COMMIT` is sent,
//! giving up doesn't undo it. If no answer comes (past the commit wait in
//! [`GateTiming`], or the connection fails), admission asks Postgres on
//! another connection, from a small pool of its own, whether that
//! transaction committed: if it did, the request is admitted; if it rolled
//! back, the failure stands as above. If nobody can say, the hold stays
//! counted in memory, as Postgres may hold it (over-count, never under),
//! and the failure stands.

use std::{sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use sqlx::{
    AssertSqlSafe, Connection, PgConnection, PgPool, Postgres, Transaction, pool::PoolConnection,
};
use time::{UtcDateTime, UtcOffset};
use tokio::sync::Semaphore;

use super::{
    Fault, PgStore, begin_with_timeouts,
    check::{Charge, Check, Judged, exhausted},
    claims::{Held, HeldOn},
    counters::{Counters, Spent, SpentBy},
    failpoint::{Failpoint, Failpoints},
    fault, ledger,
    outage::{Counted, Health, HoldTicket, Outage, OutageHold},
    timing::GateTiming,
    two_zone::TwoZone,
};
use crate::{
    budget::{
        Admission, AdmitError, AdmitRequest, BudgetGate, BudgetScope, BudgetView, Dearest,
        Fallback, MemoryRead, Preview,
        rules::{Limit, OrgRules},
        settle::DURING_OUTAGE_FLAG,
    },
    control::{AlreadySet, ControlCache},
    identity::{AssertedEndUser, Identity},
    metrics::Refusal,
    period::PeriodStarts,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
};

const OVER_LIMIT_FLAG: &str = "over_limit";
/// The gateway waits this much longer than the server-side timeouts, so the
/// server gives up first and the transaction ends cleanly.
const CLIENT_TIMEOUT_MARGIN: Duration = Duration::from_millis(50);
/// The longest admission waits for a free connection. Queueing for one is
/// how a burst is absorbed, so this is longer than the reservation's own
/// timeout, but shorter than the pool's: past it the request gets a 503.
const CONNECTION_WAIT: Duration = Duration::from_secs(2);
/// How long to wait before asking again about a transaction still in
/// progress (its `COMMIT` may yet arrive, or its connection's end).
const RESOLVE_POLL: Duration = Duration::from_millis(20);

/// Admits requests against the budgets in Postgres.
pub struct PgBudgetGate {
    store: PgStore,
    cache: Arc<ControlCache>,
    default_tool_uses: u64,
    /// The longest a reservation (or loose check) may take on the server.
    timeout: Duration,
    /// `BEGIN` with `timeout` as the statement and lock timeouts, and
    /// [`GateTiming::idle_limit`] as the idle-in-transaction one: one
    /// round trip.
    begin: String,
    outage: Arc<Outage>,
    /// Where admission asks whether a commit that got no answer went
    /// through: never behind admissions queueing for `store`'s pool.
    lookups: PgPool,
    timing: GateTiming,
    /// Test-only failure injection; empty, and always passing, in a
    /// release build.
    failpoints: Failpoints,
    /// Strict's far zone, if this gateway has one ([`TwoZone`]).
    two_zone: Option<Arc<TwoZone>>,
}

impl PgBudgetGate {
    #[must_use]
    pub fn new(
        store: PgStore,
        cache: Arc<ControlCache>,
        default_tool_uses: u64,
        timeout: Duration,
        outage: Arc<Outage>,
    ) -> Self {
        Self::with_timing(
            store,
            cache,
            default_tool_uses,
            timeout,
            outage,
            GateTiming::default(),
        )
    }

    /// As [`PgBudgetGate::new`], waiting on a `COMMIT` as `timing` says
    /// (tests shorten it; each wait is at least 1 ms).
    #[doc(hidden)]
    #[must_use]
    pub fn with_timing(
        store: PgStore,
        cache: Arc<ControlCache>,
        default_tool_uses: u64,
        timeout: Duration,
        outage: Arc<Outage>,
        timing: GateTiming,
    ) -> Self {
        let timing = timing.floored();
        Self {
            lookups: store.lookup_pool(timing.resolve_wait),
            store,
            cache,
            default_tool_uses,
            timeout,
            begin: begin_with_timeouts(timeout, timing.idle_limit(timeout)),
            outage,
            timing,
            failpoints: Failpoints::default(),
            two_zone: None,
        }
    }

    /// This gate, admitting strict requests far from their caps from memory
    /// within this gateway's budget claims ([`TwoZone`]); its settlements
    /// release their holds there. The resync task keeps the claims.
    ///
    /// # Errors
    ///
    /// The gate's outage state already has a far zone: its settlements
    /// would release holds in the other one.
    pub fn with_two_zone(mut self, two_zone: Arc<TwoZone>) -> Result<Self, AlreadySet> {
        self.outage.attach_far_zone(Arc::clone(two_zone.zone()))?;
        self.two_zone = Some(two_zone);
        Ok(self)
    }

    /// Strict's far zone: `admission`, admitted from memory, if the store is
    /// up and the request fits this gateway's claim on every budget.
    fn far_admit(
        &self,
        request: &AdmitRequest<'_>,
        admission: &Admission,
        charge: Charge,
        check: &Check,
    ) -> Option<Admission> {
        let two_zone = self.two_zone.as_ref()?;
        let amount = Held {
            micros: charge.micros.get(),
            tokens: charge.tokens_stored(),
        };
        if !two_zone.admit(
            request.request_id.as_str(),
            request.identity,
            &check.limits,
            request.started_at,
            amount,
        ) {
            return None;
        }
        // The headers' rule (docs/usage-accounting.md): spend and holds,
        // never claims. The resync's copy lacks this gateway's unsettled
        // far-zone holds, this request's included, so they are added and
        // nothing is charged again.
        let spent = self.with_own_holds(
            request.identity,
            check,
            request.started_at,
            self.outage.spent(&check.counters),
        );
        let view = check.view(Enforcement::Strict, Charge::NOTHING, &spent);
        Some(Admission {
            far_zone: true,
            view,
            ..admission.clone()
        })
    }

    /// This gateway's unsettled far-zone holds on `check`'s budgets: none
    /// without a far zone.
    fn own_holds(&self, identity: &Identity, check: &Check, at: UtcDateTime) -> Vec<HeldOn> {
        self.two_zone
            .as_ref()
            .map(|two_zone| two_zone.own_holds(identity, &check.limits, at))
            .unwrap_or_default()
    }

    /// `spent` with this gateway's unsettled far-zone holds on `check`'s
    /// budgets added: neither Postgres nor the resync's copy counts them
    /// until their settlements commit, while a far-zone admission's headers
    /// do. The budget reads and the preview judge by it, so they show what
    /// the real headers would; so does every admission judged without the
    /// near zone's claims (from memory, or loose), so those holds and what
    /// it admits never pass a cap together. Unchanged without a far zone.
    fn with_own_holds(
        &self,
        identity: &Identity,
        check: &Check,
        at: UtcDateTime,
        spent: SpentBy,
    ) -> SpentBy {
        match &self.two_zone {
            Some(two_zone) => spent.with_held(two_zone.own_holds(identity, &check.limits, at)),
            None => spent,
        }
    }

    /// This gate, failing the points `failpoints` plans (tests only).
    #[cfg(feature = "failpoints")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_failpoints(mut self, failpoints: Failpoints) -> Self {
        self.failpoints = failpoints;
        self
    }

    async fn decide(
        &self,
        request: AdmitRequest<'_>,
        end_user: Option<&AssertedEndUser>,
    ) -> Result<Admission, AdmitError> {
        let eu_limits = if let Some(eu) = end_user {
            self.load_end_user_limits(request.identity.org_id, eu.id, request.started_at)
                .await?
        } else {
            Vec::new()
        };
        let Planned {
            check,
            admission,
            charge,
            on_outage,
        } = plan_with_end_user(
            &self.cache,
            self.default_tool_uses,
            &request,
            end_user,
            &eu_limits,
            |reason| self.outage.refused(reason),
        )?;
        let health = self.outage.health();
        if health == Health::Down {
            return self.during_outage(on_outage, &request, admission, charge, &check, Counted::No);
        }
        // Recovering: Postgres answers but lacks the buffered spend, so the
        // in-memory counters judge; the request is written to Postgres.
        let judge_in_memory = health == Health::Recovering;
        if admission.enforcement == Enforcement::Strict
            && health == Health::Up
            && let Some(far) = self.far_admit(&request, &admission, charge, &check)
        {
            return Ok(far);
        }
        let attempt = match admission.enforcement {
            Enforcement::Strict => {
                self.reserve(&request, &admission, charge, &check, judge_in_memory)
                    .await
            }
            // Loose judges by memory while recovering (memory has the
            // buffered spend) and while the resync is fresh (memory has
            // every gateway's spend, milestone 5a): no Postgres on its path.
            Enforcement::Loose if judge_in_memory || self.outage.resync_fresh() => check
                .assess(
                    Enforcement::Loose,
                    Charge::NOTHING,
                    &self.with_own_holds(
                        request.identity,
                        &check,
                        request.started_at,
                        self.outage.spent(&check.counters),
                    ),
                )
                .map_err(Failure::Refused),
            Enforcement::Loose => {
                self.check_loosely(&check, request.identity, request.started_at)
                    .await
            }
        };
        match attempt {
            Ok(Judged { over_limit, view }) => {
                if admission.enforcement == Enforcement::Strict
                    && let Some(two_zone) = &self.two_zone
                {
                    two_zone.zone().near_admitted();
                }
                Ok(Admission {
                    over_limit,
                    view,
                    ..admission
                })
            }
            Err(Failure::Refused(error)) => Err(error),
            Err(Failure::Down(why)) => {
                self.outage.mark_down(&why);
                self.during_outage(on_outage, &request, admission, charge, &check, Counted::No)
            }
            Err(Failure::DownHolding(why)) => {
                self.outage.mark_down(&why);
                self.during_outage(on_outage, &request, admission, charge, &check, Counted::Yes)
            }
            Err(Failure::Busy(why)) => {
                // Slow or out of connections: maybe down, maybe contention.
                // This request gets a 503; the writer probes the store.
                self.outage.suspect();
                self.outage.refused(Refusal::StoreBusy);
                Err(unavailable(&why))
            }
            Err(Failure::Broken(why)) => {
                self.outage.refused(Refusal::StoreError);
                Err(unavailable(&why))
            }
        }
    }

    /// The store is down: refuse under `block`; under `allow`, judge and
    /// hold in memory, buffering a strict hold for replay. `counted`: the
    /// hold is already in memory (its reservation's commit outcome is
    /// unknown), so it is counted once; refused, it stays counted. Its
    /// replay, under the same request ID, adds nothing to Postgres if the
    /// reservation did commit.
    fn during_outage(
        &self,
        policy: StoreUnavailable,
        request: &AdmitRequest<'_>,
        admission: Admission,
        charge: Charge,
        check: &Check,
        counted: Counted,
    ) -> Result<Admission, AdmitError> {
        if policy == StoreUnavailable::Block {
            // The outage itself is logged once, as an error.
            tracing::debug!("budget store unavailable and the outage policy is block; refusing");
            self.outage.refused(Refusal::OutageBlock);
            return Err(AdmitError::StoreUnavailable);
        }
        let admission = Admission {
            during_outage: true,
            ..admission
        };
        let hold = (admission.enforcement == Enforcement::Strict).then(|| OutageHold {
            request_id: request.request_id.as_str().to_owned(),
            identity: Arc::new(request.identity.clone()),
            model: request.facts.model_label().map(str::to_owned),
            admission: admission.clone(),
        });
        let enforcement = admission.enforcement;
        // Memory's counters lack this gateway's open far-zone holds: they
        // count beside them, or the two together could pass the cap.
        let own = self.own_holds(request.identity, check, request.started_at);
        let Judged { over_limit, view } =
            self.outage
                .admit_beside(check, enforcement, charge, hold, counted, &own)?;
        Ok(Admission {
            over_limit,
            view,
            ..admission
        })
    }

    /// Strict: holds `charge` against every counter, judged by the locked
    /// counters or, with `judge_in_memory`, by the in-memory ones (read
    /// while the rows are locked, so requests sharing a counter see each
    /// other's holds). Returns whether a limit was passed (only under the
    /// `alert` policy) and what is left once the hold is counted.
    async fn reserve(
        &self,
        request: &AdmitRequest<'_>,
        admission: &Admission,
        charge: Charge,
        check: &Check,
        judge_in_memory: bool,
    ) -> Result<Judged, Failure> {
        // On its own bigger than a blocking limit: no need to ask the database.
        if let Some((limit, _)) = check
            .limits
            .iter()
            .find(|(limit, alert)| !alert && charge.exceeds(limit, Spent::NONE))
        {
            return Err(Failure::Refused(exhausted(limit)));
        }
        // Everything up to the commit runs under the timeout; a timeout
        // drops the transaction, which rolls it back. The commit has its
        // own, longer bound ([`GateTiming::commit_wait`]) and is never cut
        // short by the prepare timeout. The client leaving can't cancel any
        // of this: the proxy runs admission in its own task, which hands the
        // ticket to the request's recorder.
        //
        // Waiting for a connection isn't part of that: it is bounded by the
        // pool's own acquire timeout, so a burst queues for connections
        // instead of failing with 503s.
        // Judged by memory, this gateway's own far-zone holds count too: its
        // claim, which covers them, may have lapsed while the store was down
        // and so be missing from the live claims (counted twice otherwise,
        // the safe side).
        let own = if judge_in_memory {
            self.own_holds(request.identity, check, request.started_at)
        } else {
            Vec::new()
        };
        let in_memory = judge_in_memory.then_some((&*self.outage, own.as_slice()));
        self.failpoints.hit(Failpoint::AdmitConnect)?;
        let mut conn = self.connection().await?;
        let failpoints = &self.failpoints;
        let far = self.two_zone.as_deref();
        let prepare = async {
            failpoints.hit(Failpoint::AdmitBegin)?;
            let mut tx = conn.begin_with(AssertSqlSafe(self.begin.clone())).await?;
            let outcome = prepare_reservation(
                &mut tx, request, admission, check, in_memory, far, failpoints,
            )
            .await;
            Ok::<_, sqlx::Error>((tx, outcome))
        };
        let (tx, outcome) =
            match tokio::time::timeout(self.timeout + CLIENT_TIMEOUT_MARGIN, prepare).await {
                Ok(Ok(prepared)) => prepared,
                Ok(Err(error)) => return Err(Failure::from(error)),
                Err(_) => return Err(Failure::Busy("the reservation timed out".into())),
            };
        let (judged, xact) = match outcome {
            Ok(Prepared::Held { judged, xact }) => (judged, xact),
            Ok(Prepared::AlreadyHeld) => {
                // A replay (needs a bug): nothing new held, nothing to show.
                rollback(tx, self.timeout).await;
                return Ok(Judged::default());
            }
            Err(failure) => {
                rollback(tx, self.timeout).await;
                return Err(failure);
            }
        };
        // Counted in memory before the commit, while the rows are locked,
        // so the next request on these counters sees it; undone once the
        // commit is known to have failed (the outage path, if taken, counts
        // it again).
        let (micros, tokens) = (charge.micros.get(), charge.tokens_stored());
        let hold = self.outage.count_hold(&check.counters, micros, tokens);
        let wait = self.timing.commit_wait_for(self.timeout);
        let answer = if let Err(injected) = self.failpoints.hit(Failpoint::AdmitCommitUnsent) {
            // The connection dies before the `COMMIT` leaves: never sent,
            // so Postgres rolls the transaction back when the session ends.
            drop(tx);
            Ok(Err(injected))
        } else {
            tokio::time::timeout(wait, tx.commit()).await.map(|answer| {
                answer.and_then(|()| self.failpoints.hit(Failpoint::AdmitCommitAnswerLost))
            })
        };
        let unanswered = match answer {
            Ok(Ok(())) => {
                self.outage.hold_committed(hold);
                return Ok(judged);
            }
            Ok(Err(error)) if rolled_back(&error) => {
                self.outage.hold_rolled_back(hold, &check.counters);
                return Err(Failure::from(error));
            }
            Ok(Err(error)) => Failure::from(error),
            Err(_) => Failure::Busy("the reservation's commit timed out".into()),
        };
        // No answer: the hold may have committed. This connection is done
        // with; ask Postgres on another.
        conn.close_on_drop();
        drop(conn);
        self.resolve(
            &xact,
            unanswered,
            &check.counters,
            hold,
            request.request_id.as_str(),
        )
        .await
        .map(|()| judged)
    }

    /// Settles a reservation whose `COMMIT` (in transaction `xact`) got no
    /// answer, failing with `unanswered`: `Ok` if it committed after all.
    /// If it rolled back, its hold leaves memory; if nobody can say, it
    /// stays counted there, as Postgres may hold it (over-count, never
    /// under), until request `request_id`'s hold is replayed or settled, or
    /// its periods end. A hold that did commit with no request to settle it
    /// is settled by the reaper.
    async fn resolve(
        &self,
        xact: &str,
        unanswered: Failure,
        counters: &Counters,
        hold: HoldTicket,
        request_id: &str,
    ) -> Result<(), Failure> {
        match self.commit_outcome(xact).await {
            Outcome::Committed => {
                self.outage.hold_committed(hold);
                Ok(())
            }
            Outcome::RolledBack => {
                self.outage.hold_rolled_back(hold, counters);
                Err(unanswered)
            }
            Outcome::Unknown => {
                self.outage.hold_unanswered(hold, request_id, xact);
                tracing::warn!(
                    "a budget reservation's commit got no answer and its outcome is unknown; \
                     its hold stays counted"
                );
                Err(unanswered.holding())
            }
        }
    }

    /// What became of transaction `xact`, whose `COMMIT` got no answer:
    /// asked on another connection (from the lookup pool), again while it
    /// is still in progress (its `COMMIT` may yet arrive), all within
    /// [`GateTiming::resolve_wait`].
    async fn commit_outcome(&self, xact: &str) -> Outcome {
        if let Err(error) = self.failpoints.hit(Failpoint::AdmitLookup) {
            tracing::warn!(%error, "cannot ask whether a budget reservation committed");
            return Outcome::Unknown;
        }
        let deadline = tokio::time::Instant::now() + self.timing.resolve_wait;
        let mut conn = match tokio::time::timeout_at(deadline, self.lookups.acquire()).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(error)) => {
                tracing::warn!(%error, "cannot ask whether a budget reservation committed");
                return Outcome::Unknown;
            }
            Err(_) => {
                tracing::warn!("no free connection to ask whether a budget reservation committed");
                return Outcome::Unknown;
            }
        };
        match tokio::time::timeout_at(deadline, settled_status(&mut conn, xact)).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                conn.close_on_drop();
                tracing::warn!(%error, "cannot ask whether a budget reservation committed");
                Outcome::Unknown
            }
            Err(_) => {
                conn.close_on_drop();
                tracing::warn!("asking whether a budget reservation committed timed out");
                Outcome::Unknown
            }
        }
    }

    /// A connection for admission: waits at most [`CONNECTION_WAIT`]
    /// (busy: a 503) or the pool's own timeout, whichever is shorter.
    async fn connection(&self) -> Result<PoolConnection<Postgres>, Failure> {
        match tokio::time::timeout(CONNECTION_WAIT, self.store.pool().acquire()).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(error)) => Err(Failure::from(error)),
            Err(_) => Err(Failure::Busy("no free database connection".into())),
        }
    }

    /// Loose: refuses only a budget already used up. Writes nothing.
    async fn check_loosely(
        &self,
        check: &Check,
        identity: &Identity,
        at: UtcDateTime,
    ) -> Result<Judged, Failure> {
        if check.limits.is_empty() {
            return Ok(Judged::default());
        }
        // As for a reservation, the wait for a connection isn't timed here.
        let mut conn = self.connection().await?;
        let read = check.counters.spent(&mut conn, false);
        let spent = match tokio::time::timeout(self.timeout, read).await {
            Ok(Ok(spent)) => spent,
            Ok(Err(error)) => return Err(Failure::from(error)),
            Err(_) => return Err(Failure::Busy("the budget check timed out".into())),
        };
        let spent = self.with_own_holds(identity, check, at, spent);
        check
            .assess(Enforcement::Loose, Charge::NOTHING, &spent)
            .map_err(Failure::Refused)
    }
}

impl PgBudgetGate {
    /// The budget read from memory ([`Outage::memory_as_of`]): while the
    /// store is up and the resync's copy is fresh, the same spend loose
    /// admission judges by (milestone 5a slice 4); while it is down or
    /// recovering, the outage counters, as admission judges. `None` (up, the
    /// copy stale) sends it to [`Self::read_remaining`].
    fn read_remaining_in_memory(
        &self,
        identity: &Identity,
        at: UtcDateTime,
    ) -> Option<Result<MemoryRead, AdmitError>> {
        let as_of = self.outage.memory_as_of()?;
        let Some(rules) = self.cache.snapshot().rules(identity.org_id).cloned() else {
            tracing::error!("the key's org is missing from the control snapshot");
            return Some(Err(AdmitError::StoreUnavailable));
        };
        let check = check_for(&rules, identity, at);
        let spent = self.with_own_holds(identity, &check, at, self.outage.spent(&check.counters));
        Some(Ok(MemoryRead {
            view: check.view(Enforcement::Loose, Charge::NOTHING, &spent),
            as_of,
        }))
    }

    /// What `identity` has left of its own and team budgets at `at`, from
    /// Postgres, as admission judges (from memory if the store went down
    /// since [`Self::read_remaining_in_memory`] looked). Holds and writes
    /// nothing. Never the org's (see [`BudgetView`]).
    async fn read_remaining(
        &self,
        identity: &Identity,
        at: UtcDateTime,
    ) -> Result<BudgetView, AdmitError> {
        let Some(rules) = self.cache.snapshot().rules(identity.org_id).cloned() else {
            tracing::error!("the key's org is missing from the control snapshot");
            return Err(AdmitError::StoreUnavailable);
        };
        let check = check_for(&rules, identity, at);
        if check
            .limits
            .iter()
            .all(|(limit, _)| limit.scope == BudgetScope::Org)
        {
            // Nothing the caller may see: no need to ask the database.
            return Ok(BudgetView::default());
        }
        if self.outage.health() != Health::Up {
            let spent = self.outage.spent(&check.counters);
            let spent = self.with_own_holds(identity, &check, at, spent);
            return Ok(check.view(Enforcement::Loose, Charge::NOTHING, &spent));
        }
        let spent = match self.read_spent(&check).await {
            Ok(spent) => spent,
            // As admission does: a lost connection marks the store down,
            // and memory answers from then on.
            Err(Failure::Down(why)) => {
                self.outage.mark_down(&why);
                self.outage.spent(&check.counters)
            }
            // Busy: a 503 for this read, but no probe: a client looping on
            // this endpoint must not keep the writer probing the store.
            Err(Failure::Busy(why)) => return Err(unavailable(&why)),
            Err(failure) => return Err(read_failed(failure)),
        };
        let spent = self.with_own_holds(identity, &check, at, spent);
        Ok(check.view(Enforcement::Loose, Charge::NOTHING, &spent))
    }

    /// What [`Self::decide`] would decide now, holding, writing and
    /// counting nothing ([`BudgetGate::preview`]): judged by the spend
    /// loose admission reads (the resync's copy while it is fresh, memory
    /// while the store is down or recovering, else one unlocked read of
    /// Postgres under a permit from `database_reads`), plus this gateway's
    /// unsettled far-zone holds, as the headers count them. A strict
    /// request is judged by that same spend, not the locked counters, the
    /// other gateways' live claims or the far zone its admission would use:
    /// the answer is advisory.
    async fn preview_request(
        &self,
        request: AdmitRequest<'_>,
        database_reads: &Semaphore,
    ) -> Result<Preview, AdmitError> {
        // Nothing is refused, so nothing is counted as a refusal.
        let planned = plan(&self.cache, self.default_tool_uses, &request, |_| {})?;
        let spent = match self.outage.health() {
            Health::Down => return self.preview_during_outage(&request, planned),
            Health::Up if !self.outage.resync_fresh() && !planned.check.limits.is_empty() => {
                let Ok(_permit) = database_reads.try_acquire() else {
                    return Err(AdmitError::StoreUnavailable);
                };
                match self.read_spent(&planned.check).await {
                    Ok(spent) => spent,
                    // As admission does: a lost connection marks the store
                    // down, and memory answers from then on.
                    Err(Failure::Down(why)) => {
                        self.outage.mark_down(&why);
                        return self.preview_during_outage(&request, planned);
                    }
                    // Busy: a 503, but no probe, as for the budget read.
                    Err(failure) => return Err(read_failed(failure)),
                }
            }
            Health::Up | Health::Recovering => self.outage.spent(&planned.check.counters),
        };
        let spent =
            self.with_own_holds(request.identity, &planned.check, request.started_at, spent);
        Ok(preview_of(planned, &spent))
    }

    /// The store is down: `block` would refuse with a 503, `allow` would
    /// judge by memory, flagged `during_outage`.
    fn preview_during_outage(
        &self,
        request: &AdmitRequest<'_>,
        planned: Planned,
    ) -> Result<Preview, AdmitError> {
        if planned.on_outage == StoreUnavailable::Block {
            return Err(AdmitError::StoreUnavailable);
        }
        let spent = self.with_own_holds(
            request.identity,
            &planned.check,
            request.started_at,
            self.outage.spent(&planned.check.counters),
        );
        let mut preview = preview_of(planned, &spent);
        preview.admission.during_outage = true;
        Ok(preview)
    }

    /// Resolves (and on first sight atomically provisions from the org's
    /// `end_user_plan` template) an end user asserted by a trusted key.
    async fn resolve_end_user_pg(
        &self,
        org_id: uuid::Uuid,
        external_id_hash: [u8; 32],
        at: UtcDateTime,
    ) -> Result<Option<AssertedEndUser>, AdmitError> {
        let plan_limits = self
            .cache
            .snapshot()
            .rules(org_id)
            .map(|r| r.end_user_plan_limits(at))
            .unwrap_or_default();

        // One transaction: a concurrent first sight of the same end user
        // waits on the unique index until this one commits, then finds the
        // row with its plan budgets already written, so a burst creates one
        // end user and one budget per plan period, and no request is judged
        // before its budgets exist.
        let fut = async {
            let mut conn = self.connection().await?;
            let mut tx = sqlx::Connection::begin(&mut *conn)
                .await
                .map_err(Failure::from)?;
            let created: Option<uuid::Uuid> = sqlx::query_scalar(
                "INSERT INTO end_users (org_id, external_id_hash, asserted)
                 VALUES ($1, $2, true)
                 ON CONFLICT (org_id, external_id_hash) DO NOTHING
                 RETURNING id",
            )
            .bind(org_id)
            .bind(&external_id_hash[..])
            .fetch_optional(&mut *tx)
            .await
            .map_err(Failure::from)?;
            // In force from the request's own start, on the gateway's clock,
            // which admission judges by: Postgres's clock may run ahead.
            let in_force_from = time::OffsetDateTime::from(at);
            let eu_id = if let Some(eu_id) = created {
                for limit in &plan_limits {
                    insert_end_user_budget(&mut tx, org_id, eu_id, limit, in_force_from).await?;
                }
                eu_id
            } else {
                sqlx::query_scalar(
                    "SELECT id FROM end_users WHERE org_id = $1 AND external_id_hash = $2",
                )
                .bind(org_id)
                .bind(&external_id_hash[..])
                .fetch_one(&mut *tx)
                .await
                .map_err(Failure::from)?
            };
            tx.commit().await.map_err(Failure::from)?;
            Ok::<uuid::Uuid, Failure>(eu_id)
        };

        let eu_id = match tokio::time::timeout(self.timeout, fut).await {
            Ok(Ok(id)) => id,
            Ok(Err(failure)) => return Err(read_failed(failure)),
            Err(_) => {
                return Err(unavailable(&"resolving end user timed out"));
            }
        };

        Ok(Some(AssertedEndUser {
            id: eu_id,
            hash_hex: hex::encode(external_id_hash),
        }))
    }

    /// Loads active materialized budgets for `end_user_id` at `at` from
    /// Postgres so first-sight budgets take effect immediately on request #1.
    async fn load_end_user_limits(
        &self,
        org_id: uuid::Uuid,
        end_user_id: uuid::Uuid,
        at: UtcDateTime,
    ) -> Result<Vec<Limit>, AdmitError> {
        let snap_limits = self
            .cache
            .snapshot()
            .rules(org_id)
            .map(|r| r.end_user_limits(end_user_id, at))
            .unwrap_or_default();
        if !snap_limits.is_empty() {
            return Ok(snap_limits);
        }

        let fut = async {
            let mut conn = self.connection().await?;
            let rows: Vec<(String, Option<i64>, Option<i64>, bool, time::OffsetDateTime)> =
                sqlx::query_as(
                    "SELECT period, limit_micros, limit_tokens, enabled, effective_from
                     FROM budgets
                     WHERE org_id = $1 AND scope = 'end_user' AND end_user_id = $2",
                )
                .bind(org_id)
                .bind(end_user_id)
                .fetch_all(&mut *conn)
                .await
                .map_err(Failure::from)?;
            Ok::<_, Failure>(rows)
        };

        let rows = match tokio::time::timeout(self.timeout, fut).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(failure)) => return Err(read_failed(failure)),
            Err(_) => return Err(unavailable(&"loading end-user budgets timed out")),
        };

        let mut limits = Vec::new();
        for period in crate::period::Period::ALL {
            let latest = rows
                .iter()
                .filter(|(p, _, _, _, eff)| p == period.as_str() && eff.to_utc() <= at)
                .max_by_key(|(_, _, _, _, eff)| *eff);
            if let Some((_, micros, tokens, true, _)) = latest {
                limits.push(Limit {
                    scope: BudgetScope::EndUser,
                    period,
                    micros: micros.map(crate::money::Micros::new),
                    tokens: tokens.and_then(|t| u64::try_from(t).ok()),
                });
            }
        }
        Ok(limits)
    }

    /// One unlocked read of the twelve counters, under the gate's timeouts.
    async fn read_spent(&self, check: &Check) -> Result<SpentBy, Failure> {
        let mut conn = self.connection().await?;
        let read = check.counters.spent(&mut conn, false);
        match tokio::time::timeout(self.timeout, read).await {
            Ok(Ok(spent)) => Ok(spent),
            Ok(Err(error)) => Err(Failure::from(error)),
            Err(_) => Err(Failure::Busy("the budget read timed out".into())),
        }
    }
}

/// Everything admission decides before it asks for the spend: the limits
/// and policies in force, the estimate, and what to hold. Shared by every
/// gate that judges with [`Check`] (Postgres's and memory's), so they refuse
/// the same requests the same way. `refused` counts an org missing from the
/// snapshot; the other refusals are counted by the caller
/// ([`refusal_reason`]).
pub(super) fn plan(
    cache: &ControlCache,
    default_tool_uses: u64,
    request: &AdmitRequest<'_>,
    refused: impl Fn(Refusal),
) -> Result<Planned, AdmitError> {
    plan_with_end_user(cache, default_tool_uses, request, None, &[], refused)
}

pub(super) fn plan_with_end_user(
    cache: &ControlCache,
    default_tool_uses: u64,
    request: &AdmitRequest<'_>,
    end_user: Option<&AssertedEndUser>,
    extra_end_user_limits: &[Limit],
    refused: impl Fn(Refusal),
) -> Result<Planned, AdmitError> {
    let identity = request.identity;
    let at = request.started_at;
    // Every live org has an entry, loaded with the keys; a key whose org
    // is missing means the snapshot is inconsistent. Never admit blind.
    let Some(rules) = cache.snapshot().rules(identity.org_id).cloned() else {
        tracing::error!("the key's org is missing from the control snapshot");
        refused(Refusal::OrgMissing);
        return Err(AdmitError::StoreUnavailable);
    };
    let team_policies = rules.policies(identity.team_id, at);
    // No book means no price: refuse, never admit at $0. Counted in
    // `admit`, as its own reason.
    let Some(prices) = rules.prices.get(request.provider) else {
        tracing::warn!(
            provider = request.provider,
            "no price book for the request's provider"
        );
        return Err(AdmitError::NoPriceBook);
    };
    let costed = request
        .cost(prices, default_tool_uses)
        .map_err(|unpriced| {
            tracing::warn!(
                reason = unpriced.as_str(),
                "cannot price a request's estimate"
            );
            AdmitError::Unpriceable
        })?;
    // An alias's later targets (5a slice 5, part 3b): each priced by its
    // own provider's book, the same refusals as the first's, and the hold
    // the dearest of them all, so whichever target answers is covered.
    let alternates = request.cost_alternates(
        |provider| rules.prices.get(provider).map(|book| &**book),
        default_tool_uses,
    )?;
    let unlisted = std::iter::once(&costed)
        .chain(&alternates)
        .any(|costed| !costed.model_listed);
    if unlisted && team_policies.on_unknown_model == UnknownModel::Block {
        return Err(AdmitError::ModelNotPriced);
    }
    let dearest = alternates
        .iter()
        .map(Dearest::of)
        .fold(Dearest::of(&costed), Dearest::max);
    // Each later target's book goes on the ticket (part 3c), so whichever
    // target answers settles by its own provider's prices.
    let fallbacks = request
        .alternates
        .iter()
        .zip(&alternates)
        .map(|(alternate, costed)| {
            let book = rules.prices.get(&alternate.provider)?;
            Some(Fallback::of(costed, Arc::clone(book)))
        })
        // Every book was found by `cost_alternates`; one missing now would
        // shift the targets' order, so refuse rather than misprice.
        .collect::<Option<Vec<_>>>()
        .ok_or(AdmitError::NoPriceBook)?;
    let enforcement = team_policies.enforcement;
    let charge = match enforcement {
        Enforcement::Strict => Charge {
            micros: dearest.micros,
            tokens: dearest.tokens,
        },
        Enforcement::Loose => Charge::NOTHING,
    };
    Ok(Planned {
        check: check_for_with_end_user(
            &rules,
            identity,
            at,
            end_user.map(|eu| eu.id),
            extra_end_user_limits,
        ),
        admission: Admission {
            enforcement,
            started_at: at,
            estimate: costed.estimate,
            estimated_cost: costed.estimated_cost(),
            held: charge.micros,
            held_tokens: charge.tokens,
            model_listed: costed.model_listed,
            unpriced: costed.unpriced,
            prices: Arc::clone(prices),
            over_limit: false,
            during_outage: false,
            far_zone: false,
            view: BudgetView::default(),
            fallbacks,
            end_user: end_user.cloned(),
        },
        charge,
        on_outage: team_policies.on_store_unavailable,
    })
}

/// The metric reason for a refusal the gate decided itself; `None` for an
/// unavailable store, which is counted where it happens, with its cause.
pub(super) fn refusal_reason(error: AdmitError) -> Option<Refusal> {
    match error {
        AdmitError::Exhausted { .. } => Some(Refusal::Exhausted),
        AdmitError::ModelNotPriced => Some(Refusal::ModelNotPriced),
        AdmitError::NoPriceBook => Some(Refusal::NoPriceBook),
        AdmitError::Unpriceable => Some(Refusal::Unpriceable),
        AdmitError::StoreUnavailable => None,
    }
}

/// What admission checks `identity` against at `at`: every limit in force,
/// each with whether its policy is `alert`. The org cap follows the org's
/// policies; team and developer budgets the team's (which only tighten).
pub(super) fn check_for(rules: &OrgRules, identity: &Identity, at: UtcDateTime) -> Check {
    check_for_with_end_user(rules, identity, at, None, &[])
}

pub(super) fn check_for_with_end_user(
    rules: &OrgRules,
    identity: &Identity,
    at: UtcDateTime,
    end_user_id: Option<uuid::Uuid>,
    extra_end_user_limits: &[Limit],
) -> Check {
    let team_policies = rules.policies(identity.team_id, at);
    let org_policies = rules.org_policies(at);
    let alerts = |scope| {
        let policies = if scope == BudgetScope::Org {
            org_policies
        } else {
            team_policies
        };
        policies.on_budget_exhausted == BudgetExhausted::Alert
    };
    let mut limits: Vec<(Limit, bool)> = rules
        .limits(identity, at)
        .into_iter()
        .map(|limit| (limit, alerts(limit.scope)))
        .collect();
    if let Some(eu_id) = end_user_id {
        let eu_limits = if extra_end_user_limits.is_empty() {
            rules.end_user_limits(eu_id, at)
        } else {
            extra_end_user_limits.to_vec()
        };
        limits.extend(
            eu_limits
                .into_iter()
                .map(|limit| (limit, alerts(limit.scope))),
        );
    }
    Check {
        counters: Counters::with_end_user(identity, end_user_id, PeriodStarts::at(at)),
        limits,
    }
}

/// A failed budget read is a retryable 503, whatever the cause.
/// One `end_user` budget copied from the org's plan at first sight, in
/// force from `in_force_from`.
async fn insert_end_user_budget(
    conn: &mut sqlx::PgConnection,
    org_id: uuid::Uuid,
    end_user_id: uuid::Uuid,
    limit: &Limit,
    in_force_from: time::OffsetDateTime,
) -> Result<(), Failure> {
    let limit_tokens = limit.tokens.map(|t| i64::try_from(t).unwrap_or(i64::MAX));
    sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, end_user_id, period, limit_micros, limit_tokens,
              enabled, effective_from, created_by)
         VALUES ($1, 'end_user', $2, $3, $4, $5, true, $6, 'end_user_plan')
         ON CONFLICT DO NOTHING",
    )
    .bind(org_id)
    .bind(end_user_id)
    .bind(limit.period.as_str())
    .bind(limit.micros.map(crate::money::Micros::get))
    .bind(limit_tokens)
    .bind(in_force_from)
    .execute(conn)
    .await
    .map_err(Failure::from)?;
    Ok(())
}

fn read_failed(failure: Failure) -> AdmitError {
    match failure {
        Failure::Refused(error) => error,
        Failure::Down(why)
        | Failure::DownHolding(why)
        | Failure::Busy(why)
        | Failure::Broken(why) => unavailable(&why),
    }
}

/// A planned request judged against `spent`, holding nothing: what
/// admission would answer ([`BudgetGate::preview`]). Shared by every gate
/// that judges with [`Check`].
pub(super) fn preview_of(planned: Planned, spent: &SpentBy) -> Preview {
    let Planned {
        check,
        admission,
        charge,
        on_outage: _,
    } = planned;
    match check.assess(admission.enforcement, charge, spent) {
        Ok(Judged { over_limit, view }) => Preview::admitted(Admission {
            over_limit,
            view,
            ..admission
        }),
        Err(error) => Preview::refused(admission, error),
    }
}

/// What [`plan`] decided.
pub(super) struct Planned {
    pub(super) check: Check,
    pub(super) admission: Admission,
    pub(super) charge: Charge,
    pub(super) on_outage: StoreUnavailable,
}

impl BudgetGate for PgBudgetGate {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        self.admit_with_end_user(request, None)
    }

    fn resolve_end_user<'a>(
        &'a self,
        org_id: uuid::Uuid,
        external_id_hash: [u8; 32],
        at: UtcDateTime,
    ) -> BoxFuture<'a, Result<Option<AssertedEndUser>, AdmitError>> {
        Box::pin(self.resolve_end_user_pg(org_id, external_id_hash, at))
    }

    fn admit_with_end_user<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        end_user: Option<&'a AssertedEndUser>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        Box::pin(async move {
            // Room for this request's settlement, kept from the start: no
            // room is a retryable 503 now, never a settlement lost later.
            let Some(slot) = self.outage.reserve_settlement() else {
                self.outage.refused(Refusal::Backlog);
                return Err(AdmitError::StoreUnavailable);
            };
            let decided = self.decide(request, end_user).await;
            match &decided {
                Ok(_) => slot.keep(),
                // The store's own refusals are counted where they happen,
                // with their reason.
                Err(error) => {
                    if let Some(reason) = refusal_reason(*error) {
                        self.outage.refused(reason);
                    }
                }
            }
            decided
        })
    }

    fn remaining<'a>(
        &'a self,
        identity: &'a Identity,
        at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        Box::pin(self.read_remaining(identity, at))
    }

    fn preview<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        database_reads: &'a Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>> {
        Box::pin(self.preview_request(request, database_reads))
    }

    /// Planned from the snapshot as admission plans, judged against no
    /// spend: no store read, no refusal counted.
    fn price(
        &self,
        request: &AdmitRequest<'_>,
    ) -> Result<Option<crate::money::Micros>, AdmitError> {
        plan(&self.cache, self.default_tool_uses, request, |_| {})
            .map(|planned| planned.admission.priced_estimate())
    }

    fn remaining_in_memory(
        &self,
        identity: &Identity,
        at: UtcDateTime,
    ) -> Option<Result<MemoryRead, AdmitError>> {
        self.read_remaining_in_memory(identity, at)
    }
}

/// How a prepared reservation turned out.
enum Prepared {
    /// Counters updated and the reserve written, in transaction `xact` (its
    /// ID, as text); commit it.
    Held { judged: Judged, xact: String },
    /// The request ID was already reserved: a replay. Roll back.
    AlreadyHeld,
}

/// What became of a reservation whose `COMMIT` got no answer.
enum Outcome {
    Committed,
    RolledBack,
    /// Postgres couldn't be asked, or didn't say in time.
    Unknown,
}

/// Transaction `xact`'s outcome, asked again while it is in progress.
async fn settled_status(conn: &mut PgConnection, xact: &str) -> Result<Outcome, sqlx::Error> {
    loop {
        // Committed only once a new snapshot sees it: Postgres marks a
        // commit in its log before it ends the transaction for other
        // sessions (with synchronous replication, the standby's wait sits
        // between the two), and a resync read in that gap would miss it.
        let (status, visible): (Option<String>, bool) = sqlx::query_as(
            "SELECT pg_xact_status($1::xid8),
                    pg_visible_in_snapshot($1::xid8, pg_current_snapshot())",
        )
        .bind(xact)
        .fetch_one(&mut *conn)
        .await?;
        match status.as_deref() {
            Some("committed") if visible => return Ok(Outcome::Committed),
            Some("committed") => tokio::time::sleep(RESOLVE_POLL).await,
            Some("aborted") => return Ok(Outcome::RolledBack),
            Some("in progress") => tokio::time::sleep(RESOLVE_POLL).await,
            // None: too old for Postgres to remember, which a transaction
            // seconds old never is.
            _ => return Ok(Outcome::Unknown),
        }
    }
}

/// Whether a failed `COMMIT` is known to have rolled back: Postgres
/// answered it with an error about the transaction, not the connection.
/// Anything else (a lost connection, no answer) leaves the outcome unknown.
fn rolled_back(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(_)) && fault(error) != Fault::Down
}

/// Why admission through Postgres didn't succeed.
enum Failure {
    /// A budget refused the request.
    Refused(AdmitError),
    /// The connection failed: the store is down.
    Down(String),
    /// The connection failed after a reservation's `COMMIT` was sent, and
    /// whether it committed is unknown: the store is down, and memory
    /// already counts the hold.
    DownHolding(String),
    /// Too slow, or no free connection: a 503, and a probe.
    Busy(String),
    /// Any other database error: this request gets a 503.
    Broken(String),
}

impl Failure {
    /// This failure, for a reservation whose hold memory keeps counting.
    fn holding(self) -> Self {
        match self {
            Self::Down(why) => Self::DownHolding(why),
            other => other,
        }
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        match fault(&error) {
            Fault::Down => Self::Down(error.to_string()),
            Fault::Busy => Self::Busy(error.to_string()),
            Fault::Other => Self::Broken(error.to_string()),
        }
    }
}

/// Everything in the reservation transaction but the commit.
async fn prepare_reservation(
    tx: &mut Transaction<'_, Postgres>,
    request: &AdmitRequest<'_>,
    admission: &Admission,
    check: &Check,
    in_memory: Option<(&Outage, &[HeldOn])>,
    far: Option<&TwoZone>,
    failpoints: &Failpoints,
) -> Result<Prepared, Failure> {
    let charge = Charge {
        micros: admission.held,
        tokens: admission.held_tokens,
    };
    failpoints.hit(Failpoint::AdmitLock)?;
    let locked = check.counters.lock(tx).await?;
    // Strict's near zone: every live budget claim counts beside the
    // counters, so what gateways may admit from memory within their claims
    // and what is admitted here never pass a cap together (ADR 0007).
    failpoints.hit(Failpoint::AdmitClaims)?;
    let claims = check
        .counters
        .live_claims(tx, far.and_then(TwoZone::gateway))
        .await?;
    // This gateway's own claim counts as at least its unsettled far-zone
    // holds, which no counter counts until they settle: after its heartbeat
    // lapsed (an outage that outlasted it) the claim no longer counts, and
    // until the next resync claims again the holds would count nowhere.
    // Read after the claims, so a hold admitted meanwhile counts too.
    let claims = match far {
        Some(two_zone) => claims.with_own_holds(two_zone.own_holds(
            request.identity,
            &check.limits,
            request.started_at,
        )),
        None => claims,
    };
    if let Some(limit) = check.unbounded_by(&claims) {
        tracing::warn!(
            scope = limit.scope.as_str(),
            period = limit.period.as_str(),
            "a live budget claim predates this budget's cap; refusing until it is renewed"
        );
        return Err(Failure::Broken(
            "a live budget claim is unbounded in a capped measure".into(),
        ));
    }
    let spent = match in_memory {
        Some((outage, own)) => outage.spent(&check.counters).with_held(own.iter().copied()),
        None => locked,
    };
    // Claims judge the request but never show in its headers: a claim is
    // room a gateway may spend, not spend (docs/usage-accounting.md).
    let over_limit = check
        .judge(Enforcement::Strict, charge, &spent.with_claims(&claims))
        .map_err(Failure::Refused)?;
    let mut view = check.view(Enforcement::Strict, charge, &spent);
    // The over-limit header judges as the decision did, counting claims,
    // but like the rest of the view never shows the org's limits.
    view.over_limit = check
        .view(Enforcement::Strict, charge, &spent.with_claims(&claims))
        .over_limit;
    let judged = Judged { over_limit, view };
    let flags: &[&str] = if judged.over_limit {
        &[OVER_LIMIT_FLAG]
    } else {
        &[]
    };
    let reserve = Reserve {
        request_id: request.request_id.as_str(),
        identity: request.identity,
        model: request.facts.model_label(),
        admission,
        flags,
    };
    failpoints.hit(Failpoint::AdmitReserve)?;
    let Some(xact) = hold_and_reserve(tx, &check.counters, &reserve).await? else {
        // Request IDs are generated by the gateway, so this needs a bug.
        tracing::warn!("request was already reserved; not holding it twice");
        return Ok(Prepared::AlreadyHeld);
    };
    Ok(Prepared::Held { judged, xact })
}

/// A strict `reserve` entry and what it holds.
struct Reserve<'a> {
    request_id: &'a str,
    identity: &'a Identity,
    model: Option<&'a str>,
    admission: &'a Admission,
    flags: &'a [&'a str],
}

/// Adds the hold to the twelve counters (which the caller has locked) and
/// writes the `reserve` entry, in one statement. Returns the transaction's
/// ID (as text) if the entry was written; `None` on a replay, and the
/// caller must roll the update back.
async fn hold_and_reserve(
    tx: &mut Transaction<'_, Postgres>,
    counters: &Counters,
    reserve: &Reserve<'_>,
) -> Result<Option<String>, sqlx::Error> {
    let identity = reserve.identity;
    let admission = reserve.admission;
    let charge = Charge {
        micros: admission.held,
        tokens: admission.held_tokens,
    };
    let (kinds, ids, periods, starts) = counters.keys();
    sqlx::query_scalar(
        "WITH held AS (
             UPDATE spend_counters
             SET spent_micros = spent_micros + $5, spent_tokens = spent_tokens + $6
             WHERE (subject_kind, subject_id, period, period_start) IN
                   (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))
         )
         INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             flags, provider, enforcement)
         VALUES ($7, 'reserve', $8, $9, $10, $11, $12, $5, $6, $13, $14, $15, $16, 'strict')
         ON CONFLICT (request_id, kind) DO NOTHING
         RETURNING pg_current_xact_id()::text",
    )
    .bind(kinds)
    .bind(ids)
    .bind(periods)
    .bind(starts)
    .bind(charge.micros.get())
    .bind(charge.tokens_stored())
    .bind(reserve.request_id)
    .bind(admission.started_at.to_offset(UtcOffset::UTC))
    .bind(identity.org_id)
    .bind(identity.team_id)
    .bind(identity.membership_id)
    .bind(identity.key_id)
    .bind(reserve.model)
    .bind(admission.prices.catalog().version())
    .bind(reserve.flags)
    .bind(admission.provider())
    .fetch_optional(&mut **tx)
    .await
}

/// Replays a strict hold taken during an outage: its `reserve` entry,
/// flagged `during_outage`, and its hold on the counters, in a transaction
/// opened by `begin` (the writer's, with its timeouts). A hold already
/// written (its reservation committed just as the store went down) adds
/// nothing.
pub(super) async fn write_hold(
    store: &PgStore,
    begin: &str,
    hold: &OutageHold,
    failpoints: &Failpoints,
) -> Result<(), sqlx::Error> {
    let admission = &hold.admission;
    let mut flags = vec![DURING_OUTAGE_FLAG];
    if admission.over_limit {
        flags.push(OVER_LIMIT_FLAG);
    }
    let reserve = Reserve {
        request_id: &hold.request_id,
        identity: &hold.identity,
        model: hold.model.as_deref(),
        admission,
        flags: &flags,
    };
    let counters = Counters::of(&hold.identity, PeriodStarts::at(admission.started_at));
    failpoints.hit(Failpoint::ReplayHoldBegin)?;
    let mut tx = store.pool().begin_with(AssertSqlSafe(begin)).await?;
    failpoints.hit(Failpoint::ReplayHoldLock)?;
    counters.lock(&mut tx).await?;
    failpoints.hit(Failpoint::ReplayHoldReserve)?;
    if hold_and_reserve(&mut tx, &counters, &reserve)
        .await?
        .is_none()
    {
        // Already written (an earlier replay's answer was lost, or the
        // reservation's own commit applied): nothing moves twice.
        tx.rollback().await
    } else {
        ledger::commit(
            tx,
            failpoints,
            Failpoint::ReplayHoldCommitUnsent,
            Failpoint::ReplayHoldCommitAnswerLost,
        )
        .await
    }
}

/// Ends a transaction now rather than when its connection is next used, so
/// its counter locks don't linger. Bounded: on a dead connection, giving up
/// drops the transaction, which Postgres rolls back when the session ends.
async fn rollback(tx: Transaction<'_, Postgres>, timeout: Duration) {
    match tokio::time::timeout(timeout, tx.rollback()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "cannot roll back a budget reservation"),
        Err(_) => tracing::warn!("rolling back a budget reservation timed out"),
    }
}

fn unavailable(error: &dyn std::fmt::Display) -> AdmitError {
    tracing::warn!(%error, "budget store unavailable; refusing the request");
    AdmitError::StoreUnavailable
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
