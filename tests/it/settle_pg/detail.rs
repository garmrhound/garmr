//! What a settle row keeps beyond the counts: the provider that served it
//! and its `usage_detail`, the same from the single writer and the batch
//! writer.

use std::{sync::Arc, time::Duration};

use garmr::{
    budget::{Admission, AdmitFacts, AdmitRequest, BudgetGate},
    control::ControlCache,
    identity::Identity,
    money::Micros,
    pricing::{Catalog, Catalogs, ConfiguredPrice},
    provider::openai::ChatFacts,
    record::UsageSink,
    request_id::RequestId,
    store::{PgBudgetGate, PgStore, ledger},
    usage::{OpenAiServiceTier, OpenAiUsage, Usage, UsageDetail},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::UtcDateTime;

use super::{
    ALICE_KEY, BATCHED, HOLD_FOR, completed, conn, count, fresh_outage, hold_counters, identity,
    spent_on, tenant,
};

pub(super) const OLLAMA: &str = "ollama";

fn price(input: &str, output: &str) -> ConfiguredPrice {
    ConfiguredPrice {
        input: Micros::parse_usd(input).expect("rate"),
        output: Micros::parse_usd(output).expect("rate"),
        context_window: 8_192,
        max_output: 1_024,
    }
}

/// `ollama`, priced in config: `llama` free, `big` at $5 in and $15 out,
/// and anything else at the free default.
pub(super) fn ollama_prices() -> Arc<Catalog> {
    let catalog = Catalog::configured(
        OLLAMA,
        [
            ("llama".to_owned(), price("0", "0")),
            ("big".to_owned(), price("5", "15")),
        ],
        Some(price("0", "0")),
        garmr::model_name::NameMatch::Exact,
    )
    .expect("configured prices");
    Arc::new(catalog)
}

pub(super) async fn ollama_gate(pool: &PgPool) -> PgBudgetGate {
    let catalogs = Catalogs::new([super::catalog(), ollama_prices()]);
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

async fn admit_chat(gate: &PgBudgetGate, who: &Identity, id: &RequestId, model: &str) -> Admission {
    let body = format!(r#"{{"model":"{model}","max_tokens":100,"messages":[]}}"#);
    let facts = ChatFacts::parse(body.as_bytes()).expect("facts");
    gate.admit(AdmitRequest {
        forwarded: false,
        alternates: &[],
        request_id: id,
        identity: who,
        provider: OLLAMA,
        facts: &AdmitFacts::from(facts),
        body_len: body.len(),
        started_at: UtcDateTime::now(),
    })
    .await
    .expect("admitted")
}

fn chat_usage(detail: OpenAiUsage) -> Usage {
    Usage {
        input_tokens: 40,
        output_tokens: 12,
        cache_read_tokens: 3,
        detail: UsageDetail::OpenAi(detail),
        ..Usage::OPENAI_ZERO
    }
}

/// One settle row, as stored.
#[derive(Debug, sqlx::FromRow)]
struct Row {
    provider: String,
    catalog_version: Option<String>,
    flags: Vec<String>,
    service_tier: Option<String>,
    web_search_requests: Option<i64>,
    detail: Option<String>,
}

impl Row {
    fn detail(&self) -> Option<Value> {
        self.detail
            .as_deref()
            .map(|text| serde_json::from_str(text).expect("JSON"))
    }
}

async fn settle_row(pool: &PgPool, id: &RequestId) -> Row {
    sqlx::query_as(
        "SELECT provider, catalog_version, flags, service_tier, web_search_requests,
                usage_detail::text AS detail
         FROM ledger_entries WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await
    .expect("settle row")
}

/// Admits `model` on `ollama`, then settles it as answered by
/// `response_model` with `usage`, through the real sink and writer.
async fn settle_chat(pool: &PgPool, model: &str, response_model: &str, usage: Usage) -> Row {
    let mut conn = conn(pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = ollama_gate(pool).await;
    let who = identity(pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let ticket = admit_chat(&gate, &who, &id, model).await;
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());
    let record = garmr::record::UsageRecord {
        provider: Some(OLLAMA.into()),
        model: Some(model.into()),
        alias: None,
        response_model: Some(response_model.into()),
        ..completed(&who, &id, ticket, usage)
    };
    sink.record(record);
    writer.finish(Duration::from_secs(5)).await;
    settle_row(pool, &id).await
}

#[sqlx::test]
async fn a_free_self_hosted_settle_row_has_its_provider_and_configured_free(pool: PgPool) {
    // Arrange
    let usage = chat_usage(OpenAiUsage {
        reasoning_tokens: 3,
        service_tier: Some(OpenAiServiceTier::Default),
        ..OpenAiUsage::ZERO
    });

    // Act
    let row = settle_chat(&pool, "llama", "llama", usage).await;

    // Assert
    assert_eq!(row.provider, OLLAMA);
    assert_eq!(row.catalog_version.as_deref(), Some("config"));
    assert_eq!(
        row.detail(),
        Some(json!({
            "reasoning_tokens": 3,
            "audio_input_tokens": 0,
            "audio_output_tokens": 0,
            "service_tier": "default",
            "configured_free": true,
        }))
    );
    // Anthropic's own columns stay empty for another format.
    assert_eq!(row.service_tier, None);
    assert_eq!(row.web_search_requests, None);
}

#[sqlx::test]
async fn an_assumed_model_and_unreported_output_are_in_the_detail(pool: PgPool) {
    // Arrange: `big` asked for, an unlisted model answered, and a total
    // above prompt + completion.
    let usage = chat_usage(OpenAiUsage {
        unreported_output_tokens: 5,
        ..OpenAiUsage::ZERO
    });

    // Act
    let row = settle_chat(&pool, "big", "big:latest", usage).await;

    // Assert: big's rates, so not free; no tier reported, so none written.
    assert_eq!(row.provider, OLLAMA);
    assert!(row.flags.contains(&"assumed_model".to_owned()), "{row:?}");
    assert_eq!(
        row.detail(),
        Some(json!({
            "reasoning_tokens": 0,
            "audio_input_tokens": 0,
            "audio_output_tokens": 0,
            "unreported_output_tokens": 5,
            "assumed_model": true,
        }))
    );
}

#[sqlx::test]
async fn an_anthropic_settle_row_keeps_no_usage_detail(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = super::gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let ticket = super::admit_at(&gate, &who, &id, UtcDateTime::now())
        .await
        .expect("admitted");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());

    // Act
    sink.record(completed(&who, &id, ticket, super::usage(40, 12)));
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let row = settle_row(&pool, &id).await;
    assert_eq!(row.provider, "anthropic");
    assert_eq!(row.detail, None);
}

#[sqlx::test]
async fn the_batch_writer_and_the_single_writer_write_identical_rows(pool: PgPool) {
    // Arrange: identical settlements, the first written alone, the rest
    // queued behind held counters so they go in batches.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = ollama_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let usage = chat_usage(OpenAiUsage {
        reasoning_tokens: 2,
        audio_output_tokens: 0,
        unreported_output_tokens: 1,
        service_tier: Some(OpenAiServiceTier::Flex),
        ..OpenAiUsage::ZERO
    });
    let settle =
        |id: RequestId, ticket: Admission, who: &Arc<Identity>| garmr::record::UsageRecord {
            provider: Some(OLLAMA.into()),
            model: Some("big".into()),
            alias: None,
            response_model: Some("big:latest".into()),
            ..completed(who, &id, ticket, usage)
        };
    let mut tickets = Vec::new();
    for _ in 0..=BATCHED {
        let id = RequestId::generate();
        let ticket = admit_chat(&gate, &who, &id, "big").await;
        tickets.push((id, ticket));
    }
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());
    let (first_id, first) = tickets.remove(0);
    let started = UtcDateTime::now();

    // Act
    sink.record(settle(first_id.clone(), first, &who));
    let alone = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    while count(&pool, alone).await == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let held = hold_counters(&pool, &who).await;
    for (id, ticket) in tickets {
        sink.record(settle(id, ticket, &who));
    }
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert: every settle row is the same but for its ID and write time
    // (and `started_at`, each admission's own clock).
    let distinct = count(
        &pool,
        "SELECT count(DISTINCT to_jsonb(l) - 'request_id' - 'at' - 'started_at')
         FROM ledger_entries l WHERE kind = 'settle'",
    )
    .await;
    assert_eq!(distinct, 1, "settle rows differ between the writers");
    let settles = count(&pool, alone).await;
    assert_eq!(settles, BATCHED as i64 + 1);
    let transactions = count(
        &pool,
        "SELECT count(DISTINCT at) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await;
    assert!(
        transactions < BATCHED as i64 / 2,
        "{transactions} transactions: no batch was written"
    );
    let first = settle_row(&pool, &first_id).await;
    assert!(
        first
            .detail()
            .is_some_and(|d| d["assumed_model"] == json!(true))
    );
    assert!(spent_on(&pool, &who, started).await.is_some());
}
