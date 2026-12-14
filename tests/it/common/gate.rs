//! Budget gates for tests: one that admits everything, and an in-memory one
//! that enforces a single limit under either strategy.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::future::BoxFuture;
use garmr::{
    budget::{
        Admission, AdmitError, AdmitRequest, AllowAll, BudgetGate, BudgetScope, BudgetView,
        DEFAULT_SERVER_TOOL_USES, MemoryRead, Preview, Remaining,
    },
    identity::Identity,
    money::Micros,
    period::Period,
    policy::Enforcement,
    pricing::{Catalog, PriceBook},
};
use time::UtcDateTime;
use tokio::sync::Semaphore;

pub fn prices() -> Arc<PriceBook> {
    Arc::new(PriceBook::new(
        Arc::new(Catalog::built_in().expect("catalog")),
        Vec::new(),
    ))
}

pub fn allow_all() -> Arc<AllowAll> {
    Arc::new(AllowAll::new(prices(), DEFAULT_SERVER_TOOL_USES))
}

/// One daily member budget, kept in memory.
pub struct FakeGate {
    enforcement: Enforcement,
    limit: Micros,
    spent: Mutex<Micros>,
    refusal: Option<AdmitError>,
    calls: AtomicUsize,
    prices: Arc<PriceBook>,
    /// How long each decision takes.
    delay: Duration,
    /// Answers budget reads from memory, as of this, when set.
    memory_as_of: Mutex<Option<UtcDateTime>>,
}

impl FakeGate {
    pub fn new(enforcement: Enforcement, limit: Micros) -> Arc<Self> {
        Arc::new(Self {
            enforcement,
            limit,
            spent: Mutex::new(Micros::ZERO),
            refusal: None,
            calls: AtomicUsize::new(0),
            prices: prices(),
            delay: Duration::ZERO,
            memory_as_of: Mutex::new(None),
        })
    }

    /// Like [`FakeGate::new`], pricing from `prices` (another provider's
    /// book) instead of Anthropic's.
    pub fn priced_by(enforcement: Enforcement, limit: Micros, prices: Arc<PriceBook>) -> Arc<Self> {
        Arc::new(Self {
            prices,
            ..Arc::into_inner(Self::new(enforcement, limit)).expect("fresh")
        })
    }

    /// Like [`FakeGate::new`], taking `delay` to decide.
    pub fn slow(enforcement: Enforcement, limit: Micros, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            delay,
            ..Arc::into_inner(Self::new(enforcement, limit)).expect("fresh")
        })
    }

    /// From now on, answers budget reads from memory as of `as_of`, as the
    /// Postgres gate does while its resync is fresh.
    pub fn answer_from_memory(&self, as_of: UtcDateTime) {
        *self.memory_as_of.lock().unwrap() = Some(as_of);
    }

    /// A gate that refuses every request with `refusal`.
    pub fn refusing(refusal: AdmitError) -> Arc<Self> {
        Arc::new(Self {
            refusal: Some(refusal),
            ..Arc::into_inner(Self::new(Enforcement::Strict, Micros::ZERO)).expect("fresh")
        })
    }

    /// Sets what has been spent so far.
    pub fn set_spent(&self, spent: Micros) {
        *self.spent.lock().unwrap() = spent;
    }

    pub fn spent(&self) -> Micros {
        *self.spent.lock().unwrap()
    }

    /// How many times `admit` was called.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The one budget, as the real gate reports it, after `spent`.
    fn view(&self, spent: Micros) -> BudgetView {
        let left = self.limit.checked_sub(spent).unwrap_or(Micros::ZERO);
        BudgetView {
            budgets: vec![Remaining {
                scope: BudgetScope::Developer,
                period: Period::Daily,
                limit_micros: Some(self.limit),
                remaining_micros: Some(left.max(Micros::ZERO)),
                limit_tokens: None,
                remaining_tokens: None,
            }],
            over_limit: false,
        }
    }

    /// Admits `request`, holding its estimate under strict when `hold`
    /// (a preview holds nothing). `calls` counts admissions only.
    fn decide(&self, request: &AdmitRequest<'_>, hold: bool) -> Result<Admission, AdmitError> {
        if hold {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(refusal) = self.refusal {
            return Err(refusal);
        }
        if request.provider != self.prices.catalog().provider() {
            return Err(AdmitError::NoPriceBook);
        }
        let costed = request
            .cost(&self.prices, DEFAULT_SERVER_TOOL_USES)
            .map_err(|_| AdmitError::Unpriceable)?;
        let exhausted = AdmitError::Exhausted {
            scope: BudgetScope::Developer,
            period: Period::Daily,
        };
        let mut spent = self.spent.lock().unwrap();
        let held_tokens = match self.enforcement {
            Enforcement::Strict => costed.estimate.input_tokens + costed.estimate.output_tokens,
            Enforcement::Loose => 0,
        };
        let (held, counted) = match self.enforcement {
            Enforcement::Strict => {
                let after = spent.checked_add(costed.amount).ok_or(exhausted)?;
                if after > self.limit {
                    return Err(exhausted);
                }
                if hold {
                    *spent = after;
                }
                (costed.amount, after)
            }
            Enforcement::Loose => {
                if *spent >= self.limit {
                    return Err(exhausted);
                }
                (Micros::ZERO, *spent)
            }
        };
        // What is left once this request's hold is counted.
        let view = self.view(counted);
        Ok(Admission {
            enforcement: self.enforcement,
            started_at: request.started_at,
            estimate: costed.estimate,
            estimated_cost: costed.estimated_cost(),
            held,
            held_tokens,
            #[cfg(feature = "mcp")]
            held_tool_calls: 0,
            model_listed: costed.model_listed,
            unpriced: costed.unpriced,
            over_limit: false,
            during_outage: false,
            far_zone: false,
            view,
            prices: Some(Arc::clone(&self.prices)),
            #[cfg(feature = "mcp")]
            tool_call: None,
            // One book and one limit: alias targets aren't priced here.
            fallbacks: Vec::new(),
        })
    }
}

impl BudgetGate for FakeGate {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            self.decide(&request, true)
        })
    }

    /// As `admit`, holding nothing. A test double: a refusal comes back as
    /// an error, not as a refused preview with its estimate (the real
    /// gates' previews are tested in `estimate`).
    fn preview<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        _database_reads: &'a Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>> {
        Box::pin(async move { self.decide(&request, false).map(Preview::admitted) })
    }

    /// As `preview`'s ticket: a test double, so a refusing fake refuses here
    /// too (the real gates judge no budget; `store::memory`'s tests).
    fn price(&self, request: &AdmitRequest<'_>) -> Result<Option<Micros>, AdmitError> {
        self.decide(request, false)
            .map(|admission| admission.priced_estimate())
    }

    fn remaining<'a>(
        &'a self,
        _identity: &'a Identity,
        _at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            Ok(self.view(self.spent()))
        })
    }

    fn remaining_in_memory(
        &self,
        _identity: &Identity,
        _at: UtcDateTime,
    ) -> Option<Result<MemoryRead, AdmitError>> {
        let as_of = *self.memory_as_of.lock().unwrap();
        as_of.map(|as_of| {
            Ok(MemoryRead {
                view: self.view(self.spent()),
                as_of,
            })
        })
    }
}
