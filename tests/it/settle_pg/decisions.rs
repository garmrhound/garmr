//! The decision store (milestone 5a slice 5): each request's per-phase
//! decisions, stored best-effort beside the ledger and never in its way.

use garmr::{
    error::ReasonCode,
    metrics::Metrics,
    record::{
        DecisionRow,
        outbox::{Completed, Consumer, Outbox},
    },
    store::{DecisionTiming, decision_store, decision_store_with_timing},
};
use sqlx::postgres::PgPoolOptions;

use super::*;

/// A request's decisions as the kernel would record them.
fn decided() -> Vec<DecisionRow> {
    let at = UtcDateTime::now();
    let row = |phase, outcome, status| DecisionRow {
        phase,
        outcome,
        provider: Some("anthropic".to_owned()),
        reason: None,
        status,
        alias: None,
        callout: None,
        callout_reason: None,
        at,
    };
    vec![
        row("read", "accepted", None),
        row("route", "routed", None),
        row("admit", "admitted", None),
        row("send", "answered", Some(200)),
    ]
}

/// A record with no admission (nothing to settle) carrying `decisions`.
fn refused_record(who: &Arc<Identity>, decisions: Vec<DecisionRow>) -> (RequestId, UsageRecord) {
    let id = RequestId::generate();
    let record = UsageRecord {
        admission: None,
        status: Some(StatusCode::FORBIDDEN),
        upstream_status: None,
        usage: None,
        outcome: None,
        body_end: None,
        response_model: None,
        decisions,
        ..completed_shape(who, &id)
    };
    (id, record)
}

/// `completed`'s fields without an admission.
fn completed_shape(who: &Arc<Identity>, id: &RequestId) -> UsageRecord {
    UsageRecord {
        request_id: id.as_str().to_owned(),
        identity: Arc::clone(who),
        provider: Some("anthropic".into()),
        model: Some(MODEL.into()),
        alias: None,
        response_model: None,
        status: None,
        upstream_status: None,
        stream: false,
        usage: None,
        outcome: None,
        body_end: None,
        usage_uncertain: false,
        latency: Duration::from_millis(5),
        admission: None,
        upstream_request_id: None,
        decisions: Vec::new(),
        #[cfg(feature = "mcp")]
        tool_call_outcome: None,
    }
}

/// The stored decisions of `id`, if any.
async fn stored(pool: &PgPool, id: &RequestId) -> Option<serde_json::Value> {
    sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT decisions FROM request_decisions WHERE request_id = $1",
    )
    .bind(id.as_str())
    .fetch_optional(pool)
    .await
    .expect("read")
}

/// Waits until `id` has a row, or 5 s.
async fn stored_soon(pool: &PgPool, id: &RequestId) -> Option<serde_json::Value> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(found) = stored(pool, id).await {
            return Some(found);
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A store whose every write fails: its database doesn't exist. (The
/// decision store opens a pool of its own from the store's connect
/// options, so a closed pool would not do.)
fn unreachable(pool: &PgPool) -> PgStore {
    let options = (*pool.connect_options())
        .clone()
        .database("garmr_no_such_database");
    PgStore::from_pool(
        PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options),
    )
}

fn dropped(metrics: &Metrics, reason: &str) -> u64 {
    let text = garmr::metrics::render(metrics, &garmr::metrics::Gauges::default());
    let prefix = format!("garmr_decision_records_dropped_total{{reason=\"{reason}\"}} ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|value| value.parse().ok())
        .expect("the counter is written")
}

#[sqlx::test]
async fn a_requests_decisions_are_stored_by_its_id_in_phase_order(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (sink, _writer) = decision_store(&PgStore::from_pool(pool.clone()), 16, None);
    let (id, record) = refused_record(&who, decided());

    // Act
    sink.consume(&Completed::model_call(record));

    // Assert
    let stored = stored_soon(&pool, &id).await.expect("stored");
    let phases: Vec<_> = stored
        .as_array()
        .expect("an array")
        .iter()
        .map(|row| (row["phase"].clone(), row["outcome"].clone()))
        .collect();
    assert_eq!(
        phases,
        [
            ("read".into(), "accepted".into()),
            ("route".into(), "routed".into()),
            ("admit".into(), "admitted".into()),
            ("send".into(), "answered".into()),
        ]
    );
    assert_eq!(stored[3]["upstream_status"], 200);
    assert_eq!(stored[0]["provider"], "anthropic");
}

#[sqlx::test]
async fn a_refusals_reason_is_stored_as_its_code(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (sink, _writer) = decision_store(&PgStore::from_pool(pool.clone()), 16, None);
    let mut rows = decided();
    rows.truncate(3);
    rows[2].outcome = "refused";
    rows[2].reason = Some(ReasonCode::BudgetExhausted);
    let (id, record) = refused_record(&who, rows);

    // Act
    sink.consume(&Completed::model_call(record));

    // Assert
    let stored = stored_soon(&pool, &id).await.expect("stored");
    assert_eq!(stored[2]["reason"], "budget_exhausted");
}

#[sqlx::test]
async fn a_full_queue_drops_and_counts_and_never_waits(pool: PgPool) {
    // Arrange: a writer that can never write (no such database), so
    // the one-entry queue stays full once the writer holds its first.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let metrics = Arc::new(Metrics::new(false));
    let (sink, _writer) = decision_store(&unreachable(&pool), 1, Some(Arc::clone(&metrics)));

    // Act: many more than the queue holds, delivered at once.
    let started = std::time::Instant::now();
    for _ in 0..50 {
        let (_, record) = refused_record(&who, decided());
        sink.consume(&Completed::model_call(record));
    }
    let took = started.elapsed();

    // Assert: most were dropped as queue_full, and delivering never waited.
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert!(
        dropped(&metrics, "queue_full") >= 48,
        "{}",
        dropped(&metrics, "queue_full")
    );
}

#[sqlx::test]
async fn a_failing_decision_write_never_touches_the_settlement(pool: PgPool) {
    // Arrange: the ledger on the live database, the decision store on a
    // database that doesn't exist, both behind one outbox as main builds it.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let (ledger_sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());
    let metrics = Arc::new(Metrics::new(false));
    let (decision_sink, _decisions) =
        decision_store(&unreachable(&pool), 16, Some(Arc::clone(&metrics)));
    let outbox = Outbox::gateway(None, Arc::new(ledger_sink)).then(Arc::new(decision_sink));
    let mut record = completed(&who, &id, admission, used);
    record.decisions = decided();

    // Act
    outbox.record(record);
    drop(outbox);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: the settlement is written as if no decisions existed, and the
    // decisions' failure is counted.
    assert_eq!(spent_on(&pool, &who, now).await, Some((cost, 52)));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while dropped(&metrics, "write_failed") == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "never counted: queue_full {}",
            dropped(&metrics, "queue_full")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(dropped(&metrics, "write_failed"), 1);
    assert_eq!(stored(&pool, &id).await, None);
}

#[sqlx::test]
async fn a_request_with_no_decisions_stores_nothing(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (sink, _writer) = decision_store(&PgStore::from_pool(pool.clone()), 16, None);
    let (none, empty) = refused_record(&who, Vec::new());
    let (some, record) = refused_record(&who, decided());

    // Act: the second, written after the first, marks when both are done.
    sink.consume(&Completed::model_call(empty));
    sink.consume(&Completed::model_call(record));

    // Assert
    assert!(stored_soon(&pool, &some).await.is_some());
    assert_eq!(stored(&pool, &none).await, None);
}

#[sqlx::test]
async fn a_request_already_stored_keeps_its_first_row_and_the_batch_still_lands(pool: PgPool) {
    // Arrange: one request's row already there, then it and a new one
    // queued together.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (first, record) = refused_record(&who, decided());
    sqlx::query("INSERT INTO request_decisions (request_id, decisions) VALUES ($1, '[]')")
        .bind(first.as_str())
        .execute(&pool)
        .await
        .expect("first row");
    let (second, other) = refused_record(&who, decided());
    let (sink, _writer) = decision_store(&PgStore::from_pool(pool.clone()), 16, None);

    // Act
    sink.consume(&Completed::model_call(record));
    sink.consume(&Completed::model_call(other));

    // Assert
    assert!(stored_soon(&pool, &second).await.is_some());
    assert_eq!(stored(&pool, &first).await, Some(serde_json::json!([])));
}

#[sqlx::test]
async fn requests_finishing_a_few_milliseconds_apart_are_written_in_one_statement(pool: PgPool) {
    // Arrange: five requests ending 2 ms apart, as under steady load, where
    // a writer that never waits would commit one row at a time (and one
    // WAL flush each, beside the ledger's).
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    // A linger far longer than the gaps, so the test never depends on the
    // machine keeping 2 ms gaps inside production's 50 ms.
    let (sink, _writer) = decision_store_with_timing(
        &PgStore::from_pool(pool.clone()),
        16,
        None,
        DecisionTiming {
            linger: Duration::from_secs(1),
        },
    );
    let mut ids = Vec::new();

    // Act
    for _ in 0..5 {
        let (id, record) = refused_record(&who, decided());
        sink.consume(&Completed::model_call(record));
        ids.push(id);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    // Assert: every row stored, all by one transaction.
    for id in &ids {
        stored_soon(&pool, id).await.expect("stored");
    }
    let transactions: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT xmin::text) FROM request_decisions")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(transactions, 1);
}

#[sqlx::test]
async fn finish_writes_what_is_queued_at_once_without_waiting_out_the_linger(pool: PgPool) {
    // Arrange: a writer that would gather for a minute, holding three
    // requests' decisions when shutdown comes.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (sink, writer) = decision_store_with_timing(
        &PgStore::from_pool(pool.clone()),
        16,
        None,
        DecisionTiming {
            linger: Duration::from_secs(60),
        },
    );
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (id, record) = refused_record(&who, decided());
        sink.consume(&Completed::model_call(record));
        ids.push(id);
    }

    // Act
    let started = std::time::Instant::now();
    writer.finish(Duration::from_secs(5)).await;
    let took = started.elapsed();

    // Assert: every row is there the moment `finish` returns, well inside
    // its budget.
    assert!(took < Duration::from_secs(4), "{took:?}");
    for id in &ids {
        assert!(stored(&pool, id).await.is_some(), "stored by finish");
    }
}

#[sqlx::test]
async fn finish_returns_within_its_budget_when_the_database_never_answers(pool: PgPool) {
    // Arrange: a "database" that accepts connections and never answers, so
    // the insert hangs. A 1 ms linger, so the first two rows' insert is
    // already under way (up to 4.5 s on its own) when shutdown comes, and a
    // third row waits in the queue behind it.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = silent.local_addr().expect("addr").port();
    let held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            open.push(socket);
        }
    });
    let options = (*pool.connect_options()).clone().port(port);
    let hanging = PgStore::from_pool(PgPoolOptions::new().connect_lazy_with(options));
    let metrics = Arc::new(Metrics::new(false));
    let (sink, writer) = decision_store_with_timing(
        &hanging,
        16,
        Some(Arc::clone(&metrics)),
        DecisionTiming {
            linger: Duration::from_millis(1),
        },
    );
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let who = identity(&pool, ALICE_KEY).await;
    for _ in 0..2 {
        let (_, record) = refused_record(&who, decided());
        sink.consume(&Completed::model_call(record));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_, record) = refused_record(&who, decided());
    sink.consume(&Completed::model_call(record));

    // Act
    let started = std::time::Instant::now();
    writer.finish(Duration::from_millis(400)).await;
    let took = started.elapsed();

    // Assert: back within its budget (plus scheduling slack), and all three
    // rows it could not write, in flight or queued, are counted, not
    // silently gone with an aborted task.
    assert!(took < Duration::from_millis(900), "{took:?}");
    let lost = dropped(&metrics, "write_failed") + dropped(&metrics, "writer_stopped");
    assert_eq!(lost, 3);
    held.abort();
}
