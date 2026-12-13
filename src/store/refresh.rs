//! Keeps the [`ControlCache`] current.
//!
//! Two tasks share a [`Notify`]:
//! - the **listener** holds a connection of its own (outside the pool)
//!   subscribed to `garmr_control`,
//!   and asks for a reload on every change notice and every (re)connect,
//!   since notices sent while it was disconnected are lost. A listener that
//!   hears nothing for [`LISTENER_IDLE`] reconnects, in case its connection
//!   died silently;
//! - the **reloader** waits for a request, the timer or a retry, then loads
//!   a new snapshot and swaps it in. A failed load keeps the last snapshot,
//!   so keys go on working while Postgres is down (they never fail open),
//!   and is retried with backoff rather than waiting for the timer.
//!
//! Requests made while a reload is waiting or running are folded into one
//! more reload, and reloads start at least [`MIN_RELOAD_GAP`] apart, so a
//! storm of notices can't keep the database busy. Each task is restarted if
//! it panics.

use std::{future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use futures_util::FutureExt;
use sqlx::{
    PgPool,
    postgres::{PgListener, PgPoolOptions},
};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};

use super::{PgStore, timing::MIN_WAIT};
use crate::{control::ControlCache, metrics::Event, pricing::Catalogs};

/// The channel the control tables' triggers notify (`migrations/`).
const CONTROL_CHANNEL: &str = "garmr_control";
/// Waits this long after a notice for the rest of a burst to arrive.
const DEBOUNCE: Duration = Duration::from_millis(50);
/// Reloads start at least this far apart.
const MIN_RELOAD_GAP: Duration = Duration::from_millis(250);
/// A reload that takes longer than this is treated as failed.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// The shortest reload interval [`Refresher::spawn`] allows.
const MIN_INTERVAL: Duration = Duration::from_secs(1);
/// First wait before retrying a failed reload or reconnecting; it doubles
/// up to [`RETRY_MAX_WAIT`].
const RETRY_FIRST_WAIT: Duration = Duration::from_secs(1);
const RETRY_MAX_WAIT: Duration = Duration::from_secs(30);
/// A listener connection that stays up this long counts as healthy again,
/// so the reconnect backoff starts over.
const LISTENER_STABLE: Duration = Duration::from_secs(30);
/// A listener that hears nothing for this long reconnects, in case a
/// middlebox dropped its connection without telling either end.
const LISTENER_IDLE: Duration = Duration::from_secs(300);

/// How often the refresher reloads, how soon it retries, and how long its
/// listener stays idle before reconnecting.
/// [`RefreshTiming::every`] is production's; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshTiming {
    /// The reload timer's interval.
    pub interval: Duration,
    /// The first wait before retrying a failed reload or reconnecting the
    /// listener (1 s); it doubles up to 30 s, and for reloads up to
    /// `interval`.
    pub retry_first_wait: Duration,
    /// How long the listener waits without a notice before it reconnects
    /// (5 min), in case a middlebox dropped its connection silently.
    pub listener_idle: Duration,
}

impl RefreshTiming {
    /// Production's timing: a reload every `interval`, at least 1 s.
    #[must_use]
    pub fn every(interval: Duration) -> Self {
        Self {
            interval: interval.max(MIN_INTERVAL),
            retry_first_wait: RETRY_FIRST_WAIT,
            listener_idle: LISTENER_IDLE,
        }
    }
}

/// The running refresher. Dropping it stops both tasks.
#[derive(Debug)]
#[must_use = "dropping the refresher stops it"]
pub struct Refresher {
    listener: JoinHandle<()>,
    reloader: JoinHandle<()>,
}

impl Refresher {
    /// Starts listening and reloading every `interval` (at least 1 s).
    /// `cache` should already hold a fresh snapshot; the first subscription
    /// triggers one more reload, to cover changes made before the listener
    /// was ready. Each reload builds every org's price books from
    /// `catalogs` (one catalog converts), as `PgStore::load_snapshot` does.
    pub fn spawn(
        store: PgStore,
        cache: Arc<ControlCache>,
        catalogs: impl Into<Catalogs>,
        interval: Duration,
    ) -> Self {
        Self::spawn_with_timing(store, cache, catalogs, RefreshTiming::every(interval))
    }

    /// As [`Refresher::spawn`], reloading and retrying as `timing` says
    /// (tests shorten it: the 1 s floor doesn't apply here, only 1 ms).
    #[doc(hidden)]
    pub fn spawn_with_timing(
        store: PgStore,
        cache: Arc<ControlCache>,
        catalogs: impl Into<Catalogs>,
        timing: RefreshTiming,
    ) -> Self {
        let timing = RefreshTiming {
            interval: timing.interval.max(MIN_WAIT),
            retry_first_wait: timing.retry_first_wait.max(MIN_WAIT),
            listener_idle: timing.listener_idle.max(MIN_WAIT),
        };
        let catalogs = Arc::new(catalogs.into());
        let wanted = Arc::new(Notify::new());
        let listener = tokio::spawn(supervise("listener", {
            let pool = store.pool().clone();
            let wanted = Arc::clone(&wanted);
            let cache = Arc::clone(&cache);
            move || {
                listen(
                    pool.clone(),
                    Arc::clone(&wanted),
                    Arc::clone(&cache),
                    timing.retry_first_wait,
                    timing.listener_idle,
                )
            }
        }));
        let reloader = tokio::spawn(supervise("reloader", move || {
            reload(
                store.clone(),
                Arc::clone(&cache),
                Arc::clone(&catalogs),
                Arc::clone(&wanted),
                timing,
            )
        }));
        Self { listener, reloader }
    }
}

impl Drop for Refresher {
    fn drop(&mut self) {
        self.listener.abort();
        self.reloader.abort();
    }
}

/// Runs `task` until it returns, starting it again after a panic: a dead
/// refresher would leave the cache stale with nothing in the logs.
async fn supervise<F, Fut>(name: &'static str, task: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    while AssertUnwindSafe(task()).catch_unwind().await.is_err() {
        tracing::error!(
            task = name,
            "control refresher task panicked; restarting it"
        );
        tokio::time::sleep(RETRY_FIRST_WAIT).await;
    }
}

async fn listen(
    pool: PgPool,
    wanted: Arc<Notify>,
    cache: Arc<ControlCache>,
    first_wait: Duration,
    idle: Duration,
) {
    let mut wait = first_wait;
    loop {
        match subscribe(&pool).await {
            Ok(mut listener) => {
                let connected = Instant::now();
                wanted.notify_one();
                match forward_notices(&mut listener, &wanted, idle).await {
                    Ok(()) => tracing::debug!("control-change listener idle; reconnecting"),
                    Err(sqlx::Error::PoolClosed) => {
                        tracing::debug!("pool closed; control-change listener stopping");
                        return;
                    }
                    Err(error) => {
                        cache.event(Event::ListenerReconnect);
                        tracing::warn!(%error, "lost the control-change listener; reconnecting");
                    }
                }
                if connected.elapsed() >= LISTENER_STABLE {
                    wait = first_wait;
                }
            }
            Err(sqlx::Error::PoolClosed) => return,
            Err(error) => {
                cache.event(Event::ListenerReconnect);
                tracing::warn!(%error, retry_in = ?wait, "cannot listen for control changes");
            }
        }
        tokio::time::sleep(wait).await;
        wait = next_wait(Some(wait), first_wait, RETRY_MAX_WAIT);
    }
}

/// Subscribes on a connection of its own, outside `pool`: dropping a
/// listener whose connection died silently can block for minutes (it sends
/// `UNLISTEN` first), and must not hold a slot that reloads and the ledger
/// need meanwhile.
async fn subscribe(pool: &PgPool) -> Result<PgListener, sqlx::Error> {
    let own = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(pool.options().get_acquire_timeout())
        .max_lifetime(None)
        .idle_timeout(None)
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let mut listener = PgListener::connect_with(&own).await?;
    listener.listen(CONTROL_CHANNEL).await?;
    Ok(listener)
}

/// Asks for a reload on every notice and every reconnect. Returns `Ok` after
/// `idle` ([`LISTENER_IDLE`] in production) without a notice, and `Err` when
/// the connection fails.
async fn forward_notices(
    listener: &mut PgListener,
    wanted: &Notify,
    idle: Duration,
) -> Result<(), sqlx::Error> {
    loop {
        let Ok(received) = tokio::time::timeout(idle, listener.try_recv()).await else {
            return Ok(());
        };
        // `None`: the connection dropped and was re-established (and
        // re-subscribed) straight away; anything in between was missed.
        if received?.is_none() {
            tracing::info!("control-change listener reconnected");
        }
        wanted.notify_one();
    }
}

async fn reload(
    store: PgStore,
    cache: Arc<ControlCache>,
    catalogs: Arc<Catalogs>,
    wanted: Arc<Notify>,
    timing: RefreshTiming,
) {
    let every = timing.interval;
    let mut timer = tokio::time::interval_at(Instant::now() + every, every);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut retry: Option<Duration> = None;
    let mut last_loaded = Instant::now();
    let mut last_start: Option<Instant> = None;
    // Load once straight away: after a restart following a panic, the
    // request being served when it panicked was lost.
    wanted.notify_one();
    loop {
        let retry_due = async {
            match retry {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = wanted.notified() => tokio::time::sleep(DEBOUNCE).await,
            _ = timer.tick() => {}
            () = retry_due => {}
        }
        if let Some(start) = last_start {
            tokio::time::sleep_until(start + MIN_RELOAD_GAP).await;
        }
        last_start = Some(Instant::now());

        let failure = match tokio::time::timeout(
            LOAD_TIMEOUT,
            store.load_snapshot(catalogs.as_ref()),
        )
        .await
        {
            Ok(Ok(snapshot)) => {
                tracing::debug!(keys = snapshot.key_count(), "control snapshot reloaded");
                cache.replace(snapshot);
                last_loaded = Instant::now();
                retry = None;
                continue;
            }
            Ok(Err(error)) => error.to_string(),
            // Dropping the query mid-flight is safe: sqlx discards or drains
            // the connection before it is used again.
            Err(_) => "timed out".to_string(),
        };
        let wait = next_wait(retry, timing.retry_first_wait, every);
        cache.event(Event::SnapshotReloadFailed);
        tracing::warn!(
            error = failure,
            snapshot_age_secs = last_loaded.elapsed().as_secs(),
            retry_in = ?wait,
            "cannot reload the control snapshot; still serving the last one"
        );
        retry = Some(wait);
    }
}

/// The wait after `previous` (none yet: `first`), doubling, and never more
/// than [`RETRY_MAX_WAIT`] or `cap`.
fn next_wait(previous: Option<Duration>, first: Duration, cap: Duration) -> Duration {
    previous
        .map_or(first, |wait| wait.saturating_mul(2))
        .min(RETRY_MAX_WAIT)
        .min(cap)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[test]
    fn waits_double_up_to_the_cap() {
        // Arrange
        let long = Duration::from_secs(3600);

        // Act
        let waits: Vec<u64> =
            std::iter::successors(Some(next_wait(None, RETRY_FIRST_WAIT, long)), |&wait| {
                Some(next_wait(Some(wait), RETRY_FIRST_WAIT, long))
            })
            .take(7)
            .map(|wait| wait.as_secs())
            .collect();

        // Assert
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(
            next_wait(
                Some(Duration::from_secs(8)),
                RETRY_FIRST_WAIT,
                Duration::from_secs(5)
            )
            .as_secs(),
            5
        );
    }

    #[test]
    fn production_timing_is_unchanged() {
        // Arrange
        let interval = Duration::from_secs(60);

        // Act
        let timing = RefreshTiming::every(interval);
        let floored = RefreshTiming::every(Duration::from_millis(10));

        // Assert: the values before they became injectable.
        assert_eq!(
            timing,
            RefreshTiming {
                interval,
                retry_first_wait: Duration::from_secs(1),
                listener_idle: Duration::from_secs(300),
            }
        );
        assert_eq!(floored.interval, Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_task_is_started_again() {
        // Arrange: panics on its first run, returns on its second.
        let runs = Arc::new(AtomicU32::new(0));
        let task = {
            let runs = Arc::clone(&runs);
            move || {
                let run = runs.fetch_add(1, Ordering::SeqCst);
                async move { assert!(run > 0, "first run fails") }
            }
        };

        // Act
        supervise("test", task).await;

        // Assert
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }
}
