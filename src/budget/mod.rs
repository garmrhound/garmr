//! Budget admission: whether a request may be sent, decided before it is.
//!
//! The proxy parses the request's facts ([`AdmitFacts`]: Anthropic's
//! [`RequestFacts`] or OpenAI Chat's [`ChatFacts`]), then asks the
//! [`BudgetGate`] to admit it. An [`Admission`] is the request's ticket: it
//! rides in the usage recorder into the usage record, so the spend can be
//! settled exactly once when the response ends (Task 10).
//!
//! Garmr only enforces budgets: Anthropic does the billing. "Held" and
//! "spend" here are amounts in Garmr's own ledger.

pub mod estimate;
pub mod headers;
pub mod rules;
pub mod settle;
mod view;

use std::sync::Arc;

use futures_util::future::BoxFuture;
use time::UtcDateTime;
use tokio::sync::Semaphore;

pub use self::view::{BudgetView, Remaining, Tightest};
pub use crate::provider::anthropic::facts::{FactsError, RequestFacts, ToolUses};
use crate::{
    error::GatewayError,
    identity::Identity,
    money::Micros,
    period::Period,
    policy::Enforcement,
    pricing::Unpriced,
    pricing::{Estimate, PriceBook},
    provider::openai::{ChatFacts, RequestedModel},
    request_id::RequestId,
};

/// Server-tool uses assumed for a tool offered without `max_uses`.
pub const DEFAULT_SERVER_TOOL_USES: u64 = 10;

/// What the gate needs to decide.
#[derive(Debug, Clone, Copy)]
pub struct AdmitRequest<'a> {
    pub request_id: &'a RequestId,
    pub identity: &'a Identity,
    /// The slug of the provider the request goes to: it is priced from
    /// that provider's book, and refused if there is none.
    pub provider: &'a str,
    pub facts: &'a AdmitFacts,
    /// The request body's length in bytes, for the input estimate.
    pub body_len: usize,
    /// When the request started: it is priced, and its spend counted, as of
    /// this moment, even if it ends in a later period.
    pub started_at: UtcDateTime,
    /// No provider lists the model: routing sent it to the provider with
    /// `unlisted_models = "forward"` ([`crate::provider::Routed`]). Only
    /// such a request can be admitted unpriced ([`AdmitRequest::cost`]).
    pub forwarded: bool,
    /// The other providers the request may go to, in order: an `[aliases]`
    /// entry's targets after the first (5a slice 5, part 3b), empty for any
    /// other request. Admission holds once, at the dearest of `provider`'s
    /// reservation and each of these, so whichever answers the hold covers
    /// it, and refuses if any of them can't be priced.
    pub alternates: &'a [Alternate],
}

/// Another provider an alias's request may go to if the one before it
/// fails before the first byte, and the request as that provider would get
/// it (its facts aimed at the target's model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternate {
    /// The provider's slug: the request is priced from its book.
    pub provider: String,
    pub facts: AdmitFacts,
}

/// The dearest of a request's reservations, one per provider it may go to:
/// what a strict hold takes, so it covers whichever provider answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dearest {
    pub micros: Micros,
    /// The estimate's input and output tokens, for token budgets.
    pub tokens: u64,
}

impl Dearest {
    /// The reservation of one costed target.
    #[must_use]
    pub fn of(costed: &estimate::Costed) -> Self {
        Self {
            micros: costed.amount,
            tokens: costed
                .estimate
                .input_tokens
                .saturating_add(costed.estimate.output_tokens),
        }
    }

    /// The larger of each: dollars and tokens are held apart, so each is
    /// the most any one target could take (never less than either alone).
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        Self {
            micros: self.micros.max(other.micros),
            tokens: self.tokens.max(other.tokens),
        }
    }
}

impl AdmitRequest<'_> {
    /// Sizes and prices the request with `prices` ([`AdmitFacts::cost`]).
    ///
    /// A forwarded request for a model the book can't price is
    /// [`estimate::Costed::unpriced`]: the token estimate stands (the
    /// catalog's largest limits when uncapped) and so does its reservation
    /// at the book's dearest reachable rates, so a strict hold gates token
    /// and dollar budgets alike; settlement counts $0 unless the response
    /// prices it ([`estimate::Costed::estimated_cost`]), which releases the
    /// dollar hold. Only a hosted (catalog-priced) book gets here: a
    /// config-priced forwarder has a `default_model`, which prices every
    /// name. The org's `on_unpriced_model = "block"` still refuses it, as
    /// `!model_listed`. Any other unlisted model (an unknown Claude model,
    /// or a listed one not yet in force) is reserved the same way and
    /// counts its reservation when its usage is unknown.
    ///
    /// # Errors
    /// As [`AdmitFacts::cost`].
    pub fn cost(
        &self,
        prices: &PriceBook,
        default_tool_uses: u64,
    ) -> Result<estimate::Costed, Unpriced> {
        let costed = self
            .facts
            .cost(prices, self.body_len, self.started_at, default_tool_uses)?;
        Ok(estimate::Costed {
            unpriced: self.forwarded && !costed.model_listed,
            ..costed
        })
    }

    /// Each alternate sized and priced with its own provider's book,
    /// found by `book` (`None`: that provider has none), in order.
    /// An alternate is never forwarded: an alias's targets are models
    /// their providers list.
    ///
    /// # Errors
    /// [`AdmitError::NoPriceBook`] for an alternate whose provider has no
    /// book, [`AdmitError::Unpriceable`] for one its book can't price.
    pub fn cost_alternates<'b>(
        &self,
        book: impl Fn(&str) -> Option<&'b PriceBook>,
        default_tool_uses: u64,
    ) -> Result<Vec<estimate::Costed>, AdmitError> {
        self.alternates
            .iter()
            .map(|alternate| {
                let Some(prices) = book(&alternate.provider) else {
                    tracing::warn!(
                        provider = alternate.provider,
                        "no price book for an alias target's provider"
                    );
                    return Err(AdmitError::NoPriceBook);
                };
                alternate
                    .facts
                    .cost(prices, self.body_len, self.started_at, default_tool_uses)
                    .map_err(|unpriced| {
                        tracing::warn!(
                            reason = unpriced.as_str(),
                            "cannot price an alias target's estimate"
                        );
                        AdmitError::Unpriceable
                    })
            })
            .collect()
    }
}

/// Facts for a counted MCP `tools/call` (milestone 17, slice 3).
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallFacts {
    /// The tool name as a bounded, sanitised label (`model_name::label`),
    /// for `ledger_entries.requested_model` and logs; never arguments.
    pub tool: String,
    /// The operator's configured price for this tool (or server), if any.
    /// `None` means unpriced: counts 1 call and $0, flagged `unpriced`.
    pub price: Option<Micros>,
}

/// What an MCP `tools/call` ticket carries in place of a model [`PriceBook`]:
/// a tool server never enters the provider registry (ADR 0009 section 5).
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallTicket {
    /// The declared MCP server slug (stored in `ledger_entries.provider`).
    pub server: String,
    /// The operator's configured per-call price, or `None` if unpriced.
    pub price: Option<Micros>,
}

/// A request's facts, in the wire format it arrived in. Admission sizes
/// and prices it from these; nothing else about the format reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitFacts {
    /// `POST /v1/messages`.
    Messages(RequestFacts),
    /// `POST /v1/chat/completions`.
    Chat(ChatFacts),
    /// `POST /mcp/<server>` `tools/call` (milestone 17, slice 3).
    #[cfg(feature = "mcp")]
    ToolCall(ToolCallFacts),
}

impl AdmitFacts {
    /// The requested model as a label, for the ledger and logs only.
    #[must_use]
    pub fn model_label(&self) -> Option<&str> {
        match self {
            Self::Messages(facts) => facts.model.as_deref(),
            Self::Chat(facts) => facts.model().map(RequestedModel::label),
            #[cfg(feature = "mcp")]
            Self::ToolCall(facts) => Some(facts.tool.as_str()),
        }
    }

    /// Sizes and prices the request at `at` ([`estimate::cost`] or
    /// [`estimate::cost_chat`]).
    ///
    /// # Errors
    /// As those functions.
    pub fn cost(
        &self,
        prices: &PriceBook,
        body_len: usize,
        at: UtcDateTime,
        default_tool_uses: u64,
    ) -> Result<estimate::Costed, Unpriced> {
        match self {
            Self::Messages(facts) => estimate::cost(prices, facts, body_len, at, default_tool_uses),
            Self::Chat(facts) => estimate::cost_chat(prices, facts, body_len, at),
            #[cfg(feature = "mcp")]
            Self::ToolCall(_) => Err(Unpriced::UnknownModel),
        }
    }
}

#[cfg(feature = "mcp")]
impl From<ToolCallFacts> for AdmitFacts {
    fn from(facts: ToolCallFacts) -> Self {
        Self::ToolCall(facts)
    }
}

impl From<RequestFacts> for AdmitFacts {
    fn from(facts: RequestFacts) -> Self {
        Self::Messages(facts)
    }
}

impl From<ChatFacts> for AdmitFacts {
    fn from(facts: ChatFacts) -> Self {
        Self::Chat(facts)
    }
}

/// A request's ticket: how it was admitted and what was held for it.
///
/// A future Postgres gate adds what settlement needs to find the hold
/// (Task 9). Settlement is exactly once by the recorder's ownership, with
/// the ledger's unique `(request_id, kind)` as the backstop.
#[derive(Clone)]
pub struct Admission {
    /// The strategy the request was admitted under, and will settle under,
    /// even if the policy changes while it runs.
    pub enforcement: Enforcement,
    pub started_at: UtcDateTime,
    pub estimate: Estimate,
    /// What the estimate would cost. Counted against the budget when real
    /// usage is unknown (in loose mode; strict mode holds it anyway).
    pub estimated_cost: Micros,
    /// Held against the budgets now: the estimated cost in strict mode,
    /// zero in loose mode.
    pub held: Micros,
    /// The tokens held alongside it (the estimate's input and output),
    /// for token budgets; zero in loose mode.
    pub held_tokens: u64,
    /// Tool calls held alongside `held` and `held_tokens`: 1 for a strict
    /// MCP `tools/call`, 0 in loose mode or for model calls.
    #[cfg(feature = "mcp")]
    pub held_tool_calls: u64,
    /// The requested model is in the price catalog.
    pub model_listed: bool,
    /// Nothing prices the model (a forwarded unlisted OpenAI Chat model):
    /// `estimated_cost` is $0, but a strict hold is the dearest-rate
    /// reservation and its tokens. It settles at its real tokens and $0,
    /// flagged `unpriced` (releasing the dollar hold), unless the response
    /// names a model the book prices (`budget::settle`).
    pub unpriced: bool,
    /// Admitted past a limit under the `alert` policy; the ledger flags it
    /// `over_limit`.
    pub over_limit: bool,
    /// Admitted from the in-memory counters while the budget store was
    /// down (the `allow` outage policy); the ledger flags it
    /// `during_outage`.
    pub during_outage: bool,
    /// Admitted from memory within this gateway's budget claim (strict's
    /// far zone, milestone 5a slice 3): nothing was held in Postgres, so
    /// the settlement writes its `reserve` entry (the amount held, flagged
    /// `far_zone`) with its `settle`, and moves the counters by the final
    /// amount. The gateway keeps the hold in memory until that commits.
    pub far_zone: bool,
    /// What the caller has left of their own and team budgets once this
    /// request is held (never the org's), for the response headers.
    pub view: BudgetView,
    /// The prices in force at admission, used again to price the response,
    /// so settling never takes a lock or sees a later price change. Its
    /// catalog names the provider. `None` for MCP tool calls, which carry
    /// [`Self::tool_call`] instead.
    pub prices: Option<Arc<PriceBook>>,
    /// Present for an MCP `tools/call` ticket; `None` for model calls.
    #[cfg(feature = "mcp")]
    pub tool_call: Option<ToolCallTicket>,
    /// An alias's later targets, in order (5a slice 5, part 3c): what the
    /// request settles by if the target before one fails before the first
    /// byte and it answers instead ([`Admission::fall_back`]). Empty for
    /// any other request. The hold (`held`) already covers the dearest.
    pub fallbacks: Vec<Fallback>,
}

/// What an alias's later target would settle by, captured at admission
/// with the rest of the ticket, so a fallback never sees a later price
/// change.
#[derive(Clone)]
pub struct Fallback {
    /// The request as that target gets it, sized and priced by its book.
    pub estimate: Estimate,
    pub estimated_cost: Micros,
    pub model_listed: bool,
    /// That target's provider's prices. Its catalog names the provider.
    pub prices: Arc<PriceBook>,
}

impl Fallback {
    /// A later target's reservation, priced with its provider's `prices`.
    /// Never unpriced: an alias's targets are models their providers list.
    #[must_use]
    pub fn of(costed: &estimate::Costed, prices: Arc<PriceBook>) -> Self {
        Self {
            estimate: costed.estimate,
            estimated_cost: costed.estimated_cost(),
            model_listed: costed.model_listed,
            prices,
        }
    }
}

impl PartialEq for Fallback {
    fn eq(&self, other: &Self) -> bool {
        self.estimate == other.estimate
            && self.estimated_cost == other.estimated_cost
            && self.model_listed == other.model_listed
            && Arc::ptr_eq(&self.prices, &other.prices)
    }
}

impl Eq for Fallback {}

impl std::fmt::Debug for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fallback")
            .field("provider", &self.prices.catalog().provider())
            .field("estimate", &self.estimate)
            .field("estimated_cost", &self.estimated_cost)
            .field("model_listed", &self.model_listed)
            .finish_non_exhaustive()
    }
}

impl Admission {
    /// The estimate in dollars a callout is shown, or `None` when nothing
    /// priced the model (an unpriced ticket's `estimated_cost` is $0, never
    /// the figure). For an alias it is the dearest target's estimate, as
    /// the hold is, since a fallback reaches the later targets without
    /// asking the callout again.
    #[must_use]
    pub fn priced_estimate(&self) -> Option<Micros> {
        if self.unpriced {
            return None;
        }
        Some(
            self.fallbacks
                .iter()
                .map(|fallback| fallback.estimated_cost)
                .fold(self.estimated_cost, Micros::max),
        )
    }

    /// The provider (or MCP server slug) the request was admitted for, such
    /// as `anthropic` or `search`.
    #[must_use]
    pub fn provider(&self) -> &str {
        #[cfg(feature = "mcp")]
        if let Some(tool_call) = &self.tool_call {
            return &tool_call.server;
        }
        self.prices
            .as_ref()
            .map_or("", |book| book.catalog().provider())
    }

    /// The price catalog version for model calls, or `None` for MCP tool
    /// calls (which have no model catalog).
    #[must_use]
    pub fn catalog_version(&self) -> Option<&str> {
        self.prices.as_ref().map(|book| book.catalog().version())
    }

    /// The ticket of a request whose alias target `index` (0 is the
    /// target after the first) answers instead: settled by that target's
    /// estimate and book, with the same hold, so `final − held` releases
    /// the rest. `None` when the ticket has no such target (a gate that
    /// priced no alternates): the request then must not fall back, since
    /// nothing would price the answer.
    #[must_use]
    pub fn fall_back(&self, index: usize) -> Option<Self> {
        let target = self.fallbacks.get(index)?;
        Some(Self {
            estimate: target.estimate,
            estimated_cost: target.estimated_cost,
            model_listed: target.model_listed,
            unpriced: false,
            prices: Some(Arc::clone(&target.prices)),
            ..self.clone()
        })
    }
}

/// Leaves out the price book, which is large and the same for every ticket.
impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("Admission");
        s.field("enforcement", &self.enforcement)
            .field("started_at", &self.started_at)
            .field("estimate", &self.estimate)
            .field("estimated_cost", &self.estimated_cost)
            .field("held", &self.held)
            .field("held_tokens", &self.held_tokens);
        #[cfg(feature = "mcp")]
        s.field("held_tool_calls", &self.held_tool_calls)
            .field("tool_call", &self.tool_call);
        s.field("model_listed", &self.model_listed)
            .field("unpriced", &self.unpriced)
            .field("over_limit", &self.over_limit)
            .field("during_outage", &self.during_outage)
            .field("view", &self.view)
            .field("fallbacks", &self.fallbacks)
            .finish_non_exhaustive()
    }
}

/// Two tickets are equal when every field is, and they share one price book.
impl PartialEq for Admission {
    fn eq(&self, other: &Self) -> bool {
        let same_prices = match (&self.prices, &other.prices) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        #[cfg(feature = "mcp")]
        let same_mcp =
            self.held_tool_calls == other.held_tool_calls && self.tool_call == other.tool_call;
        #[cfg(not(feature = "mcp"))]
        let same_mcp = true;
        self.enforcement == other.enforcement
            && self.started_at == other.started_at
            && self.estimate == other.estimate
            && self.estimated_cost == other.estimated_cost
            && self.held == other.held
            && self.held_tokens == other.held_tokens
            && same_mcp
            && self.model_listed == other.model_listed
            && self.unpriced == other.unpriced
            && self.over_limit == other.over_limit
            && self.during_outage == other.during_outage
            && self.view == other.view
            && same_prices
            && self.fallbacks == other.fallbacks
    }
}

impl Eq for Admission {}

/// Whose budget refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BudgetScope {
    Org,
    Team,
    /// The member's own budget in the team, or the team's default one.
    /// Shown to callers as `member`; the variant keeps the schema's name.
    Developer,
}

impl BudgetScope {
    /// The name shown to callers in headers and the "my budget" endpoint.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team => "team",
            Self::Developer => "member",
        }
    }
}

/// Why a request was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AdmitError {
    /// Strict: the estimate doesn't fit. Loose: the budget is used up.
    #[error("{} budget exhausted for {scope:?}", period.as_str())]
    Exhausted { scope: BudgetScope, period: Period },
    /// The budget store can't be reached, and the outage policy is block.
    #[error("budget store unavailable")]
    StoreUnavailable,
    /// The requested model has no price, and the policy is block.
    #[error("model not priced")]
    ModelNotPriced,
    /// The request's provider has no price book, so not even a dearest
    /// rate to reserve at: refused whatever the policy, never admitted at
    /// $0. The client sees [`AdmitError::ModelNotPriced`]'s response.
    #[error("no price book for the provider")]
    NoPriceBook,
    /// The estimate's amount doesn't fit; only absurd catalogs get here.
    #[error("estimate cannot be priced")]
    Unpriceable,
}

impl AdmitError {
    /// The client's error for this refusal of a request that started at
    /// `started_at`: as [`From`], plus, for an exhausted budget, when its
    /// period resets (the next start after `started_at`, since a request is
    /// charged to the periods it started in).
    #[must_use]
    pub fn into_gateway_error(self, started_at: UtcDateTime) -> GatewayError {
        match self {
            Self::Exhausted { scope, period } => GatewayError::BudgetExhausted {
                message: exhausted_message(scope, period),
                resets_at: period.next_start(started_at),
            },
            other => other.into(),
        }
    }
}

/// Without the request's start time, so an exhausted budget has no
/// `resets_at`; the proxy uses [`AdmitError::into_gateway_error`].
impl From<AdmitError> for GatewayError {
    fn from(error: AdmitError) -> Self {
        match error {
            AdmitError::Exhausted { scope, period } => Self::BudgetExhausted {
                message: exhausted_message(scope, period),
                resets_at: None,
            },
            AdmitError::StoreUnavailable => Self::BudgetUnavailable,
            AdmitError::ModelNotPriced => Self::ModelNotPriced,
            AdmitError::NoPriceBook => Self::ProviderNotPriced,
            AdmitError::Unpriceable => Self::Unpriceable,
        }
    }
}

/// The client's message for a refusal: fixed text, naming only the period
/// and whose budget it is.
#[must_use]
pub fn exhausted_message(scope: BudgetScope, period: Period) -> &'static str {
    match (period, scope) {
        (Period::Daily, BudgetScope::Org) => "daily budget exhausted for this organization",
        (Period::Daily, BudgetScope::Team) => "daily budget exhausted for this team",
        (Period::Daily, BudgetScope::Developer) => "daily budget exhausted for this member",
        (Period::Weekly, BudgetScope::Org) => "weekly budget exhausted for this organization",
        (Period::Weekly, BudgetScope::Team) => "weekly budget exhausted for this team",
        (Period::Weekly, BudgetScope::Developer) => "weekly budget exhausted for this member",
        (Period::Monthly, BudgetScope::Org) => "monthly budget exhausted for this organization",
        (Period::Monthly, BudgetScope::Team) => "monthly budget exhausted for this team",
        (Period::Monthly, BudgetScope::Developer) => "monthly budget exhausted for this member",
    }
}

/// Decides whether a request may be sent.
///
/// Async and object-safe (`Arc<dyn BudgetGate>` in `AppState`), like
/// `KeyStore`. Implementations log the cause of a refusal; the error itself
/// carries only what the client is told.
pub trait BudgetGate: Send + Sync {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>>;

    /// What `identity` has left of its own and team budgets at `at`, from
    /// the same spend admission would judge by. Never the org's. Holds and
    /// writes nothing: the "my budget" endpoint.
    fn remaining<'a>(
        &'a self,
        identity: &'a Identity,
        at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>>;

    /// What [`Self::remaining`] answers, when the gate can answer it from
    /// memory without the database: with `as_of`, when the spend it
    /// judges by was read. `None` sends the read to the database, under the
    /// budget endpoint's concurrency limit. Milestone 5a slice 4: the
    /// stable budget read is served from the resync's copy while it is
    /// fresh. The default never answers from memory.
    fn remaining_in_memory(
        &self,
        _identity: &Identity,
        _at: UtcDateTime,
    ) -> Option<Result<MemoryRead, AdmitError>> {
        None
    }

    /// What [`Self::admit`] would decide for `request` now, decided the
    /// same way (the same plan: limits, policies, estimate, what would be
    /// held) but holding, writing and counting nothing: the pre-flight cost
    /// read (milestone 5a slice 4, `POST /garmr/v1/estimate/…`). Advisory:
    /// a later [`Self::admit`] decides afresh.
    ///
    /// A gate that has to read the database for it first takes a permit
    /// from `database_reads` (the budget endpoint's limit), without
    /// waiting: none free is [`AdmitError::StoreUnavailable`], a retryable
    /// 503. A gate that judges from memory takes none.
    ///
    /// # Errors
    /// Refusals decided before the spend is read (an unpriced model, a
    /// provider with no prices, an unpriceable estimate) and an unavailable
    /// store; a budget refusal is a [`Preview`] with `refused` set.
    fn preview<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        database_reads: &'a Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>>;

    /// What admission would estimate `request` costs, judged against no
    /// budget: the figure a `policy` callout receives as
    /// `cost_estimate_usd` before the gate runs (5c task 4). `Ok(None)`
    /// when nothing prices the model (a forwarded unpriced one). An error
    /// is a refusal admission would make before reading any spend (no
    /// price book, a model not priced under `block`, an unpriceable
    /// estimate, an org missing from the snapshot); it is not counted, and
    /// the caller leaves it to admission. Holds, reads and writes nothing.
    ///
    /// # Errors
    /// As above.
    fn price(&self, request: &AdmitRequest<'_>) -> Result<Option<Micros>, AdmitError>;
}

/// What admission would decide for a request, without deciding it
/// ([`BudgetGate::preview`]).
#[derive(Debug, Clone)]
pub struct Preview {
    /// The ticket admission would issue: the estimate and what it would
    /// hold. When admitted, its `view` is what the caller would have left
    /// once that is held, and `over_limit` whether an `alert` limit would
    /// be passed; when refused, its `view` is empty, as a refusal's
    /// headers show none.
    pub admission: Admission,
    /// `None` if it would be admitted now; else the budget refusal.
    pub refused: Option<AdmitError>,
}

impl Preview {
    /// Admitted now: `admission` with its verdict.
    #[must_use]
    pub fn admitted(admission: Admission) -> Self {
        Self {
            admission,
            refused: None,
        }
    }

    /// Refused now by a budget: `admission` as planned, its view cleared.
    #[must_use]
    pub fn refused(admission: Admission, error: AdmitError) -> Self {
        Self {
            admission: Admission {
                view: BudgetView::default(),
                over_limit: false,
                ..admission
            },
            refused: Some(error),
        }
    }
}

/// A budget read answered from memory: the view, and when the spend it
/// judges by was read (the resync's read, or `at` where memory is the
/// record, as in ephemeral mode).
#[derive(Debug, Clone)]
pub struct MemoryRead {
    pub view: BudgetView,
    pub as_of: UtcDateTime,
}

/// Admits every request and holds nothing, so no budget is enforced. The
/// gateway runs on it until the Postgres gate lands (Task 9), with a startup
/// warning, and tests that aren't about budgets use it.
///
/// Its tickets say loose (nothing held), and carry the estimate. Its one
/// price book is its catalog's provider's; a request for another provider
/// can't be priced and is refused.
#[derive(Debug, Clone)]
pub struct AllowAll {
    prices: Arc<PriceBook>,
    default_tool_uses: u64,
}

impl AllowAll {
    #[must_use]
    pub fn new(prices: Arc<PriceBook>, default_tool_uses: u64) -> Self {
        Self {
            prices,
            default_tool_uses,
        }
    }
}

impl BudgetGate for AllowAll {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        #[cfg(feature = "mcp")]
        if let AdmitFacts::ToolCall(facts) = request.facts {
            return Box::pin(std::future::ready(Ok(Admission {
                enforcement: Enforcement::Loose,
                started_at: request.started_at,
                estimate: Estimate {
                    input_tokens: 0,
                    output_tokens: 0,
                    web_searches: 0,
                    web_fetches: 0,
                },
                estimated_cost: facts.price.unwrap_or(Micros::ZERO),
                held: Micros::ZERO,
                held_tokens: 0,
                held_tool_calls: 0,
                model_listed: facts.price.is_some(),
                unpriced: facts.price.is_none(),
                over_limit: false,
                during_outage: false,
                far_zone: false,
                view: BudgetView::default(),
                prices: None,
                tool_call: Some(ToolCallTicket {
                    server: request.provider.to_owned(),
                    price: facts.price,
                }),
                fallbacks: Vec::new(),
            })));
        }
        if request.provider != self.prices.catalog().provider() {
            tracing::warn!(
                provider = request.provider,
                "no price book for the request's provider"
            );
            return Box::pin(std::future::ready(Err(AdmitError::NoPriceBook)));
        }
        // One book: an alias target at another provider can't be priced.
        let book = |provider: &str| {
            (provider == self.prices.catalog().provider()).then_some(&*self.prices)
        };
        let fallbacks = match request.cost_alternates(book, self.default_tool_uses) {
            Ok(costed) => costed
                .iter()
                .map(|costed| Fallback::of(costed, Arc::clone(&self.prices)))
                .collect(),
            Err(error) => return Box::pin(std::future::ready(Err(error))),
        };
        let admitted = request
            .cost(&self.prices, self.default_tool_uses)
            .map(|costed| Admission {
                enforcement: Enforcement::Loose,
                started_at: request.started_at,
                estimate: costed.estimate,
                estimated_cost: costed.estimated_cost(),
                held: Micros::ZERO,
                held_tokens: 0,
                #[cfg(feature = "mcp")]
                held_tool_calls: 0,
                model_listed: costed.model_listed,
                unpriced: costed.unpriced,
                over_limit: false,
                during_outage: false,
                far_zone: false,
                view: BudgetView::default(),
                prices: Some(Arc::clone(&self.prices)),
                #[cfg(feature = "mcp")]
                tool_call: None,
                fallbacks,
            })
            .map_err(|unpriced| {
                tracing::warn!(
                    reason = unpriced.as_str(),
                    "cannot price a request's estimate"
                );
                AdmitError::Unpriceable
            });
        Box::pin(std::future::ready(admitted))
    }

    /// What [`Self::admit`] would answer: it holds nothing anyway.
    fn preview<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        _database_reads: &'a Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>> {
        Box::pin(async move { self.admit(request).await.map(Preview::admitted) })
    }

    /// Its one book's estimate, as [`Self::admit`] computes it.
    fn price(&self, request: &AdmitRequest<'_>) -> Result<Option<Micros>, AdmitError> {
        if request.provider != self.prices.catalog().provider() {
            return Err(AdmitError::NoPriceBook);
        }
        request
            .cost(&self.prices, self.default_tool_uses)
            .map(|costed| (!costed.unpriced).then(|| costed.estimated_cost()))
            .map_err(|_| AdmitError::Unpriceable)
    }

    /// No budgets are enforced, so there are none to show.
    fn remaining<'a>(
        &'a self,
        _identity: &'a Identity,
        _at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        Box::pin(std::future::ready(Ok(BudgetView::default())))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use time::macros::utc_datetime;

    use super::*;
    use crate::pricing::Catalog;

    /// A gate that admits everything, at the built-in catalog's prices.
    pub fn allow_all() -> Arc<AllowAll> {
        Arc::new(AllowAll::new(
            Arc::new(PriceBook::new(
                Arc::new(Catalog::built_in().expect("catalog")),
                Vec::new(),
            )),
            DEFAULT_SERVER_TOOL_USES,
        ))
    }

    /// A strict ticket holding $0.50 for a Sonnet request.
    pub fn admission() -> Admission {
        Admission {
            enforcement: Enforcement::Strict,
            started_at: utc_datetime!(2026-11-06 12:00),
            estimate: Estimate {
                input_tokens: 100,
                output_tokens: 64,
                web_searches: 0,
                web_fetches: 0,
            },
            estimated_cost: Micros::new(500_000),
            held: Micros::new(500_000),
            held_tokens: 164,
            #[cfg(feature = "mcp")]
            held_tool_calls: 0,
            model_listed: true,
            unpriced: false,
            over_limit: false,
            during_outage: false,
            far_zone: false,
            view: BudgetView::default(),
            prices: Some(Arc::new(PriceBook::new(
                Arc::new(Catalog::built_in().expect("catalog")),
                Vec::new(),
            ))),
            #[cfg(feature = "mcp")]
            tool_call: None,
            fallbacks: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::utc_datetime;

    use super::*;
    use crate::{identity::test_support::alice, pricing::Catalog};

    fn prices() -> Arc<PriceBook> {
        Arc::new(PriceBook::new(
            Arc::new(Catalog::built_in().expect("catalog")),
            Vec::new(),
        ))
    }

    #[test]
    fn a_ticket_falls_back_to_a_later_target_s_book_keeping_its_hold() {
        // Arrange: a strict ticket for Anthropic, with OpenAI as the one
        // later target.
        let openai = Arc::new(PriceBook::new(
            Arc::new(Catalog::built_in_named("openai").expect("catalog")),
            Vec::new(),
        ));
        let later = Fallback {
            estimate: Estimate {
                input_tokens: 7,
                output_tokens: 3,
                web_searches: 0,
                web_fetches: 0,
            },
            estimated_cost: Micros::new(1_234),
            model_listed: true,
            prices: Arc::clone(&openai),
        };
        let ticket = Admission {
            unpriced: true,
            fallbacks: vec![later.clone()],
            ..test_support::admission()
        };

        // Act
        let moved = ticket.fall_back(0).expect("a later target");
        let beyond = ticket.fall_back(1);

        // Assert: settled by OpenAI's estimate and book, never unpriced,
        // with the same hold; no second target to move to.
        assert_eq!(moved.provider(), "openai");
        assert_eq!(moved.estimate, later.estimate);
        assert_eq!(moved.estimated_cost, later.estimated_cost);
        assert!(!moved.unpriced);
        assert_eq!(
            (moved.held, moved.held_tokens, moved.enforcement),
            (ticket.held, ticket.held_tokens, ticket.enforcement)
        );
        assert!(Arc::ptr_eq(moved.prices.as_ref().expect("book"), &openai));
        assert!(beyond.is_none());
    }

    #[test]
    fn every_refusal_names_the_period_and_whose_budget() {
        // Arrange
        let cases = [
            (
                BudgetScope::Org,
                Period::Daily,
                "daily budget exhausted for this organization",
            ),
            (
                BudgetScope::Team,
                Period::Weekly,
                "weekly budget exhausted for this team",
            ),
            (
                BudgetScope::Developer,
                Period::Monthly,
                "monthly budget exhausted for this member",
            ),
        ];

        for (scope, period, expected) in cases {
            // Act
            let error = GatewayError::from(AdmitError::Exhausted { scope, period });

            // Assert
            assert_eq!(exhausted_message(scope, period), expected);
            assert_eq!(error.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn allow_all_admits_holding_nothing_but_carries_the_estimate() {
        // Arrange
        let prices = prices();
        let gate = AllowAll::new(Arc::clone(&prices), DEFAULT_SERVER_TOOL_USES);
        let facts = RequestFacts::parse(br#"{"model":"claude-sonnet-5-5","max_tokens":100}"#)
            .expect("facts");
        let request_id = RequestId::generate();
        let identity = alice();
        let started_at = utc_datetime!(2026-11-06 12:00);

        // Act
        let admission = gate
            .admit(AdmitRequest {
                forwarded: false,
                alternates: &[],
                request_id: &request_id,
                identity: &identity,
                provider: crate::provider::ANTHROPIC,
                facts: &AdmitFacts::Messages(facts.clone()),
                body_len: 300,
                started_at,
            })
            .await
            .expect("admitted");

        // Assert
        let costed = estimate::cost(&prices, &facts, 300, started_at, DEFAULT_SERVER_TOOL_USES)
            .expect("priced");
        assert_eq!(admission.enforcement, Enforcement::Loose);
        assert_eq!(admission.held, Micros::ZERO);
        assert_eq!(admission.estimate, costed.estimate);
        assert_eq!(admission.estimated_cost, costed.amount);
        assert!(admission.estimated_cost > Micros::ZERO);
        assert!(admission.model_listed);
        assert_eq!(admission.started_at, started_at);
        assert!(Arc::ptr_eq(
            admission.prices.as_ref().expect("book"),
            &prices
        ));
    }

    #[tokio::test]
    async fn allow_all_refuses_a_provider_it_has_no_price_book_for() {
        // Arrange
        let gate = AllowAll::new(prices(), DEFAULT_SERVER_TOOL_USES);
        let facts =
            RequestFacts::parse(br#"{"model":"llama3.1","max_tokens":100}"#).expect("facts");
        let request_id = RequestId::generate();
        let identity = alice();

        // Act
        let refused = gate
            .admit(AdmitRequest {
                forwarded: false,
                alternates: &[],
                request_id: &request_id,
                identity: &identity,
                provider: "ollama",
                facts: &facts.into(),
                body_len: 300,
                started_at: utc_datetime!(2026-11-06 12:00),
            })
            .await;

        // Assert: never admitted at $0, and told apart from an unpriced model.
        assert_eq!(refused, Err(AdmitError::NoPriceBook));
        let client = GatewayError::from(AdmitError::NoPriceBook);
        assert!(matches!(client, GatewayError::ProviderNotPriced));
        assert_eq!(
            client.to_string(),
            GatewayError::ModelNotPriced.to_string(),
            "the client sees a model not priced, with its own reason code"
        );
    }

    #[test]
    fn an_exhausted_budget_says_when_its_period_resets() {
        // Arrange: Sunday 15 November 2026, mid-afternoon.
        let started_at = utc_datetime!(2026-11-15 15:30);
        let cases = [
            (Period::Daily, utc_datetime!(2026-11-16 00:00)),
            (Period::Weekly, utc_datetime!(2026-11-16 00:00)),
            (Period::Monthly, utc_datetime!(2026-12-01 00:00)),
        ];

        for (period, expected) in cases {
            // Act
            let error = AdmitError::Exhausted {
                scope: BudgetScope::Team,
                period,
            }
            .into_gateway_error(started_at);

            // Assert
            assert_eq!(error.resets_at(), Some(expected), "{period:?}");
            assert_eq!(
                error.to_string(),
                exhausted_message(BudgetScope::Team, period)
            );
        }
    }

    #[test]
    fn other_refusals_convert_as_they_always_have() {
        // Arrange
        let at = utc_datetime!(2026-11-15 15:30);

        for error in [
            AdmitError::StoreUnavailable,
            AdmitError::ModelNotPriced,
            AdmitError::NoPriceBook,
            AdmitError::Unpriceable,
        ] {
            // Act
            let at_time = error.into_gateway_error(at);
            let plain = GatewayError::from(error);

            // Assert
            assert_eq!(at_time.reason(), plain.reason(), "{error:?}");
            assert_eq!(at_time.resets_at(), None, "{error:?}");
        }
    }

    fn openai_book() -> PriceBook {
        PriceBook::new(
            Arc::new(Catalog::built_in_named("openai").expect("catalog")),
            Vec::new(),
        )
    }

    fn chat(body: &str) -> AdmitFacts {
        AdmitFacts::Chat(ChatFacts::parse(body.as_bytes()).expect("facts"))
    }

    const CHAT_AT: UtcDateTime = utc_datetime!(2026-11-15 12:00);

    /// `facts` costed by `prices` at `at`, `forwarded` or not.
    fn costed(
        prices: &PriceBook,
        facts: &AdmitFacts,
        body_len: usize,
        at: UtcDateTime,
        forwarded: bool,
    ) -> estimate::Costed {
        let (request_id, identity) = (RequestId::generate(), alice());
        AdmitRequest {
            request_id: &request_id,
            identity: &identity,
            provider: "openai",
            facts,
            body_len,
            started_at: at,
            forwarded,
            alternates: &[],
        }
        .cost(prices, 0)
        .expect("costed")
    }

    #[test]
    fn price_is_none_for_a_forwarded_model_nothing_prices_and_the_figure_otherwise() {
        // Arrange
        let gate = AllowAll::new(Arc::new(openai_book()), 0);
        let (request_id, identity) = (RequestId::generate(), alice());
        let request = |facts, forwarded| AdmitRequest {
            request_id: &request_id,
            identity: &identity,
            provider: "openai",
            facts,
            body_len: 3_000,
            started_at: CHAT_AT,
            forwarded,
            alternates: &[],
        };
        let unlisted = chat(r#"{"model":"gpt-5.4-nano"}"#);
        let listed = chat(r#"{"model":"gpt-4.1-mini","max_tokens":100}"#);

        // Act
        let unpriced = gate.price(&request(&unlisted, true));
        let priced = gate.price(&request(&listed, false));

        // Assert
        assert_eq!(unpriced, Ok(None));
        let figure = priced.expect("priced").expect("a figure");
        assert_eq!(
            figure,
            costed(&openai_book(), &listed, 3_000, CHAT_AT, false).estimated_cost()
        );
        assert!(figure > Micros::ZERO);
    }

    #[test]
    fn a_forwarded_model_nothing_prices_is_held_at_the_dearest_rates_but_counts_nothing() {
        // Arrange: a forwarded name the OpenAI catalog doesn't list, no cap.
        let prices = openai_book();
        let facts = chat(r#"{"model":"gpt-5.4-nano","n":2}"#);
        let largest = prices.limits(None, CHAT_AT);

        // Act
        let costed = costed(&prices, &facts, 3_000, CHAT_AT, true);
        let not_forwarded = costed_unforwarded(&prices, &facts);

        // Assert: bytes ÷ 3 in, the catalog's largest output per choice,
        // held at the dearest reachable rates; counted at $0 when unknown.
        assert!(costed.unpriced);
        assert!(!costed.model_listed);
        assert_eq!(costed.estimate.input_tokens, 1_000);
        assert_eq!(costed.estimate.output_tokens, 2 * largest.max_output);
        assert_eq!(
            Ok(costed.amount),
            prices.reservation(None, &costed.estimate, CHAT_AT)
        );
        assert!(costed.amount > Micros::ZERO);
        assert_eq!(costed.amount, not_forwarded.amount);
        assert_eq!(costed.estimated_cost(), Micros::ZERO);
        assert_eq!(not_forwarded.estimated_cost(), not_forwarded.amount);
    }

    fn costed_unforwarded(prices: &PriceBook, facts: &AdmitFacts) -> estimate::Costed {
        costed(prices, facts, 3_000, CHAT_AT, false)
    }

    #[test]
    fn a_capped_forwarded_model_nothing_prices_holds_its_cap() {
        // Arrange
        let prices = openai_book();
        let facts = chat(r#"{"model":"gpt-5.4-nano","max_completion_tokens":16}"#);

        // Act
        let costed = costed(&prices, &facts, 300, CHAT_AT, true);

        // Assert
        assert!(costed.unpriced);
        assert_eq!(costed.estimate.output_tokens, 16);
        assert_eq!(costed.estimate.input_tokens, 100);
    }

    #[test]
    fn a_listed_chat_model_is_priced_as_before_forwarded_or_not() {
        // Arrange
        let prices = openai_book();
        let facts = chat(r#"{"model":"gpt-6-luna","max_tokens":16}"#);

        for forwarded in [false, true] {
            // Act
            let costed = costed(&prices, &facts, 300, CHAT_AT, forwarded);

            // Assert
            assert!(!costed.unpriced);
            assert!(costed.model_listed);
            assert!(costed.amount > Micros::ZERO);
        }
    }

    #[test]
    fn a_listed_model_not_yet_in_force_on_a_refusing_provider_is_never_held_at_nothing() {
        // Arrange: Luna's catalog entry starts after this request; routed
        // by its listed name, so not forwarded.
        let prices = openai_book();
        let facts = chat(r#"{"model":"gpt-6-luna","max_tokens":16}"#);
        let before = utc_datetime!(2026-01-01 12:00);

        // Act
        let costed = costed(&prices, &facts, 300, before, false);

        // Assert: the dearest-rate reservation, as for any unlisted model.
        assert!(!costed.model_listed);
        assert!(!costed.unpriced);
        assert!(costed.amount > Micros::ZERO);
    }

    #[test]
    fn an_unknown_claude_model_is_still_reserved_at_the_dearest_rates() {
        // Arrange
        let facts: AdmitFacts =
            RequestFacts::parse(br#"{"model":"claude-unknown","max_tokens":16}"#)
                .expect("facts")
                .into();

        // Act
        let costed = facts.cost(&prices(), 300, CHAT_AT, 0).expect("costed");

        // Assert: never $0 on /v1/messages.
        assert!(!costed.unpriced);
        assert!(!costed.model_listed);
        assert!(costed.amount > Micros::ZERO);
    }
}
