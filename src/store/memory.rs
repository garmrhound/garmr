//! Ephemeral mode's budget store: the spend counters live in memory only,
//! and are lost on restart.
//!
//! [`MemoryBudgetGate`] admits exactly as [`super::PgBudgetGate`] does,
//! from the same plan ([`super::gate::plan`]: the limits and policies in
//! force, the estimate, what to hold) and the same rule ([`Check`]), only
//! against [`SpendCounters`] instead of Postgres's counters. Strict (the
//! default) holds the estimate at admission; loose holds nothing and
//! refuses only a budget already used up. There is no store to lose, so
//! `on_store_unavailable` never applies.
//!
//! [`MemorySink`] is the completed event's money consumer in ephemeral mode
//! (`record::outbox`; the outbox's log consumer writes the usage line): it
//! settles each request into the same counters by
//! `final − held` (strict) or `final` (loose), as the ledger writer moves
//! Postgres's. One instance owns the counters, so they are exact.

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use futures_util::future::BoxFuture;
use time::UtcDateTime;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::{
    check::{Charge, Judged},
    gate::{Planned, check_for, plan, plan_with_end_user, preview_of, refusal_reason},
    ledger::Pending,
    spend::SpendCounters,
};
use crate::{
    budget::{
        Admission, AdmitError, AdmitRequest, BudgetGate, BudgetView, MemoryRead, Preview,
        rules::Limit, settle::budget_spend,
    },
    control::ControlCache,
    identity::{AssertedEndUser, Identity},
    metrics::{Metrics, Refusal},
    policy::Enforcement,
    record::{
        UsageRecord, UsageSink,
        outbox::{Completed, Consumer, RequestKind},
    },
};

/// The counters a [`MemoryBudgetGate`] and its [`MemorySink`] share.
type Shared = Arc<Mutex<SpendCounters>>;

type EndUserMap = HashMap<(Uuid, [u8; 32]), (Uuid, Vec<Limit>)>;

/// A gate and the sink that settles its requests, over one set of
/// counters that start at zero.
#[must_use]
pub fn memory_store(
    cache: Arc<ControlCache>,
    default_tool_uses: u64,
) -> (MemoryBudgetGate, MemorySink) {
    let spend: Shared = Arc::default();
    (
        MemoryBudgetGate {
            cache,
            default_tool_uses,
            spend: Arc::clone(&spend),
            end_users: Mutex::new(HashMap::new()),
            metrics: OnceLock::new(),
        },
        MemorySink { spend },
    )
}

/// Admits requests against the budgets in the control snapshot, with the
/// spend kept in memory.
pub struct MemoryBudgetGate {
    cache: Arc<ControlCache>,
    default_tool_uses: u64,
    spend: Shared,
    /// First-sight provisioned end users: `(org_id, hash) -> (end_user_id, limits)`.
    end_users: Mutex<EndUserMap>,
    /// Where refusals are counted, once `main` attaches it.
    metrics: OnceLock<Arc<Metrics>>,
}

impl MemoryBudgetGate {
    /// Counts refusals in `metrics` from now on. Called once.
    pub fn attach_metrics(&self, metrics: Arc<Metrics>) {
        if self.metrics.set(metrics).is_err() {
            tracing::error!("metrics were attached to the memory gate twice; keeping the first");
        }
    }

    fn refused(&self, reason: Refusal) {
        if let Some(metrics) = self.metrics.get() {
            metrics.refused(reason);
        }
    }

    fn decide(
        &self,
        request: &AdmitRequest<'_>,
        end_user: Option<&AssertedEndUser>,
    ) -> Result<Admission, AdmitError> {
        let eu_limits = end_user
            .and_then(|eu| {
                let map = self
                    .end_users
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                map.values()
                    .find(|(id, _)| *id == eu.id)
                    .map(|(_, limits)| limits.clone())
            })
            .unwrap_or_default();
        let Planned {
            check,
            admission,
            charge,
            on_outage: _,
        } = plan_with_end_user(
            &self.cache,
            self.default_tool_uses,
            request,
            end_user,
            &eu_limits,
            |reason| {
                self.refused(reason);
            },
        )?;
        // Judged and held under one lock, so requests sharing a counter
        // see each other's holds.
        let mut spend = lock(&self.spend);
        let Judged { over_limit, view } =
            check.assess(admission.enforcement, charge, &spend.spent(&check.counters))?;
        if admission.enforcement == Enforcement::Strict {
            spend.add(&check.counters, charge.micros.get(), charge.tokens_stored());
        }
        drop(spend);
        Ok(Admission {
            over_limit,
            view,
            ..admission
        })
    }

    /// What `identity` has left of its own and team budgets at `at`, as
    /// admission would judge it. Holds nothing.
    fn read_remaining(
        &self,
        identity: &Identity,
        at: UtcDateTime,
    ) -> Result<BudgetView, AdmitError> {
        let Some(rules) = self.cache.snapshot().rules(identity.org_id).cloned() else {
            tracing::error!("the key's org is missing from the control snapshot");
            return Err(AdmitError::StoreUnavailable);
        };
        let check = check_for(&rules, identity, at);
        let spent = lock(&self.spend).spent(&check.counters);
        Ok(check.view(Enforcement::Loose, Charge::NOTHING, &spent))
    }
}

impl BudgetGate for MemoryBudgetGate {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        self.admit_with_end_user(request, None)
    }

    fn resolve_end_user<'a>(
        &'a self,
        org_id: Uuid,
        external_id_hash: [u8; 32],
        at: UtcDateTime,
    ) -> BoxFuture<'a, Result<Option<AssertedEndUser>, AdmitError>> {
        let plan_limits = self
            .cache
            .snapshot()
            .rules(org_id)
            .map(|r| r.end_user_plan_limits(at))
            .unwrap_or_default();
        let mut map = self
            .end_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (id, _) = map
            .entry((org_id, external_id_hash))
            .or_insert_with(|| (Uuid::new_v4(), plan_limits));
        let eu = AssertedEndUser {
            id: *id,
            hash_hex: hex::encode(external_id_hash),
        };
        Box::pin(std::future::ready(Ok(Some(eu))))
    }

    fn admit_with_end_user<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        end_user: Option<&'a AssertedEndUser>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        let decided = self.decide(&request, end_user);
        if let Err(error) = &decided
            && let Some(reason) = refusal_reason(*error)
        {
            self.refused(reason);
        }
        Box::pin(std::future::ready(decided))
    }

    fn remaining<'a>(
        &'a self,
        identity: &'a Identity,
        at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        Box::pin(std::future::ready(self.read_remaining(identity, at)))
    }

    /// Judged by the same counters admission holds against, holding
    /// nothing. Memory is the record: no database permit is taken.
    fn preview<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        _database_reads: &'a Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>> {
        let previewed =
            plan(&self.cache, self.default_tool_uses, &request, |_| {}).map(|planned| {
                let spent = lock(&self.spend).spent(&planned.check.counters);
                preview_of(planned, &spent)
            });
        Box::pin(std::future::ready(previewed))
    }

    /// Planned as admission plans, judged against nothing.
    fn price(
        &self,
        request: &AdmitRequest<'_>,
    ) -> Result<Option<crate::money::Micros>, AdmitError> {
        plan(&self.cache, self.default_tool_uses, request, |_| {})
            .map(|planned| planned.admission.priced_estimate())
    }

    /// Memory is the record in ephemeral mode: always answered here, as of
    /// `at`, and never under the database's concurrency limit.
    fn remaining_in_memory(
        &self,
        identity: &Identity,
        at: UtcDateTime,
    ) -> Option<Result<MemoryRead, AdmitError>> {
        Some(
            self.read_remaining(identity, at)
                .map(|view| MemoryRead { view, as_of: at }),
        )
    }
}

/// Ephemeral mode's money consumer: settles each request into the memory
/// counters. Never blocks or panics: it runs in
/// `Drop` and stream polls.
pub struct MemorySink {
    spend: Shared,
}

/// The completed event's money consumer in ephemeral mode.
impl Consumer for MemorySink {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn consume(&self, event: &Completed) {
        if event.kind() != RequestKind::ModelCall {
            return;
        }
        self.settle(event.record());
    }
}

/// The money consumer alone, with no log line or metrics: for tests that
/// settle records directly. `main` wires it through the outbox.
impl UsageSink for MemorySink {
    fn record(&self, record: UsageRecord) {
        self.settle(&record);
    }
}

impl MemorySink {
    fn settle(&self, record: &UsageRecord) {
        let settled = catch_unwind(AssertUnwindSafe(|| {
            let admission = record.admission.clone()?;
            let settlement = budget_spend(record)?;
            let pending = Pending {
                record: record.clone(),
                admission,
                settlement,
            };
            let (micros, tokens) = pending.delta();
            lock(&self.spend).add(&pending.counters(), micros, tokens);
            Some(())
        }));
        if settled.is_err() {
            tracing::error!(
                request_id = record.request_id.as_str(),
                "settling a request panicked; its strict hold stays at the estimate"
            );
        }
    }
}

/// A poisoned lock still holds whole counters: every change is one
/// addition per counter.
fn lock(spend: &Mutex<SpendCounters>) -> MutexGuard<'_, SpendCounters> {
    spend.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;
