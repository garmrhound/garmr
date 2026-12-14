//! An alias that fell back (5a slice 5, part 3c) in the ledger: the strict
//! hold is taken once, at the dearest target, under the first target's
//! provider; the request settles once, priced by the book of the target
//! that answered and under its provider; the counters move by what was
//! settled, alone or batched. A failed attempt writes no row of its own.

use std::{sync::Arc, time::Duration};

use garmr::{
    budget::{Admission, AdmitFacts, AdmitRequest, Alternate, BudgetGate},
    control::ControlCache,
    identity::Identity,
    money::Micros,
    pricing::{Catalog, Catalogs, ConfiguredPrice, Priced},
    provider::openai::ChatFacts,
    record::{UsageRecord, UsageSink},
    request_id::RequestId,
    store::{PgBudgetGate, PgStore, ledger},
    usage::Usage,
};
use sqlx::PgPool;
use time::UtcDateTime;

use super::{
    ALICE_KEY, BATCHED, HOLD_FOR, completed, conn, count,
    far_zone::{claimed_zone, far, member_key, reserve_of},
    fresh_outage, hold_counters, identity, loose, spent_on, tenant,
};

/// The alias's first target: dear.
const FIRST: &str = "vllm";
const FIRST_MODEL: &str = "big";
/// Its second: cheap. The request falls back to it.
const SECOND: &str = "ollama";
const SECOND_MODEL: &str = "small";
/// A third target, priced between the two: an alias of all three falls
/// back twice and is answered here.
const THIRD: &str = "tgi";
const THIRD_MODEL: &str = "mid";

fn price(input: &str, output: &str) -> ConfiguredPrice {
    ConfiguredPrice {
        input: Micros::parse_usd(input).expect("rate"),
        output: Micros::parse_usd(output).expect("rate"),
        context_window: 8_192,
        max_output: 1_024,
    }
}

fn configured(provider: &str, model: &str, input: &str, output: &str) -> Arc<Catalog> {
    let catalog = Catalog::configured(
        provider,
        [(model.to_owned(), price(input, output))],
        None,
        garmr::model_name::NameMatch::Exact,
    )
    .expect("configured prices");
    Arc::new(catalog)
}

async fn gate(pool: &PgPool) -> PgBudgetGate {
    let catalogs = Catalogs::new([
        super::catalog(),
        configured(FIRST, FIRST_MODEL, "5", "15"),
        configured(SECOND, SECOND_MODEL, "1", "2"),
        configured(THIRD, THIRD_MODEL, "2", "4"),
    ]);
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(catalogs)
        .await
        .expect("snapshot");
    PgBudgetGate::new(
        PgStore::from_pool(pool.clone()),
        Arc::new(ControlCache::new(snapshot)),
        10,
        Duration::from_secs(5),
        fresh_outage(),
    )
}

fn facts(model: &str) -> (AdmitFacts, usize) {
    let body = format!(r#"{{"model":"{model}","max_tokens":100,"messages":[]}}"#);
    let facts = ChatFacts::parse(body.as_bytes()).expect("facts");
    (AdmitFacts::from(facts), body.len())
}

/// Admits the alias `[vllm:big, ollama:small]` strictly, as the route
/// phase asks: aimed at the first target, the second as an alternate.
async fn admit_alias(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
    at: UtcDateTime,
) -> Admission {
    let (first, body_len) = facts(FIRST_MODEL);
    let alternates = [Alternate {
        provider: SECOND.to_owned(),
        facts: facts(SECOND_MODEL).0,
    }];
    gate.admit(AdmitRequest {
        forwarded: false,
        alternates: &alternates,
        request_id: id,
        identity: who,
        provider: FIRST,
        facts: &first,
        body_len,
        started_at: at,
    })
    .await
    .expect("admitted")
}

fn chat_usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::OPENAI_ZERO
    }
}

/// The record of a request the second target answered: the ticket moved
/// to it, as `UsageRecorder::fall_back` moves it.
fn answered_by_second(
    who: &Arc<Identity>,
    id: &RequestId,
    ticket: Admission,
    usage: Usage,
) -> UsageRecord {
    let moved = ticket.fall_back(0).expect("the second target is priced");
    UsageRecord {
        provider: Some(SECOND.into()),
        model: Some(SECOND_MODEL.into()),
        alias: Some("chat".into()),
        response_model: Some(SECOND_MODEL.into()),
        ..completed(who, id, moved, usage)
    }
}

/// What `usage` costs at the second target, by its own book.
fn at_second(ticket: &Admission, usage: &Usage) -> i64 {
    let moved = ticket.fall_back(0).expect("priced");
    match moved
        .prices
        .as_ref()
        .expect("book")
        .price(Some(SECOND_MODEL), usage, moved.started_at)
    {
        Priced::Cost { amount, .. } => amount.get(),
        Priced::Unpriced(why) => panic!("unpriced: {why:?}"),
    }
}

/// `(kind, provider, amount)` of each of `id`'s ledger rows, reserve first.
async fn rows(pool: &PgPool, id: &RequestId) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT kind, provider, amount_micros FROM ledger_entries
         WHERE request_id = $1 ORDER BY kind = 'settle', at",
    )
    .bind(id.as_str())
    .fetch_all(pool)
    .await
    .expect("rows")
}

#[sqlx::test]
async fn a_fallen_back_alias_reserves_under_its_first_target_and_settles_under_the_one_that_answered(
    pool: PgPool,
) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let ticket = admit_alias(&gate, &who, &id, now).await;
    let held = ticket.held.get();
    let used = chat_usage(40, 12);
    let cost = at_second(&ticket, &used);
    assert!(held > cost, "held at the dearer first target");
    assert_eq!(
        held,
        ticket.estimated_cost.get(),
        "the hold is the first (dearest) target's reservation"
    );
    assert_eq!(spent_on(&pool, &who, now).await.map(|(m, _)| m), Some(held));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(answered_by_second(&who, &id, ticket, used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: one reserve and one settle, nothing for the failed attempt;
    // the counter holds what the second target's book says, and the rest
    // of the hold is released.
    assert_eq!(
        rows(&pool, &id).await,
        vec![
            ("reserve".into(), FIRST.into(), held),
            ("settle".into(), SECOND.into(), cost),
        ]
    );
    assert_eq!(spent_on(&pool, &who, now).await, Some((cost, 52)));
}

#[sqlx::test]
async fn fallen_back_aliases_settled_in_one_batch_move_the_counters_by_their_sum(pool: PgPool) {
    // Arrange: requests that fell back, written together by the batch
    // writer while the counters are held.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut tickets = Vec::new();
    for _ in 0..BATCHED {
        let id = RequestId::generate();
        let ticket = admit_alias(&gate, &who, &id, now).await;
        tickets.push((id, ticket));
    }
    let cost = at_second(&tickets[0].1, &chat_usage(40, 12));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());
    let locked = hold_counters(&pool, &who).await;

    // Act
    for (id, ticket) in tickets {
        sink.record(answered_by_second(&who, &id, ticket, chat_usage(40, 12)));
    }
    tokio::time::sleep(HOLD_FOR).await;
    locked.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let settled =
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle' AND provider = 'ollama'";
    assert_eq!(count(&pool, settled).await, BATCHED as i64);
    let reserved =
        "SELECT count(*) FROM ledger_entries WHERE kind = 'reserve' AND provider = 'vllm'";
    assert_eq!(count(&pool, reserved).await, BATCHED as i64);
    assert_eq!(
        spent_on(&pool, &who, now).await,
        Some((cost * BATCHED as i64, 52 * BATCHED as i64))
    );
}

#[sqlx::test]
async fn a_loose_alias_that_fell_back_writes_reserve_and_settle_under_the_answering_provider(
    pool: PgPool,
) {
    // Arrange: loose holds nothing at admission; its zero reserve is
    // written beside the settle, from the ticket after the fallback.
    let mut conn = conn(&pool).await;
    let tenant = tenant(&mut conn, "acme", ALICE_KEY).await;
    loose(&pool, tenant.org).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let ticket = admit_alias(&gate, &who, &id, now).await;
    assert_eq!(ticket.enforcement, garmr::policy::Enforcement::Loose);
    let used = chat_usage(40, 12);
    let cost = at_second(&ticket, &used);
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(answered_by_second(&who, &id, ticket, used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    assert_eq!(
        rows(&pool, &id).await,
        vec![
            ("reserve".into(), SECOND.into(), 0),
            ("settle".into(), SECOND.into(), cost),
        ]
    );
    assert_eq!(spent_on(&pool, &who, now).await, Some((cost, 52)));
}

#[sqlx::test]
async fn an_alias_that_fell_back_twice_settles_under_the_third_target_at_its_book(pool: PgPool) {
    // Arrange: `[vllm:big, ollama:small, tgi:mid]`, held at the dearest
    // (the first); the first two failed, so the ticket moves to the third
    // (alternate 1), as `UsageRecorder::fall_back` moves it. The schema no
    // longer checks a settle's provider against its reserve's (migration
    // 0008), so this pins that the writer names the one that answered and
    // prices by its book, not the second's (3c-ii-a's review MEDIUM).
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let (first, body_len) = facts(FIRST_MODEL);
    let alternates = [
        Alternate {
            provider: SECOND.to_owned(),
            facts: facts(SECOND_MODEL).0,
        },
        Alternate {
            provider: THIRD.to_owned(),
            facts: facts(THIRD_MODEL).0,
        },
    ];
    let ticket = gate
        .admit(AdmitRequest {
            forwarded: false,
            alternates: &alternates,
            request_id: &id,
            identity: &who,
            provider: FIRST,
            facts: &first,
            body_len,
            started_at: now,
        })
        .await
        .expect("admitted");
    let held = ticket.held.get();
    let used = chat_usage(40, 12);
    let third = ticket.fall_back(1).expect("the third target is priced");
    let cost = match third
        .prices
        .as_ref()
        .expect("book")
        .price(Some(THIRD_MODEL), &used, now)
    {
        Priced::Cost { amount, .. } => amount.get(),
        Priced::Unpriced(why) => panic!("unpriced: {why:?}"),
    };
    assert_ne!(cost, at_second(&ticket, &used), "the two books differ");
    assert!(held > cost);
    let record = UsageRecord {
        provider: Some(THIRD.into()),
        model: Some(THIRD_MODEL.into()),
        alias: Some("chat".into()),
        response_model: Some(THIRD_MODEL.into()),
        ..completed(&who, &id, third, used)
    };
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(record);
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: still one reserve and one settle; the settle is the third
    // target's, at its own book, and the rest of the hold is released.
    assert_eq!(
        rows(&pool, &id).await,
        vec![
            ("reserve".into(), FIRST.into(), held),
            ("settle".into(), THIRD.into(), cost),
        ]
    );
    assert_eq!(spent_on(&pool, &who, now).await, Some((cost, 52)));
}

#[sqlx::test]
async fn a_far_zone_alias_that_fell_back_writes_its_hold_and_settle_under_the_answering_provider(
    pool: PgPool,
) {
    // Arrange: an alias ticket admitted from memory in strict's far zone
    // (Postgres held nothing for it), held at the dearest target, that
    // fell back to the second. Its `reserve` is written with its settle,
    // from the ticket after the fallback; the far zone's hold leaves
    // memory only once that commits.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let base = admit_alias(&gate, &who, &RequestId::generate(), now).await;
    let base_held = base.held.get();
    let key = member_key(&who, now);
    let zone = claimed_zone(key);
    let id = RequestId::generate();
    let ticket = far(&zone, key, &id, &base);
    let used = chat_usage(40, 12);
    let cost = at_second(&ticket, &used);
    assert!(ticket.held.get() > cost, "held at the dearer first target");
    let outage = fresh_outage();
    outage
        .attach_far_zone(Arc::clone(&zone))
        .expect("one far zone");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, outage);

    // Act
    sink.record(answered_by_second(&who, &id, ticket.clone(), used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: one reserve (the dearest hold, flagged far zone) and one
    // settle, both under the provider that answered, at its book; the
    // counters move by the final amount, not final − held; memory's hold
    // is gone.
    assert_eq!(
        rows(&pool, &id).await,
        vec![
            ("reserve".into(), SECOND.into(), ticket.held.get()),
            ("settle".into(), SECOND.into(), cost),
        ]
    );
    let (amount, tokens, enforcement, flags) = reserve_of(&pool, &id).await;
    assert_eq!(
        (amount, enforcement.as_str(), flags),
        (
            ticket.held.get(),
            "strict",
            vec![garmr::store::FAR_ZONE_FLAG.to_owned()]
        )
    );
    assert_eq!(tokens, i64::try_from(ticket.held_tokens).expect("tokens"));
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, base_held + cost);
    assert_eq!(zone.held(key), garmr::store::Held::default());
}
