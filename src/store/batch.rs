//! Many settlements in one transaction, for when the queue has several
//! waiting: the same rows and counter moves `ledger::write` makes one by
//! one, in a fixed number of round trips whatever the batch size.
//!
//! - the `reserve` entries written with their settles (loose tickets' zero
//!   ones and far-zone ones, `Pending::own_reserve`), then every `settle`
//!   entry, each in one multi-row insert; a settle already written (a replay) inserts
//!   nothing and moves nothing;
//! - the moves of the settles that were new, summed per counter, so a
//!   counter the whole batch shares (the org's) is updated once;
//! - those counters created if missing, locked in the order admission locks
//!   them, and moved, one statement each.
//!
//! Any failure rolls the whole batch back; the writer then writes each one
//! on its own, so one bad settlement (say, one whose reserve is missing)
//! can't hold back the rest.

use std::collections::{BTreeMap, HashSet};

use sqlx::{AssertSqlSafe, Postgres, Transaction};
use time::{Date, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use super::{
    PgStore,
    counters::Delta,
    detail::usage_detail,
    failpoint::{Failpoint, Failpoints},
    ledger::{LEDGER_MAX, OwnReserve, Pending, capped, commit},
};
use crate::usage::{AnthropicUsage, InferenceGeo, ServiceTier, Speed, Usage};

/// The most settlements written in one transaction. Bigger batches add
/// little throughput and hold the org's counter locks longer, which strict
/// admissions in that org wait behind.
pub(super) const MAX_BATCH: usize = 100;

/// Writes `batch` in one transaction, opened by `begin` (the writer's,
/// with its timeouts). Returns, for each settlement in order, whether it
/// was new (a replay, or a repeat within the batch, writes nothing and
/// moves no counter). `failpoints` is empty outside the settlement
/// guarantee's tests.
pub(super) async fn write_batch(
    store: &PgStore,
    begin: &str,
    batch: &[Box<Pending>],
    failpoints: &Failpoints,
) -> Result<Vec<bool>, sqlx::Error> {
    failpoints.hit(Failpoint::BatchBegin)?;
    let mut tx = store.pool().begin_with(AssertSqlSafe(begin)).await?;
    let own: Vec<(&Pending, OwnReserve)> = batch
        .iter()
        .filter_map(|pending| Some((pending.as_ref(), pending.own_reserve()?)))
        .collect();
    if !own.is_empty() {
        insert_own_reserves(&mut tx, &own).await?;
    }
    failpoints.hit(Failpoint::BatchInsert)?;
    let written = insert_settles(&mut tx, batch).await?;
    let mut seen = HashSet::new();
    let new: Vec<bool> = batch
        .iter()
        .map(|pending| {
            let id = pending.record.request_id.as_str();
            written.contains(id) && seen.insert(id)
        })
        .collect();
    let moves = Moves::of(
        batch
            .iter()
            .zip(&new)
            .filter_map(|(pending, new)| new.then_some(pending.as_ref())),
    );
    if !moves.is_empty() {
        failpoints.hit(Failpoint::BatchCount)?;
        moves.apply(&mut tx).await?;
    }
    commit(
        tx,
        failpoints,
        Failpoint::BatchCommitUnsent,
        Failpoint::BatchCommitAnswerLost,
    )
    .await?;
    Ok(new)
}

/// Flags as one comma-separated text (each is a short lowercase word),
/// split back into an array in SQL: a column of arrays can't be bound as
/// one array parameter.
fn joined(flags: &[&str]) -> String {
    flags.join(",")
}

fn utc(at: time::UtcDateTime) -> OffsetDateTime {
    at.to_offset(UtcOffset::UTC)
}

async fn insert_own_reserves(
    tx: &mut Transaction<'static, Postgres>,
    own: &[(&Pending, OwnReserve)],
) -> Result<(), sqlx::Error> {
    let column = |pick: fn(&Pending) -> Uuid| own.iter().map(|(p, _)| pick(p)).collect::<Vec<_>>();
    let ids: Vec<&str> = own
        .iter()
        .map(|(p, _)| p.record.request_id.as_str())
        .collect();
    let started: Vec<OffsetDateTime> = own
        .iter()
        .map(|(p, _)| utc(p.admission.started_at))
        .collect();
    let models: Vec<Option<&str>> = own.iter().map(|(p, _)| p.record.model.as_deref()).collect();
    let catalogs: Vec<Option<&str>> = own
        .iter()
        .map(|(p, _)| p.admission.catalog_version())
        .collect();
    let providers: Vec<&str> = own.iter().map(|(p, _)| p.admission.provider()).collect();
    let flags: Vec<String> = own.iter().map(|(_, r)| joined(&r.flags)).collect();
    let amounts: Vec<i64> = own.iter().map(|(_, r)| r.micros).collect();
    let tokens: Vec<i64> = own.iter().map(|(_, r)| r.tokens).collect();
    let strategies: Vec<&str> = own.iter().map(|(_, r)| r.enforcement).collect();
    #[cfg(feature = "mcp")]
    {
        let tool_calls: Vec<i64> = own.iter().map(|(_, r)| r.tool_calls).collect();
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                 membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
                 catalog_version, provider, enforcement, flags)
             SELECT r.id, 'reserve', r.started_at, r.org_id, r.team_id, r.membership_id, r.key_id,
                    r.amount, r.tokens, r.tool_calls, r.model, r.catalog, r.provider, r.enforcement,
                    string_to_array(r.flags, ',')
             FROM unnest($1::text[], $2::timestamptz[], $3::uuid[], $4::uuid[], $5::uuid[],
                         $6::uuid[], $7::text[], $8::text[], $9::text[], $10::text[],
                         $11::bigint[], $12::bigint[], $13::text[], $14::bigint[])
                 AS r(id, started_at, org_id, team_id, membership_id, key_id, model, catalog,
                      provider, flags, amount, tokens, enforcement, tool_calls)
             ON CONFLICT (request_id, kind) DO NOTHING",
        )
        .bind(&ids)
        .bind(&started)
        .bind(column(|p| p.record.identity.org_id))
        .bind(column(|p| p.record.identity.team_id))
        .bind(column(|p| p.record.identity.membership_id))
        .bind(column(|p| p.record.identity.key_id))
        .bind(&models)
        .bind(&catalogs)
        .bind(&providers)
        .bind(&flags)
        .bind(&amounts)
        .bind(&tokens)
        .bind(&strategies)
        .bind(&tool_calls)
        .execute(&mut **tx)
        .await?;
    }
    #[cfg(not(feature = "mcp"))]
    {
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                 membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
                 provider, enforcement, flags)
             SELECT r.id, 'reserve', r.started_at, r.org_id, r.team_id, r.membership_id, r.key_id,
                    r.amount, r.tokens, r.model, r.catalog, r.provider, r.enforcement,
                    string_to_array(r.flags, ',')
             FROM unnest($1::text[], $2::timestamptz[], $3::uuid[], $4::uuid[], $5::uuid[],
                         $6::uuid[], $7::text[], $8::text[], $9::text[], $10::text[],
                         $11::bigint[], $12::bigint[], $13::text[])
                 AS r(id, started_at, org_id, team_id, membership_id, key_id, model, catalog,
                      provider, flags, amount, tokens, enforcement)
             ON CONFLICT (request_id, kind) DO NOTHING",
        )
        .bind(&ids)
        .bind(&started)
        .bind(column(|p| p.record.identity.org_id))
        .bind(column(|p| p.record.identity.team_id))
        .bind(column(|p| p.record.identity.membership_id))
        .bind(column(|p| p.record.identity.key_id))
        .bind(&models)
        .bind(&catalogs)
        .bind(&providers)
        .bind(&flags)
        .bind(&amounts)
        .bind(&tokens)
        .bind(&strategies)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// The usage counts stored on a settle, in column order: input, output,
/// 5m and 1h cache writes, cache reads, web searches, web fetches. The
/// server-tool counts are Anthropic's, and `NULL` for another format.
pub(super) fn counts(usage: Option<&Usage>) -> [Option<i64>; 7] {
    let count = |pick: fn(&Usage) -> u64| usage.map(|usage| capped(pick(usage)));
    let writes = usage.map(Usage::cache_writes);
    let anthropic = usage.and_then(Usage::anthropic);
    let tool = |pick: fn(&AnthropicUsage) -> u64| anthropic.map(|detail| capped(pick(detail)));
    [
        count(|usage| usage.input_tokens),
        count(|usage| usage.output_tokens),
        writes.map(|writes| capped(writes.five_minute)),
        writes.map(|writes| capped(writes.one_hour)),
        count(|usage| usage.cache_read_tokens),
        tool(|detail| detail.web_search_requests),
        tool(|detail| detail.web_fetch_requests),
    ]
}

/// The stored `service_tier`, Anthropic's only.
pub(super) fn tier(anthropic: Option<&AnthropicUsage>) -> Option<&'static str> {
    anthropic
        .and_then(|detail| detail.service_tier)
        .map(ServiceTier::as_str)
}

/// The stored `inference_geo`, Anthropic's only.
pub(super) fn geo(anthropic: Option<&AnthropicUsage>) -> Option<&'static str> {
    anthropic
        .and_then(|detail| detail.inference_geo)
        .map(InferenceGeo::as_str)
}

/// The stored `speed`, Anthropic's only.
pub(super) fn speed(anthropic: Option<&AnthropicUsage>) -> Option<&'static str> {
    anthropic.and_then(|detail| detail.speed).map(Speed::as_str)
}

/// One column per `settle` field, in insert order.
#[derive(Default)]
struct SettleColumns<'a> {
    ids: Vec<&'a str>,
    started: Vec<OffsetDateTime>,
    orgs: Vec<Uuid>,
    teams: Vec<Uuid>,
    memberships: Vec<Uuid>,
    keys: Vec<Uuid>,
    amounts: Vec<i64>,
    tokens: Vec<i64>,
    #[cfg(feature = "mcp")]
    tool_calls: Vec<i64>,
    models: Vec<Option<&'a str>>,
    catalogs: Vec<Option<&'a str>>,
    providers: Vec<&'a str>,
    enforcements: Vec<&'static str>,
    overrides: Vec<Option<i64>>,
    flags: Vec<String>,
    response_models: Vec<Option<&'a str>>,
    counts: [Vec<Option<i64>>; 7],
    tiers: Vec<Option<&'static str>>,
    geos: Vec<Option<&'static str>>,
    speeds: Vec<Option<&'static str>>,
    outcomes: Vec<&'static str>,
    upstream_ids: Vec<Option<&'a str>>,
    details: Vec<Option<String>>,
}

impl<'a> SettleColumns<'a> {
    fn of(batch: &'a [Box<Pending>]) -> Self {
        let mut columns = Self::default();
        for pending in batch {
            columns.push(pending);
        }
        columns
    }

    fn push(&mut self, pending: &'a Pending) {
        let record = &pending.record;
        let admission = &pending.admission;
        let settlement = &pending.settlement;
        let identity = &record.identity;
        let usage = record.usage.as_ref();
        self.ids.push(record.request_id.as_str());
        self.started.push(utc(admission.started_at));
        self.orgs.push(identity.org_id);
        self.teams.push(identity.team_id);
        self.memberships.push(identity.membership_id);
        self.keys.push(identity.key_id);
        self.amounts.push(settlement.amount.get().min(LEDGER_MAX));
        self.tokens.push(capped(settlement.tokens));
        #[cfg(feature = "mcp")]
        self.tool_calls.push(capped(settlement.tool_calls));
        self.models.push(record.model.as_deref());
        self.catalogs.push(admission.catalog_version());
        self.providers.push(admission.provider());
        self.enforcements.push(admission.enforcement.as_str());
        self.overrides.push(settlement.override_version);
        self.flags.push(joined(&settlement.flags));
        self.response_models.push(record.response_model.as_deref());
        for (column, count) in self.counts.iter_mut().zip(counts(usage)) {
            column.push(count);
        }
        let anthropic = usage.and_then(Usage::anthropic);
        self.tiers.push(tier(anthropic));
        self.geos.push(geo(anthropic));
        self.speeds.push(speed(anthropic));
        self.outcomes.push(settlement.outcome.as_str());
        self.upstream_ids
            .push(record.upstream_request_id.as_deref());
        self.details.push(usage_detail(usage, settlement.notes));
    }
}

/// Inserts every `settle` entry; returns the request IDs written (a replay
/// isn't).
async fn insert_settles(
    tx: &mut Transaction<'static, Postgres>,
    batch: &[Box<Pending>],
) -> Result<HashSet<String>, sqlx::Error> {
    let c = SettleColumns::of(batch);
    let [input, output, write_5m, write_1h, read, searches, fetches] = &c.counts;
    #[cfg(feature = "mcp")]
    let written: Vec<String> = sqlx::query_scalar(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
             catalog_version, provider, enforcement, override_version, flags, response_model,
             input_tokens, output_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
             cache_read_tokens, web_search_requests, web_fetch_requests, service_tier,
             inference_geo, speed, outcome, upstream_request_id, usage_detail)
         SELECT r.id, 'settle', r.started_at, r.org_id, r.team_id, r.membership_id, r.key_id,
                r.amount, r.tokens, r.tool_calls, r.model, r.catalog, r.provider, r.enforcement,
                r.override_version, string_to_array(r.flags, ','), r.response_model,
                r.input, r.output, r.write_5m, r.write_1h, r.read, r.searches, r.fetches,
                r.tier, r.geo, r.speed, r.outcome, r.upstream_id, r.detail::jsonb
         FROM unnest($1::text[], $2::timestamptz[], $3::uuid[], $4::uuid[], $5::uuid[],
                     $6::uuid[], $7::bigint[], $8::bigint[], $9::text[], $10::text[],
                     $11::text[], $12::text[], $13::bigint[], $14::text[], $15::text[],
                     $16::bigint[], $17::bigint[], $18::bigint[], $19::bigint[], $20::bigint[],
                     $21::bigint[], $22::bigint[], $23::text[], $24::text[], $25::text[],
                     $26::text[], $27::text[], $28::text[], $29::bigint[])
             AS r(id, started_at, org_id, team_id, membership_id, key_id, amount, tokens,
                  model, catalog, provider, enforcement, override_version, flags,
                  response_model, input, output, write_5m, write_1h, read, searches, fetches,
                  tier, geo, speed, outcome, upstream_id, detail, tool_calls)
         ON CONFLICT (request_id, kind) DO NOTHING
         RETURNING request_id",
    )
    .bind(&c.ids)
    .bind(&c.started)
    .bind(&c.orgs)
    .bind(&c.teams)
    .bind(&c.memberships)
    .bind(&c.keys)
    .bind(&c.amounts)
    .bind(&c.tokens)
    .bind(&c.models)
    .bind(&c.catalogs)
    .bind(&c.providers)
    .bind(&c.enforcements)
    .bind(&c.overrides)
    .bind(&c.flags)
    .bind(&c.response_models)
    .bind(input)
    .bind(output)
    .bind(write_5m)
    .bind(write_1h)
    .bind(read)
    .bind(searches)
    .bind(fetches)
    .bind(&c.tiers)
    .bind(&c.geos)
    .bind(&c.speeds)
    .bind(&c.outcomes)
    .bind(&c.upstream_ids)
    .bind(&c.details)
    .bind(&c.tool_calls)
    .fetch_all(&mut **tx)
    .await?;
    #[cfg(not(feature = "mcp"))]
    let written: Vec<String> = sqlx::query_scalar(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             provider, enforcement, override_version, flags, response_model, input_tokens,
             output_tokens, cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
             web_search_requests, web_fetch_requests, service_tier, inference_geo, speed,
             outcome, upstream_request_id, usage_detail)
         SELECT r.id, 'settle', r.started_at, r.org_id, r.team_id, r.membership_id, r.key_id,
                r.amount, r.tokens, r.model, r.catalog, r.provider, r.enforcement,
                r.override_version, string_to_array(r.flags, ','), r.response_model,
                r.input, r.output, r.write_5m, r.write_1h, r.read, r.searches, r.fetches,
                r.tier, r.geo, r.speed, r.outcome, r.upstream_id, r.detail::jsonb
         FROM unnest($1::text[], $2::timestamptz[], $3::uuid[], $4::uuid[], $5::uuid[],
                     $6::uuid[], $7::bigint[], $8::bigint[], $9::text[], $10::text[],
                     $11::text[], $12::text[], $13::bigint[], $14::text[], $15::text[],
                     $16::bigint[], $17::bigint[], $18::bigint[], $19::bigint[], $20::bigint[],
                     $21::bigint[], $22::bigint[], $23::text[], $24::text[], $25::text[],
                     $26::text[], $27::text[], $28::text[])
             AS r(id, started_at, org_id, team_id, membership_id, key_id, amount, tokens,
                  model, catalog, provider, enforcement, override_version, flags,
                  response_model, input, output, write_5m, write_1h, read, searches, fetches,
                  tier, geo, speed, outcome, upstream_id, detail)
         ON CONFLICT (request_id, kind) DO NOTHING
         RETURNING request_id",
    )
    .bind(&c.ids)
    .bind(&c.started)
    .bind(&c.orgs)
    .bind(&c.teams)
    .bind(&c.memberships)
    .bind(&c.keys)
    .bind(&c.amounts)
    .bind(&c.tokens)
    .bind(&c.models)
    .bind(&c.catalogs)
    .bind(&c.providers)
    .bind(&c.enforcements)
    .bind(&c.overrides)
    .bind(&c.flags)
    .bind(&c.response_models)
    .bind(input)
    .bind(output)
    .bind(write_5m)
    .bind(write_1h)
    .bind(read)
    .bind(searches)
    .bind(fetches)
    .bind(&c.tiers)
    .bind(&c.geos)
    .bind(&c.speeds)
    .bind(&c.outcomes)
    .bind(&c.upstream_ids)
    .bind(&c.details)
    .fetch_all(&mut **tx)
    .await?;
    Ok(written.into_iter().collect())
}

/// A counter, sorted the way admission locks counters.
type CounterId = (&'static str, Uuid, &'static str, Date);

/// The new settles' counter moves, summed per counter.
struct Moves(BTreeMap<CounterId, Delta>);

impl Moves {
    fn of<'a>(settled: impl Iterator<Item = &'a Pending>) -> Self {
        let mut moves: BTreeMap<CounterId, Delta> = BTreeMap::new();
        for pending in settled {
            let delta = pending.delta();
            let counters = pending.counters();
            let (kinds, ids, periods, starts) = counters.keys();
            for (((kind, id), period), start) in kinds.iter().zip(ids).zip(periods).zip(starts) {
                let total = moves.entry((kind, *id, period, *start)).or_default();
                *total = total.saturating_add(delta);
            }
        }
        Self(moves)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Creates any missing counters, locks them all in key order, and moves
    /// each by its total, stopping at zero (logged, as `ledger::write`
    /// does).
    async fn apply(&self, tx: &mut Transaction<'static, Postgres>) -> Result<(), sqlx::Error> {
        let kinds: Vec<&str> = self.0.keys().map(|k| k.0).collect();
        let ids: Vec<Uuid> = self.0.keys().map(|k| k.1).collect();
        let periods: Vec<&str> = self.0.keys().map(|k| k.2).collect();
        let starts: Vec<Date> = self.0.keys().map(|k| k.3).collect();
        let micros: Vec<i64> = self.0.values().map(|m| m.micros).collect();
        let tokens: Vec<i64> = self.0.values().map(|m| m.tokens).collect();
        #[cfg(feature = "mcp")]
        let tool_calls: Vec<i64> = self.0.values().map(|m| m.tool_calls).collect();
        sqlx::query(
            "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
             SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[])
                 AS c(k, i, p, s)
             ORDER BY k, i, p, s
             ON CONFLICT DO NOTHING",
        )
        .bind(&kinds)
        .bind(&ids)
        .bind(&periods)
        .bind(&starts)
        .execute(&mut **tx)
        .await?;
        // Locked in key order, as admission and `ledger::write` lock them;
        // each row says whether its move would take it below zero.
        #[cfg(feature = "mcp")]
        let below_zero: Vec<bool> = sqlx::query_scalar(
            "SELECT c.spent_micros + d.m < 0
                 OR c.spent_tokens + d.t < 0
                 OR c.spent_tool_calls + d.tc < 0
             FROM spend_counters c
             JOIN unnest($1::text[], $2::uuid[], $3::text[], $4::date[], $5::bigint[],
                         $6::bigint[], $7::bigint[]) AS d(k, i, p, s, m, t, tc)
               ON (c.subject_kind, c.subject_id, c.period, c.period_start) = (d.k, d.i, d.p, d.s)
             ORDER BY c.subject_kind, c.subject_id, c.period, c.period_start
             FOR NO KEY UPDATE OF c",
        )
        .bind(&kinds)
        .bind(&ids)
        .bind(&periods)
        .bind(&starts)
        .bind(&micros)
        .bind(&tokens)
        .bind(&tool_calls)
        .fetch_all(&mut **tx)
        .await?;
        #[cfg(not(feature = "mcp"))]
        let below_zero: Vec<bool> = sqlx::query_scalar(
            "SELECT c.spent_micros + d.m < 0 OR c.spent_tokens + d.t < 0
             FROM spend_counters c
             JOIN unnest($1::text[], $2::uuid[], $3::text[], $4::date[], $5::bigint[],
                         $6::bigint[]) AS d(k, i, p, s, m, t)
               ON (c.subject_kind, c.subject_id, c.period, c.period_start) = (d.k, d.i, d.p, d.s)
             ORDER BY c.subject_kind, c.subject_id, c.period, c.period_start
             FOR NO KEY UPDATE OF c",
        )
        .bind(&kinds)
        .bind(&ids)
        .bind(&periods)
        .bind(&starts)
        .bind(&micros)
        .bind(&tokens)
        .fetch_all(&mut **tx)
        .await?;
        if below_zero.len() != kinds.len() {
            return Err(sqlx::Error::RowNotFound);
        }
        let stopped = below_zero.iter().filter(|below| **below).count();
        if stopped > 0 {
            tracing::error!(
                counters = stopped,
                "a batch of settlements would take spend counters below zero; stopping them \
                 at zero"
            );
        }
        // A counter whose moves cancel out (a strict request that cost its
        // exact estimate) stays locked but isn't rewritten: no new row
        // version for nothing.
        let moved: Vec<usize> = self
            .0
            .values()
            .enumerate()
            .filter_map(|(i, delta)| (!delta.is_zero()).then_some(i))
            .collect();
        if moved.is_empty() {
            return Ok(());
        }
        let pick = |column: &[i64]| moved.iter().map(|&i| column[i]).collect::<Vec<_>>();
        let (kinds, ids, periods, starts, micros, tokens) = (
            moved.iter().map(|&i| kinds[i]).collect::<Vec<_>>(),
            moved.iter().map(|&i| ids[i]).collect::<Vec<_>>(),
            moved.iter().map(|&i| periods[i]).collect::<Vec<_>>(),
            moved.iter().map(|&i| starts[i]).collect::<Vec<_>>(),
            pick(&micros),
            pick(&tokens),
        );
        #[cfg(feature = "mcp")]
        {
            let tool_calls = pick(&tool_calls);
            sqlx::query(
                "UPDATE spend_counters c
                 SET spent_micros = GREATEST(c.spent_micros + d.m, 0),
                     spent_tokens = GREATEST(c.spent_tokens + d.t, 0),
                     spent_tool_calls = GREATEST(c.spent_tool_calls + d.tc, 0)
                 FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[], $5::bigint[],
                             $6::bigint[], $7::bigint[]) AS d(k, i, p, s, m, t, tc)
                 WHERE (c.subject_kind, c.subject_id, c.period, c.period_start) = (d.k, d.i, d.p, d.s)",
            )
            .bind(&kinds)
            .bind(&ids)
            .bind(&periods)
            .bind(&starts)
            .bind(&micros)
            .bind(&tokens)
            .bind(&tool_calls)
            .execute(&mut **tx)
            .await?;
        }
        #[cfg(not(feature = "mcp"))]
        {
            sqlx::query(
                "UPDATE spend_counters c
                 SET spent_micros = GREATEST(c.spent_micros + d.m, 0),
                     spent_tokens = GREATEST(c.spent_tokens + d.t, 0)
                 FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[], $5::bigint[],
                             $6::bigint[]) AS d(k, i, p, s, m, t)
                 WHERE (c.subject_kind, c.subject_id, c.period, c.period_start) = (d.k, d.i, d.p, d.s)",
            )
            .bind(&kinds)
            .bind(&ids)
            .bind(&periods)
            .bind(&starts)
            .bind(&micros)
            .bind(&tokens)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }
}
