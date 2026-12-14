//! `PgBudgetGate`: strict and loose admission against budgets in Postgres.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

use crate::control::fixtures;

use std::{sync::Arc, time::Duration};

use fixtures::{ALICE_KEY, Tenant, catalog, conn, ctx, tenant};
use garmr::{
    admin::{self, BudgetLimit, BudgetTarget, NewBudget, NewDeveloper, NewPolicy},
    budget::{
        Admission, AdmitError, AdmitFacts, AdmitRequest, BudgetGate, BudgetScope, RequestFacts,
        estimate,
    },
    control::ControlCache,
    identity::{Identity, hash_key},
    metrics::{Gauges, Metrics, render},
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::PriceBook,
    request_id::RequestId,
    store::{Outage, PgBudgetGate, PgStore, memory_store},
};
use sqlx::{PgConnection, PgPool, postgres::PgPoolOptions};
use time::{OffsetDateTime, UtcDateTime};
use uuid::Uuid;

const MODEL: &str = "claude-haiku-5-5";
const MAX_TOKENS: u64 = 1_000;

/// A gate whose counters live in `store`, with the control plane in `pool`
/// as it is now.
async fn gate_on(pool: &PgPool, store: PgStore) -> PgBudgetGate {
    gate_with(pool, store, Duration::from_secs(5)).await
}

async fn gate_with(pool: &PgPool, store: PgStore, timeout: Duration) -> PgBudgetGate {
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    let cache = Arc::new(ControlCache::new(snapshot));
    PgBudgetGate::new(store, cache, 10, timeout, Arc::new(Outage::new(64)))
}

async fn gate(pool: &PgPool) -> PgBudgetGate {
    gate_on(pool, PgStore::from_pool(pool.clone())).await
}

/// The identity behind `key`, as the gateway resolves it.
async fn identity(pool: &PgPool, key: &str) -> Identity {
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    let identity = snapshot
        .lookup(&hash_key(key), OffsetDateTime::now_utc())
        .expect("key is usable");
    Identity::clone(&identity)
}

fn body() -> String {
    format!(r#"{{"model":"{MODEL}","max_tokens":{MAX_TOKENS},"messages":[]}}"#)
}

/// What one test request is estimated to cost: micro-USD and tokens.
fn cost() -> (i64, i64) {
    let facts = RequestFacts::parse(body().as_bytes()).expect("facts");
    let prices = PriceBook::new(catalog(), Vec::new());
    let costed =
        estimate::cost(&prices, &facts, body().len(), UtcDateTime::now(), 10).expect("priced");
    let tokens = costed.estimate.input_tokens + costed.estimate.output_tokens;
    (costed.amount.get(), i64::try_from(tokens).unwrap())
}

async fn admit_as(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
) -> Result<Admission, AdmitError> {
    let facts = RequestFacts::parse(body().as_bytes()).expect("facts");
    gate.admit(AdmitRequest {
        forwarded: false,
        alternates: &[],
        request_id: id,
        identity: who,
        provider: garmr::provider::ANTHROPIC,
        facts: &AdmitFacts::from(facts.clone()),
        body_len: body().len(),
        started_at: UtcDateTime::now(),
    })
    .await
}

async fn admit(gate: &PgBudgetGate, who: &Identity) -> Result<Admission, AdmitError> {
    admit_as(gate, who, &RequestId::generate()).await
}

async fn budget(
    conn: &mut PgConnection,
    org: Uuid,
    target: BudgetTarget,
    period: Period,
    micros: Option<i64>,
    tokens: Option<i64>,
) {
    let limit = BudgetLimit::new(
        micros.map(Micros::new),
        tokens.map(|tokens| u64::try_from(tokens).unwrap()),
    )
    .expect("limit");
    let new = NewBudget {
        org_id: org,
        target,
        period,
        limit,
        effective_from: None,
    };
    admin::create_budget(conn, &ctx(), new)
        .await
        .expect("budget");
}

async fn policy(
    conn: &mut PgConnection,
    org: Uuid,
    team: Option<Uuid>,
    enforcement: Option<Enforcement>,
    exhausted: Option<BudgetExhausted>,
    unknown: Option<UnknownModel>,
) {
    let new = NewPolicy {
        org_id: org,
        team_id: team,
        on_store_unavailable: None,
        on_budget_exhausted: exhausted,
        on_unknown_model: unknown,
        enforcement,
        effective_from: None,
    };
    admin::set_policy(conn, &ctx(), new).await.expect("policy");
}

/// A second developer, Bob, in a new team `search`, holding `key`.
async fn bob_in_search(conn: &mut PgConnection, t: Tenant, key: &str) {
    let search = admin::create_team(conn, &ctx(), t.org, "search", "Search")
        .await
        .expect("team")
        .id;
    let bob = NewDeveloper {
        slug: "bob".into(),
        display_name: "Bob".into(),
        email: None,
    };
    let bob = admin::create_developer(conn, &ctx(), t.org, bob)
        .await
        .expect("bob")
        .id;
    let member = admin::add_membership(conn, &ctx(), search, bob)
        .await
        .expect("member")
        .id;
    admin::import_key(conn, &ctx(), member, "laptop", hash_key(key))
        .await
        .expect("key");
}

/// Sets every one of `who`'s counters for now to `micros` and `tokens`.
async fn spend(pool: &PgPool, who: &Identity, micros: i64, tokens: i64) {
    let subjects = [
        ("org", who.org_id),
        ("team", who.team_id),
        ("membership", who.membership_id),
    ];
    for (kind, id) in subjects {
        for period in Period::ALL {
            sqlx::query(
                "INSERT INTO spend_counters
                     (subject_kind, subject_id, period, period_start, spent_micros, spent_tokens)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (subject_kind, subject_id, period, period_start)
                 DO UPDATE SET spent_micros = $5, spent_tokens = $6",
            )
            .bind(kind)
            .bind(id)
            .bind(period.as_str())
            .bind(period.start(UtcDateTime::now()))
            .bind(micros)
            .bind(tokens)
            .execute(pool)
            .await
            .expect("spend");
        }
    }
}

/// (micros, tokens) spent by `who`'s membership today.
async fn spent_today(pool: &PgPool, who: &Identity) -> Option<(i64, i64)> {
    sqlx::query_as(
        "SELECT spent_micros, spent_tokens FROM spend_counters
         WHERE subject_kind = 'membership' AND subject_id = $1 AND period = 'daily'",
    )
    .bind(who.membership_id)
    .fetch_optional(pool)
    .await
    .expect("counter")
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count")
}

fn refused(scope: BudgetScope, period: Period) -> Result<(), AdmitError> {
    Err(AdmitError::Exhausted { scope, period })
}

fn outcome(result: Result<Admission, AdmitError>) -> Result<(), AdmitError> {
    result.map(|_| ())
}

#[sqlx::test]
async fn strict_refuses_what_does_not_fit_naming_each_layer(pool: PgPool) {
    // Arrange: one tenant per layer, each with a limit a micro-dollar short.
    let mut conn = conn(&pool).await;
    let (cost, _) = cost();
    let cases = [
        ("org", BudgetScope::Org),
        ("team", BudgetScope::Team),
        ("default", BudgetScope::Developer),
        ("developer", BudgetScope::Developer),
    ];
    for (slug, _) in cases {
        let t = tenant(&mut conn, slug, &format!("sk-garmr-{slug}")).await;
        let target = match slug {
            "org" => BudgetTarget::Org,
            "team" => BudgetTarget::Team(t.team),
            "default" => BudgetTarget::TeamDefaultDeveloper(t.team),
            _ => BudgetTarget::Developer(t.membership),
        };
        budget(
            &mut conn,
            t.org,
            target,
            Period::Daily,
            Some(cost - 1),
            None,
        )
        .await;
    }
    let gate = gate(&pool).await;

    for (slug, scope) in cases {
        let who = identity(&pool, &format!("sk-garmr-{slug}")).await;

        // Act
        let result = admit(&gate, &who).await;

        // Assert
        assert_eq!(outcome(result), refused(scope, Period::Daily), "{slug}");
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
    let held = "SELECT count(*) FROM spend_counters WHERE spent_micros > 0";
    assert_eq!(count(&pool, held).await, 0, "a refusal holds nothing");
}

#[sqlx::test]
async fn strict_holds_the_estimate_on_all_nine_counters_and_writes_a_reserve(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, tokens) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Monthly,
        Some(cost * 10),
        None,
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let admission = admit(&gate, &who).await.expect("admitted");

    // Assert
    assert_eq!(admission.enforcement, Enforcement::Strict);
    assert_eq!(admission.held.get(), cost);
    assert_eq!(admission.provider(), "anthropic");
    let counters: Vec<(i64, i64)> =
        sqlx::query_as("SELECT spent_micros, spent_tokens FROM spend_counters")
            .fetch_all(&pool)
            .await
            .expect("counters");
    assert_eq!(counters.len(), 9);
    assert!(
        counters.iter().all(|&spent| spent == (cost, tokens)),
        "{counters:?}"
    );
    let reserve: (String, i64, String, String) =
        sqlx::query_as("SELECT kind, amount_micros, provider, enforcement FROM ledger_entries")
            .fetch_one(&pool)
            .await
            .expect("reserve");
    assert_eq!(
        reserve,
        ("reserve".into(), cost, "anthropic".into(), "strict".into())
    );
}

#[sqlx::test]
async fn strict_refuses_once_spend_leaves_no_room_and_leaves_counters_alone(pool: PgPool) {
    // Arrange: room for one and a half requests.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, tokens) = cost();
    let target = BudgetTarget::Developer(t.membership);
    budget(
        &mut conn,
        t.org,
        target,
        Period::Daily,
        Some(cost * 3 / 2),
        None,
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let first = admit(&gate, &who).await;
    let second = admit(&gate, &who).await;

    // Assert
    assert!(first.is_ok());
    assert_eq!(
        outcome(second),
        refused(BudgetScope::Developer, Period::Daily)
    );
    assert_eq!(spent_today(&pool, &who).await, Some((cost, tokens)));
}

#[sqlx::test]
async fn a_token_limit_refuses_on_its_own(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (_, tokens) = cost();
    let target = BudgetTarget::Team(t.team);
    budget(
        &mut conn,
        t.org,
        target,
        Period::Weekly,
        None,
        Some(tokens - 1),
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act + Assert
    assert_eq!(
        outcome(admit(&gate, &who).await),
        refused(BudgetScope::Team, Period::Weekly)
    );
}

#[sqlx::test]
async fn weekly_and_monthly_budgets_are_enforced_too(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let weekly = tenant(&mut conn, "weekly", "sk-garmr-weekly").await;
    let monthly = tenant(&mut conn, "monthly", "sk-garmr-monthly").await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        weekly.org,
        BudgetTarget::Org,
        Period::Weekly,
        Some(cost - 1),
        None,
    )
    .await;
    budget(
        &mut conn,
        monthly.org,
        BudgetTarget::Org,
        Period::Monthly,
        Some(cost - 1),
        None,
    )
    .await;
    let gate = gate(&pool).await;

    // Act
    let w = admit(&gate, &identity(&pool, "sk-garmr-weekly").await).await;
    let m = admit(&gate, &identity(&pool, "sk-garmr-monthly").await).await;

    // Assert
    assert_eq!(outcome(w), refused(BudgetScope::Org, Period::Weekly));
    assert_eq!(outcome(m), refused(BudgetScope::Org, Period::Monthly));
}

#[sqlx::test]
async fn loose_admits_while_any_room_is_left_and_writes_nothing(pool: PgPool) {
    // Arrange: a limit smaller than one request.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    let target = BudgetTarget::Team(t.team);
    budget(
        &mut conn,
        t.org,
        target,
        Period::Daily,
        Some(cost / 2),
        None,
    )
    .await;
    policy(&mut conn, t.org, None, Some(Enforcement::Loose), None, None).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let admission = admit(&gate, &who).await.expect("admitted");

    // Assert
    assert_eq!(admission.enforcement, Enforcement::Loose);
    assert_eq!(admission.held, Micros::ZERO);
    assert_eq!(admission.estimated_cost.get(), cost);
    assert_eq!(count(&pool, "SELECT count(*) FROM spend_counters").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
}

#[sqlx::test]
async fn loose_refuses_once_dollars_or_tokens_are_used_up(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let dollars = tenant(&mut conn, "dollars", "sk-garmr-dollars").await;
    let tokens = tenant(&mut conn, "tokens", "sk-garmr-tokens").await;
    budget(
        &mut conn,
        dollars.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(1_000),
        None,
    )
    .await;
    budget(
        &mut conn,
        tokens.org,
        BudgetTarget::Org,
        Period::Daily,
        None,
        Some(500),
    )
    .await;
    for org in [dollars.org, tokens.org] {
        policy(&mut conn, org, None, Some(Enforcement::Loose), None, None).await;
    }
    let gate = gate(&pool).await;
    let by_dollars = identity(&pool, "sk-garmr-dollars").await;
    let by_tokens = identity(&pool, "sk-garmr-tokens").await;

    // Act
    spend(&pool, &by_dollars, 999, 0).await;
    let just_under = admit(&gate, &by_dollars).await;
    spend(&pool, &by_dollars, 1_000, 0).await;
    let at_limit = admit(&gate, &by_dollars).await;
    spend(&pool, &by_tokens, 0, 500).await;
    let tokens_used_up = admit(&gate, &by_tokens).await;

    // Assert
    assert!(just_under.is_ok(), "{just_under:?}");
    assert_eq!(outcome(at_limit), refused(BudgetScope::Org, Period::Daily));
    assert_eq!(
        outcome(tokens_used_up),
        refused(BudgetScope::Org, Period::Daily)
    );
}

#[sqlx::test]
async fn the_team_strategy_overrides_the_org_and_unset_inherits(pool: PgPool) {
    // Arrange: the org is loose; payments says strict; search sets nothing.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    bob_in_search(&mut conn, t, "sk-garmr-bob").await;
    policy(&mut conn, t.org, None, Some(Enforcement::Loose), None, None).await;
    policy(
        &mut conn,
        t.org,
        Some(t.team),
        Some(Enforcement::Strict),
        None,
        None,
    )
    .await;
    let gate = gate(&pool).await;

    // Act
    let alice = admit(&gate, &identity(&pool, ALICE_KEY).await)
        .await
        .expect("alice");
    let bob = admit(&gate, &identity(&pool, "sk-garmr-bob").await)
        .await
        .expect("bob");

    // Assert
    assert_eq!(alice.enforcement, Enforcement::Strict, "the team's own");
    assert_eq!(
        bob.enforcement,
        Enforcement::Loose,
        "inherited from the org"
    );
}

#[sqlx::test]
async fn the_default_strategy_is_strict_and_counts_without_a_budget(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;

    // Act
    let admission = admit(&gate, &identity(&pool, ALICE_KEY).await)
        .await
        .expect("admitted");

    // Assert
    assert_eq!(admission.enforcement, Enforcement::Strict);
    let counters = count(&pool, "SELECT count(*) FROM spend_counters").await;
    assert_eq!(counters, 9, "kept current for a budget added later");
}

#[sqlx::test]
async fn a_developer_budget_wins_over_the_team_default(pool: PgPool) {
    // Arrange: the team default is too small; Alice's own budget isn't.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    let default = BudgetTarget::TeamDefaultDeveloper(t.team);
    budget(
        &mut conn,
        t.org,
        default,
        Period::Daily,
        Some(cost - 1),
        None,
    )
    .await;
    let who = identity(&pool, ALICE_KEY).await;
    let before = admit(&gate(&pool).await, &who).await;
    let own = BudgetTarget::Developer(t.membership);
    budget(&mut conn, t.org, own, Period::Daily, Some(cost * 2), None).await;

    // Act
    let after = admit(&gate(&pool).await, &who).await;

    // Assert
    assert_eq!(
        outcome(before),
        refused(BudgetScope::Developer, Period::Daily)
    );
    assert!(after.is_ok(), "{after:?}");
}

#[sqlx::test]
async fn a_repeated_request_id_is_held_once(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let (cost, tokens) = cost();

    // Act
    admit_as(&gate, &who, &id).await.expect("first");
    admit_as(&gate, &who, &id).await.expect("again");

    // Assert
    assert_eq!(spent_today(&pool, &who).await, Some((cost, tokens)));
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 1);
}

#[sqlx::test]
async fn alert_mode_lets_requests_through_and_flags_them(pool: PgPool) {
    // Arrange: both strategies, each over its limit, under the alert policy.
    let mut conn = conn(&pool).await;
    let strict = tenant(&mut conn, "strict", "sk-garmr-strict").await;
    let loose = tenant(&mut conn, "loose", "sk-garmr-loose").await;
    let (cost, _) = cost();
    for (t, enforcement) in [(strict, Enforcement::Strict), (loose, Enforcement::Loose)] {
        budget(
            &mut conn,
            t.org,
            BudgetTarget::Org,
            Period::Daily,
            Some(cost - 1),
            None,
        )
        .await;
        let alert = Some(BudgetExhausted::Alert);
        policy(&mut conn, t.org, None, Some(enforcement), alert, None).await;
    }
    let gate = gate(&pool).await;
    let loose_who = identity(&pool, "sk-garmr-loose").await;
    spend(&pool, &loose_who, cost, 0).await;

    // Act
    let strict_admission = admit(&gate, &identity(&pool, "sk-garmr-strict").await)
        .await
        .expect("strict");
    let loose_admission = admit(&gate, &loose_who).await.expect("loose");

    // Assert
    assert!(strict_admission.over_limit);
    assert!(loose_admission.over_limit);
    let flags: Vec<String> = sqlx::query_scalar("SELECT unnest(flags) FROM ledger_entries")
        .fetch_all(&pool)
        .await
        .expect("flags");
    assert_eq!(flags, ["over_limit"], "the strict reserve is flagged");
}

#[sqlx::test]
async fn raising_a_limit_keeps_the_spend_so_far(pool: PgPool) {
    // Arrange: room for one request, then a new version with room for three.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, tokens) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost * 3 / 2),
        None,
    )
    .await;
    let gate_before = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    admit(&gate_before, &who).await.expect("first");
    let refused_before = admit(&gate_before, &who).await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost * 3),
        None,
    )
    .await;

    // Act
    let after = admit(&gate(&pool).await, &who).await;

    // Assert
    assert_eq!(
        outcome(refused_before),
        refused(BudgetScope::Org, Period::Daily)
    );
    assert!(after.is_ok(), "{after:?}");
    assert_eq!(spent_today(&pool, &who).await, Some((cost * 2, tokens * 2)));
}

#[sqlx::test]
async fn an_unpriced_model_is_refused_only_under_the_block_policy(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let blocked = tenant(&mut conn, "blocked", "sk-garmr-blocked").await;
    tenant(&mut conn, "allowed", "sk-garmr-allowed").await;
    let block = Some(UnknownModel::Block);
    policy(&mut conn, blocked.org, None, None, None, block).await;
    let gate = gate(&pool).await;
    let facts = RequestFacts::parse(br#"{"model":"claude-from-the-future","max_tokens":10}"#)
        .expect("facts");
    let admit_unknown = async |who: Identity| {
        gate.admit(AdmitRequest {
            forwarded: false,
            alternates: &[],
            request_id: &RequestId::generate(),
            identity: &who,
            provider: garmr::provider::ANTHROPIC,
            facts: &AdmitFacts::from(facts.clone()),
            body_len: 60,
            started_at: UtcDateTime::now(),
        })
        .await
    };

    // Act
    let refused = admit_unknown(identity(&pool, "sk-garmr-blocked").await).await;
    let admitted = admit_unknown(identity(&pool, "sk-garmr-allowed").await).await;

    // Assert
    assert_eq!(outcome(refused), Err(AdmitError::ModelNotPriced));
    assert!(!admitted.expect("held at the dearest rates").model_listed);
}

#[sqlx::test]
async fn a_provider_without_a_price_book_is_refused_and_holds_nothing(pool: PgPool) {
    // Arrange: the default policy admits unknown models, but `ollama` has
    // no book at all, so nothing could price it.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let metrics = Arc::new(Metrics::new(false));
    let outage = Arc::new(Outage::new(64));
    outage.attach_metrics(Arc::clone(&metrics));
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    let gate = PgBudgetGate::new(
        PgStore::from_pool(pool.clone()),
        Arc::new(ControlCache::new(snapshot)),
        10,
        Duration::from_secs(5),
        outage,
    );
    let facts = RequestFacts::parse(body().as_bytes()).expect("facts");

    // Act
    let refused = gate
        .admit(AdmitRequest {
            forwarded: false,
            alternates: &[],
            request_id: &RequestId::generate(),
            identity: &who,
            provider: "ollama",
            facts: &AdmitFacts::from(facts.clone()),
            body_len: body().len(),
            started_at: UtcDateTime::now(),
        })
        .await;

    // Assert: refused, never admitted at $0, and counted as its own reason.
    assert_eq!(outcome(refused), Err(AdmitError::NoPriceBook));
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
    assert_eq!(spent_today(&pool, &who).await, None);
    let text = render(&metrics, &Gauges::default());
    assert!(
        text.contains("garmr_admission_refusals_total{reason=\"provider_not_priced\"} 1\n"),
        "{text}"
    );
    assert!(
        text.contains("garmr_admission_refusals_total{reason=\"model_not_priced\"} 0\n"),
        "{text}"
    );
}

#[sqlx::test]
async fn fifty_concurrent_reservations_across_two_teams_do_not_deadlock(pool: PgPool) {
    // Arrange: Alice in payments and Bob in search, under one org budget.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    bob_in_search(&mut conn, t, "sk-garmr-bob").await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost * 1000),
        None,
    )
    .await;
    let gate = Arc::new(gate(&pool).await);
    let people = [
        identity(&pool, ALICE_KEY).await,
        identity(&pool, "sk-garmr-bob").await,
    ];

    // Act
    let tasks: Vec<_> = (0..50)
        .map(|n| {
            let gate = Arc::clone(&gate);
            let who = people[n % 2].clone();
            tokio::spawn(async move { admit(&gate, &who).await })
        })
        .collect();
    for task in tasks {
        task.await.expect("task").expect("admitted");
    }

    // Assert
    let org_spent: i64 = sqlx::query_scalar(
        "SELECT spent_micros FROM spend_counters WHERE subject_kind = 'org' AND period = 'daily'",
    )
    .fetch_one(&pool)
    .await
    .expect("org counter");
    assert_eq!(org_spent, cost * 50);
}

#[sqlx::test]
async fn an_unreachable_store_is_unavailable_under_both_strategies(pool: PgPool) {
    // Arrange: gates whose counters are behind a closed pool.
    let mut conn = conn(&pool).await;
    let strict = tenant(&mut conn, "strict", "sk-garmr-strict").await;
    let loose = tenant(&mut conn, "loose", "sk-garmr-loose").await;
    policy(
        &mut conn,
        loose.org,
        None,
        Some(Enforcement::Loose),
        None,
        None,
    )
    .await;
    for t in [strict, loose] {
        budget(
            &mut conn,
            t.org,
            BudgetTarget::Org,
            Period::Daily,
            Some(1_000_000),
            None,
        )
        .await;
    }
    let closed = PgPoolOptions::new()
        .connect_with((*pool.connect_options()).clone())
        .await
        .expect("pool");
    closed.close().await;
    let gate = gate_on(&pool, PgStore::from_pool(closed)).await;

    // Act
    let by_strict = admit(&gate, &identity(&pool, "sk-garmr-strict").await).await;
    let by_loose = admit(&gate, &identity(&pool, "sk-garmr-loose").await).await;

    // Assert
    assert_eq!(outcome(by_strict), Err(AdmitError::StoreUnavailable));
    assert_eq!(outcome(by_loose), Err(AdmitError::StoreUnavailable));
}

#[sqlx::test]
async fn a_zero_limit_refuses_everything_under_both_strategies(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let strict = tenant(&mut conn, "strict", "sk-garmr-strict").await;
    let loose = tenant(&mut conn, "loose", "sk-garmr-loose").await;
    budget(
        &mut conn,
        strict.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(0),
        None,
    )
    .await;
    budget(
        &mut conn,
        loose.org,
        BudgetTarget::Org,
        Period::Daily,
        None,
        Some(0),
    )
    .await;
    policy(
        &mut conn,
        loose.org,
        None,
        Some(Enforcement::Loose),
        None,
        None,
    )
    .await;
    let gate = gate(&pool).await;

    // Act
    let by_strict = admit(&gate, &identity(&pool, "sk-garmr-strict").await).await;
    let by_loose = admit(&gate, &identity(&pool, "sk-garmr-loose").await).await;

    // Assert
    assert_eq!(outcome(by_strict), refused(BudgetScope::Org, Period::Daily));
    assert_eq!(outcome(by_loose), refused(BudgetScope::Org, Period::Daily));
}

#[sqlx::test]
async fn a_team_cannot_loosen_the_org_cap(pool: PgPool) {
    // Arrange: a strict, blocking org (the defaults) with a cap a micro-dollar
    // short; the team asks for loose and alert.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost - 1),
        None,
    )
    .await;
    let loosen = (Some(Enforcement::Loose), Some(BudgetExhausted::Alert));
    policy(&mut conn, t.org, Some(t.team), loosen.0, loosen.1, None).await;
    let gate = gate(&pool).await;

    // Act
    let result = admit(&gate, &identity(&pool, ALICE_KEY).await).await;

    // Assert
    assert_eq!(outcome(result), refused(BudgetScope::Org, Period::Daily));
}

#[sqlx::test]
async fn the_org_cap_follows_the_org_s_alert_while_a_team_can_still_block(pool: PgPool) {
    // Arrange: the org alerts; the team blocks its own budget.
    let mut conn = conn(&pool).await;
    let alerting = tenant(&mut conn, "alerting", "sk-garmr-alerting").await;
    let blocking = tenant(&mut conn, "blocking", "sk-garmr-blocking").await;
    let (cost, _) = cost();
    for t in [alerting, blocking] {
        let alert = Some(BudgetExhausted::Alert);
        policy(&mut conn, t.org, None, None, alert, None).await;
    }
    budget(
        &mut conn,
        alerting.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost - 1),
        None,
    )
    .await;
    let team_cap = BudgetTarget::Team(blocking.team);
    budget(
        &mut conn,
        blocking.org,
        team_cap,
        Period::Daily,
        Some(cost - 1),
        None,
    )
    .await;
    let block = Some(BudgetExhausted::Block);
    policy(
        &mut conn,
        blocking.org,
        Some(blocking.team),
        None,
        block,
        None,
    )
    .await;
    let gate = gate(&pool).await;

    // Act
    let over_org_cap = admit(&gate, &identity(&pool, "sk-garmr-alerting").await).await;
    let over_team_cap = admit(&gate, &identity(&pool, "sk-garmr-blocking").await).await;

    // Assert
    assert!(over_org_cap.expect("the org alerts").over_limit);
    assert_eq!(
        outcome(over_team_cap),
        refused(BudgetScope::Team, Period::Daily)
    );
}

#[sqlx::test]
async fn concurrent_requests_racing_a_limit_admit_exactly_what_fits(pool: PgPool) {
    // Arrange: room for exactly five requests; twenty arrive at once.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost * 5),
        None,
    )
    .await;
    let gate = Arc::new(gate(&pool).await);
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let gate = Arc::clone(&gate);
            let who = who.clone();
            tokio::spawn(async move { admit(&gate, &who).await })
        })
        .collect();
    let mut admitted = 0;
    for task in tasks {
        match task.await.expect("task") {
            Ok(_) => admitted += 1,
            Err(error) => assert_eq!(
                Err::<(), _>(error),
                refused(BudgetScope::Org, Period::Daily)
            ),
        }
    }

    // Assert
    assert_eq!(admitted, 5);
    let org_spent: i64 = sqlx::query_scalar(
        "SELECT spent_micros FROM spend_counters WHERE subject_kind = 'org' AND period = 'daily'",
    )
    .fetch_one(&pool)
    .await
    .expect("org counter");
    assert_eq!(org_spent, cost * 5);
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 5);
}

#[sqlx::test]
async fn a_locked_counter_times_out_as_unavailable_and_holds_nothing(pool: PgPool) {
    // Arrange: one request creates the counters; another session then holds
    // the org counter's lock. The outage policy is block.
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme", ALICE_KEY).await;
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: acme.org,
            team_id: None,
            on_store_unavailable: Some(StoreUnavailable::Block),
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: None,
            effective_from: None,
        },
    )
    .await
    .expect("policy");
    let who = identity(&pool, ALICE_KEY).await;
    let gate = gate_with(
        &pool,
        PgStore::from_pool(pool.clone()),
        Duration::from_millis(300),
    )
    .await;
    admit(&gate, &who).await.expect("first");
    let (cost, tokens) = cost();
    let mut blocker = pool.begin().await.expect("blocker");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_kind = 'org' FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("lock");

    // Act
    let started = std::time::Instant::now();
    let result = admit(&gate, &who).await;
    let waited = started.elapsed();
    blocker.rollback().await.expect("release");

    // Assert
    assert_eq!(outcome(result), Err(AdmitError::StoreUnavailable));
    assert!(waited < Duration::from_secs(2), "gave up in {waited:?}");
    assert_eq!(spent_today(&pool, &who).await, Some((cost, tokens)));
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 1);
}

#[sqlx::test]
async fn a_key_whose_org_the_gate_has_not_loaded_is_refused(pool: PgPool) {
    // Arrange: the gate's snapshot predates the org.
    let gate = gate(&pool).await;
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let result = admit(&gate, &who).await;

    // Assert
    assert_eq!(outcome(result), Err(AdmitError::StoreUnavailable));
}

#[sqlx::test]
async fn a_strict_admission_carries_what_is_left_after_its_hold_but_never_the_org_s(pool: PgPool) {
    // Arrange: org, team and developer budgets, three estimates spent on
    // each. The org cap is the tightest (nothing left after this hold).
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, tokens) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost * 4),
        None,
    )
    .await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Team(t.team),
        Period::Monthly,
        Some(cost * 30),
        Some(tokens * 30),
    )
    .await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(cost * 10),
        None,
    )
    .await;
    let who = identity(&pool, ALICE_KEY).await;
    spend(&pool, &who, cost * 3, tokens * 3).await;
    let gate = gate(&pool).await;

    // Act
    let view = admit(&gate, &who).await.expect("admitted").view;

    // Assert: what is left once this request's estimate is held.
    let left: Vec<_> = view
        .budgets
        .iter()
        .map(|b| {
            (
                b.scope,
                b.period,
                b.remaining_micros.map(Micros::get),
                b.remaining_tokens,
            )
        })
        .collect();
    let tokens_left = u64::try_from(tokens * 26).unwrap();
    assert_eq!(
        left,
        [
            (
                BudgetScope::Team,
                Period::Monthly,
                Some(cost * 26),
                Some(tokens_left)
            ),
            (BudgetScope::Developer, Period::Daily, Some(cost * 6), None),
        ]
    );
    assert_eq!(
        view.tightest_usd().map(|t| (t.scope, t.remaining.get())),
        Some((BudgetScope::Developer, cost * 6))
    );
    assert!(!view.over_limit);
}

#[sqlx::test]
async fn a_loose_admission_carries_what_is_left_without_holding_anything(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Team(t.team),
        Period::Daily,
        Some(cost * 10),
        None,
    )
    .await;
    policy(&mut conn, t.org, None, Some(Enforcement::Loose), None, None).await;
    let who = identity(&pool, ALICE_KEY).await;
    spend(&pool, &who, cost * 3, 0).await;
    let gate = gate(&pool).await;

    // Act
    let view = admit(&gate, &who).await.expect("admitted").view;

    // Assert
    assert_eq!(
        view.tightest_usd().map(|t| (t.scope, t.remaining.get())),
        Some((BudgetScope::Team, cost * 7))
    );
}

#[sqlx::test]
async fn an_admission_with_no_team_or_developer_budget_has_an_empty_view(pool: PgPool) {
    // Arrange: only an org cap.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cost, _) = cost();
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(cost * 10),
        None,
    )
    .await;
    let who = identity(&pool, ALICE_KEY).await;
    let gate = gate(&pool).await;

    // Act
    let view = admit(&gate, &who).await.expect("admitted").view;

    // Assert
    assert!(view.budgets.is_empty(), "{view:?}");
}

#[sqlx::test]
async fn remaining_reads_what_is_left_from_postgres_and_never_the_org_s(pool: PgPool) {
    // Arrange: $4 spent on every counter; the org cap is the tightest.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Org,
        Period::Daily,
        Some(5_000_000),
        None,
    )
    .await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Team(t.team),
        Period::Monthly,
        Some(50_000_000),
        None,
    )
    .await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(10_000_000),
        None,
    )
    .await;
    let who = identity(&pool, ALICE_KEY).await;
    spend(&pool, &who, 4_000_000, 0).await;
    let gate = gate(&pool).await;

    // Act
    let view = gate
        .remaining(&who, UtcDateTime::now())
        .await
        .expect("read");

    // Assert
    let left: Vec<_> = view
        .budgets
        .iter()
        .map(|b| (b.scope, b.period, b.remaining_micros.map(Micros::get)))
        .collect();
    assert_eq!(
        left,
        [
            (BudgetScope::Team, Period::Monthly, Some(46_000_000)),
            (BudgetScope::Developer, Period::Daily, Some(6_000_000)),
        ]
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM ledger_entries").await,
        0,
        "a read writes nothing"
    );
}

#[sqlx::test]
async fn remaining_for_an_org_the_gate_has_not_loaded_is_unavailable(pool: PgPool) {
    // Arrange: the gate's snapshot is taken before the org exists.
    let gate = gate(&pool).await;
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let result = gate.remaining(&who, UtcDateTime::now()).await;

    // Assert
    assert_eq!(result, Err(AdmitError::StoreUnavailable));
}

#[sqlx::test]
async fn refusals_are_counted_by_reason(pool: PgPool) {
    // Arrange: two gates sharing one outage state with metrics attached;
    // one loaded its snapshot before the org existed.
    let metrics = Arc::new(Metrics::new(false));
    let outage = Arc::new(Outage::new(64));
    outage.attach_metrics(Arc::clone(&metrics));
    let gate_with_outage = |cache: ControlCache| {
        PgBudgetGate::new(
            PgStore::from_pool(pool.clone()),
            Arc::new(cache),
            10,
            Duration::from_secs(5),
            Arc::clone(&outage),
        )
    };
    let load = || async {
        PgStore::from_pool(pool.clone())
            .load_snapshot(&catalog())
            .await
            .expect("snapshot")
    };
    let stale = gate_with_outage(ControlCache::new(load().await));
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(
        &mut conn,
        t.org,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(1),
        None,
    )
    .await;
    let current = gate_with_outage(ControlCache::new(load().await));
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let missing = admit(&stale, &who).await;
    let exhausted = admit(&current, &who).await;

    // Assert
    assert_eq!(outcome(missing), Err(AdmitError::StoreUnavailable));
    assert_eq!(
        outcome(exhausted),
        refused(BudgetScope::Developer, Period::Daily)
    );
    let text = render(&metrics, &Gauges::default());
    assert!(
        text.contains("garmr_admission_refusals_total{reason=\"org_missing\"} 1\n"),
        "{text}"
    );
    assert!(
        text.contains("garmr_admission_refusals_total{reason=\"budget_exhausted\"} 1\n"),
        "{text}"
    );
    assert!(
        text.contains("garmr_admission_refusals_total{reason=\"backlog\"} 0\n"),
        "{text}"
    );
}

#[sqlx::test]
async fn an_unpriced_model_refusal_is_counted(pool: PgPool) {
    // Arrange
    let metrics = Arc::new(Metrics::new(false));
    let outage = Arc::new(Outage::new(64));
    outage.attach_metrics(Arc::clone(&metrics));
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    policy(
        &mut conn,
        t.org,
        None,
        None,
        None,
        Some(UnknownModel::Block),
    )
    .await;
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    let gate = PgBudgetGate::new(
        PgStore::from_pool(pool.clone()),
        Arc::new(ControlCache::new(snapshot)),
        10,
        Duration::from_secs(5),
        outage,
    );
    let facts = RequestFacts::parse(br#"{"model":"claude-from-the-future","max_tokens":10}"#)
        .expect("facts");
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let refused = gate
        .admit(AdmitRequest {
            forwarded: false,
            alternates: &[],
            request_id: &RequestId::generate(),
            identity: &who,
            provider: garmr::provider::ANTHROPIC,
            facts: &AdmitFacts::from(facts.clone()),
            body_len: 60,
            started_at: UtcDateTime::now(),
        })
        .await;

    // Assert
    assert_eq!(outcome(refused), Err(AdmitError::ModelNotPriced));
    let text = render(&metrics, &Gauges::default());
    assert!(
        text.contains("garmr_admission_refusals_total{reason=\"model_not_priced\"} 1\n"),
        "{text}"
    );
}

// ---- The same cases against memory admission (ephemeral mode) ----

/// What one admission decided, comparable across gates: everything but
/// the price book and the clock.
fn decided(result: Result<Admission, AdmitError>) -> Result<String, AdmitError> {
    result.map(|admission| {
        format!(
            "{:?} held={} tokens={} listed={} over={} outage={} view={:?}",
            admission.enforcement,
            admission.held,
            admission.held_tokens,
            admission.model_listed,
            admission.over_limit,
            admission.during_outage,
            admission.view,
        )
    })
}

/// `who`'s next `times` admissions through `gate`.
async fn admit_times(
    gate: &dyn BudgetGate,
    who: &Identity,
    times: usize,
) -> Vec<Result<String, AdmitError>> {
    let facts = AdmitFacts::from(RequestFacts::parse(body().as_bytes()).expect("facts"));
    let mut outcomes = Vec::new();
    for _ in 0..times {
        let id = RequestId::generate();
        let result = gate
            .admit(AdmitRequest {
                forwarded: false,
                alternates: &[],
                request_id: &id,
                identity: who,
                provider: garmr::provider::ANTHROPIC,
                facts: &facts,
                body_len: body().len(),
                started_at: UtcDateTime::now(),
            })
            .await;
        outcomes.push(decided(result));
    }
    outcomes
}

/// Gives tenant `t` the budgets and policies of `case`.
async fn arrange_case(conn: &mut PgConnection, t: Tenant, case: &str) {
    let (cost, tokens) = cost();
    let developer = BudgetTarget::Developer(t.membership);
    match case {
        "developer-dollars" => {
            budget(
                conn,
                t.org,
                developer,
                Period::Daily,
                Some(cost * 5 / 2),
                None,
            )
            .await;
        }
        "team-tokens" => {
            let team = BudgetTarget::Team(t.team);
            budget(conn, t.org, team, Period::Weekly, None, Some(tokens * 2)).await;
        }
        "org-alert" => {
            budget(
                conn,
                t.org,
                BudgetTarget::Org,
                Period::Daily,
                Some(cost - 1),
                None,
            )
            .await;
            let alert = Some(BudgetExhausted::Alert);
            policy(conn, t.org, None, None, alert, None).await;
        }
        "loose-team" => {
            // A team can only tighten, so the org sets loose.
            let default = BudgetTarget::TeamDefaultDeveloper(t.team);
            budget(conn, t.org, default, Period::Daily, Some(1), None).await;
            let loose = Some(Enforcement::Loose);
            policy(conn, t.org, None, loose, None, None).await;
        }
        "zero" => {
            budget(conn, t.org, BudgetTarget::Org, Period::Daily, Some(0), None).await;
        }
        _ => {
            budget(conn, t.org, developer, Period::Monthly, Some(cost), None).await;
        }
    }
}

#[sqlx::test]
async fn memory_admission_decides_every_budget_case_as_postgres_does(pool: PgPool) {
    // Arrange: one tenant per case, all in one snapshot.
    let mut conn = conn(&pool).await;
    let cases = [
        "developer-dollars",
        "team-tokens",
        "org-alert",
        "loose-team",
        "zero",
        "monthly",
    ];
    for case in cases {
        let t = tenant(&mut conn, case, &format!("sk-garmr-{case}")).await;
        arrange_case(&mut conn, t, case).await;
    }
    let postgres = gate(&pool).await;
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    let (memory, _sink) = memory_store(Arc::new(ControlCache::new(snapshot)), 10);

    for case in cases {
        let who = identity(&pool, &format!("sk-garmr-{case}")).await;

        // Act
        let by_postgres = admit_times(&postgres, &who, 3).await;
        let by_memory = admit_times(&memory, &who, 3).await;

        // Assert
        assert_eq!(by_memory, by_postgres, "{case}");
        assert!(
            by_postgres.iter().any(Result::is_ok) || case == "zero",
            "{case}: {by_postgres:?}"
        );
    }
}

mod preview;
#[cfg(feature = "mcp")]
mod tool_calls;
