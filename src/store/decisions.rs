//! The decision store (5a slice 5): each request's per-phase decisions,
//! kept in `request_decisions` for `GET /admin/v1/requests/{id}`.
//!
//! Best-effort by design (Product's conditions on decision
//! engineering-20261209-decision-lookup-store): [`DecisionSink`], the
//! outbox's last consumer, only `try_send`s into a bounded queue of its
//! own, and one writer task on a one-connection pool of its own inserts
//! what is queued, up to [`BATCH`] rows in one statement. Nothing here
//! shares the ledger's queue, pool, connection or transaction, so a slow or
//! failing insert can never delay, roll back or reorder a settlement. A full
//! queue or a failed insert drops those rows and counts them
//! (`garmr_decision_records_dropped_total`); nothing retries, buffers
//! through an outage or waits at shutdown, so a row can be missing.

use std::{sync::Arc, time::Duration};

use sqlx::{PgPool, postgres::PgPoolOptions};
use time::format_description::well_known::Rfc3339;
use tokio::{
    sync::mpsc::{self, error::TrySendError},
    task::JoinHandle,
};

use super::PgStore;
use crate::{
    metrics::{DecisionDrop, Metrics},
    record::{
        DecisionRow,
        outbox::{Completed, Consumer},
    },
};

/// Requests waiting to have their decisions written. Rows are a few
/// hundred bytes; past this the newest are dropped and counted.
pub const DECISION_QUEUE_ENTRIES: usize = 16_384;
/// The most requests written in one statement.
pub const BATCH: usize = 100;
/// How long one insert may take, server-side and client-side.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// A request has a handful of phases; more than this is a bug, and is cut
/// rather than let one oversized row fail its whole batch.
const MAX_ROWS_PER_REQUEST: usize = 32;

/// One request's decisions, ready to insert.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    request_id: String,
    /// A JSON array, one object per phase.
    decisions: String,
}

/// The outbox's decision consumer: queues each request's decisions for the
/// writer, never waiting.
pub struct DecisionSink {
    queue: mpsc::Sender<Pending>,
    metrics: Option<Arc<Metrics>>,
}

impl DecisionSink {
    fn dropped(&self, reason: DecisionDrop) {
        if let Some(metrics) = &self.metrics {
            metrics.decisions_dropped(reason, 1);
        }
    }
}

impl Consumer for DecisionSink {
    fn name(&self) -> &'static str {
        "decisions"
    }

    fn consume(&self, event: &Completed) {
        let record = event.record();
        // A request no phase decided on (none today) has nothing to keep;
        // an ID not of the gateway's shape would fail its whole batch.
        if record.decisions.is_empty() || !is_request_id(&record.request_id) {
            return;
        }
        let pending = Pending {
            request_id: record.request_id.clone(),
            decisions: to_json(&record.decisions),
        };
        match self.queue.try_send(pending) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Closed(_)) => {
                self.dropped(DecisionDrop::QueueFull);
            }
        }
    }
}

/// The running writer. Dropping it stops the task; anything still queued
/// is dropped (best-effort, as the lookup's documentation says).
#[derive(Debug)]
pub struct DecisionWriter {
    task: JoinHandle<()>,
}

impl Drop for DecisionWriter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The decision store's sink and its writer, on a one-connection pool of
/// its own on `store`'s database. `queue` is the most requests waiting
/// ([`DECISION_QUEUE_ENTRIES`] in production).
#[must_use]
pub fn decision_store(
    store: &PgStore,
    queue: usize,
    metrics: Option<Arc<Metrics>>,
) -> (DecisionSink, DecisionWriter) {
    let timeout_ms = WRITE_TIMEOUT.as_millis().to_string();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(WRITE_TIMEOUT)
        .connect_lazy_with(
            (*store.pool().connect_options())
                .clone()
                .options([("statement_timeout", timeout_ms.as_str())]),
        );
    let (sender, receiver) = mpsc::channel(queue.max(1));
    let task = tokio::spawn(write_loop(pool, receiver, metrics.clone()));
    (
        DecisionSink {
            queue: sender,
            metrics,
        },
        DecisionWriter { task },
    )
}

async fn write_loop(
    pool: PgPool,
    mut receiver: mpsc::Receiver<Pending>,
    metrics: Option<Arc<Metrics>>,
) {
    let mut batch = Vec::with_capacity(BATCH);
    while let Some(first) = receiver.recv().await {
        batch.push(first);
        while batch.len() < BATCH {
            match receiver.try_recv() {
                Ok(next) => batch.push(next),
                Err(_) => break,
            }
        }
        let written = tokio::time::timeout(WRITE_TIMEOUT + Duration::from_millis(500), async {
            insert(&pool, &batch).await
        })
        .await;
        let failed = match written {
            Ok(Ok(())) => false,
            Ok(Err(error)) => {
                tracing::debug!(%error, rows = batch.len(), "decision records not stored");
                true
            }
            Err(_) => {
                tracing::debug!(rows = batch.len(), "decision records not stored: timed out");
                true
            }
        };
        if failed && let Some(metrics) = &metrics {
            metrics.decisions_dropped(DecisionDrop::WriteFailed, batch.len());
        }
        batch.clear();
    }
}

/// One multi-row insert; a request already stored keeps its first row.
async fn insert(pool: &PgPool, batch: &[Pending]) -> Result<(), sqlx::Error> {
    let (ids, decisions): (Vec<&str>, Vec<&str>) = batch
        .iter()
        .map(|pending| (pending.request_id.as_str(), pending.decisions.as_str()))
        .unzip();
    sqlx::query(
        "INSERT INTO request_decisions (request_id, decisions)
         SELECT id, d::jsonb FROM unnest($1::text[], $2::text[]) AS t(id, d)
         ON CONFLICT (request_id) DO NOTHING",
    )
    .bind(&ids)
    .bind(&decisions)
    .execute(pool)
    .await
    .map(|_| ())
}

/// The gateway's own request ID shape (`request_id::RequestId::generate`),
/// which the table's `request_decisions_id_shape` checks too.
fn is_request_id(id: &str) -> bool {
    id.strip_prefix("req_garmr_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// The rows as a JSON array, one object per phase, at most
/// [`MAX_ROWS_PER_REQUEST`].
fn to_json(rows: &[DecisionRow]) -> String {
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .take(MAX_ROWS_PER_REQUEST)
        .map(|row| {
            serde_json::json!({
                "phase": row.phase,
                "outcome": row.outcome,
                "provider": row.provider,
                "reason": row.reason.map(|reason| reason.as_str()),
                "upstream_status": row.status,
                "alias": row.alias,
                "at": row.at.format(&Rfc3339).ok(),
            })
        })
        .collect();
    serde_json::Value::Array(rows).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ReasonCode;

    fn row(phase: &'static str) -> DecisionRow {
        DecisionRow {
            phase,
            outcome: "refused",
            provider: Some("openai".to_owned()),
            reason: Some(ReasonCode::BudgetExhausted),
            status: None,
            alias: Some("chat".to_owned()),
            at: time::macros::utc_datetime!(2026-12-10 01:02:03.004),
        }
    }

    #[test]
    fn a_requests_decisions_become_one_json_array_in_order() {
        // Act
        let json = to_json(&[row("read"), row("admit")]);

        // Assert
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                {"phase": "read", "outcome": "refused", "provider": "openai",
                 "reason": "budget_exhausted", "upstream_status": null, "alias": "chat",
                 "at": "2026-12-10T01:02:03.004Z"},
                {"phase": "admit", "outcome": "refused", "provider": "openai",
                 "reason": "budget_exhausted", "upstream_status": null, "alias": "chat",
                 "at": "2026-12-10T01:02:03.004Z"},
            ])
        );
    }

    #[test]
    fn a_request_with_too_many_decisions_keeps_the_first_ones() {
        // Arrange
        let rows = vec![row("read"); MAX_ROWS_PER_REQUEST + 5];

        // Act
        let json = to_json(&rows);

        // Assert
        let value: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(value.len(), MAX_ROWS_PER_REQUEST);
        assert!(json.len() < 16_384, "inside the table's bound");
    }

    #[test]
    fn only_the_gateways_own_request_ids_are_stored() {
        assert!(is_request_id("req_garmr_0123456789abcdef0123456789abcdef"));
        for id in [
            "",
            "req_garmr_",
            "req_garmr_0123456789ABCDEF0123456789abcdef",
            "req_garmr_0123456789abcdef0123456789abcde",
            "req_other_0123456789abcdef0123456789abcdef",
        ] {
            assert!(!is_request_id(id), "{id}");
        }
    }
}
