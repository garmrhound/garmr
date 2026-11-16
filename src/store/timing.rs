//! How long the budget gate and the settlement writer wait on Postgres.
//! Each `Default` is production's timing; tests pass shorter waits, in the
//! same order, so a test of a slow path doesn't take seconds.

use std::time::Duration;

/// The least a reservation waits for its `COMMIT`'s answer. Once `COMMIT`
/// is sent, giving up doesn't undo it: Postgres may commit the hold with
/// no request left to settle it, while the client, told to retry, holds
/// again. So the answer gets longer than the reservation's own timeout.
const COMMIT_WAIT: Duration = Duration::from_secs(2);
/// The longest admission spends asking, on another connection, whether a
/// `COMMIT` that got no answer went through: a connection, and the
/// question asked until the transaction is no longer in progress.
const RESOLVE_WAIT: Duration = Duration::from_secs(1);
/// How much longer than the wait for a commit's answer and the lookup
/// after it Postgres lets a reservation sit idle in its transaction.
const IDLE_MARGIN: Duration = Duration::from_secs(1);
/// Server-side limit on one settlement write's statements and lock waits.
/// Off the request path, but short: one writer serves every settlement.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// How much longer than the server-side limit the writer waits for one
/// write on the client side.
const WRITE_MARGIN: Duration = Duration::from_millis(500);
/// How often the writer probes a down store.
const PROBE_EVERY: Duration = Duration::from_secs(1);

/// The budget gate's waits around a reservation's `COMMIT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateTiming {
    /// The least a reservation waits for its `COMMIT`'s answer (2 s).
    pub commit_wait: Duration,
    /// The longest admission spends asking whether a `COMMIT` that got no
    /// answer went through (1 s).
    pub resolve_wait: Duration,
    /// How much longer than both Postgres lets a reservation sit idle in
    /// its transaction (1 s).
    pub idle_margin: Duration,
}

impl Default for GateTiming {
    fn default() -> Self {
        Self {
            commit_wait: COMMIT_WAIT,
            resolve_wait: RESOLVE_WAIT,
            idle_margin: IDLE_MARGIN,
        }
    }
}

impl GateTiming {
    /// How long a reservation's `COMMIT` waits for its answer: at least
    /// `commit_wait`, or the reservation's own `timeout` if longer.
    pub(super) fn commit_wait_for(&self, timeout: Duration) -> Duration {
        timeout.max(self.commit_wait)
    }

    /// How long Postgres lets a reservation sit idle in its transaction
    /// before it ends the session, which rolls the transaction back and
    /// releases the counters' locks. Without it, a `COMMIT` lost on a
    /// connection that never closes (a network that drops packets, a proxy
    /// that stalls) would hold the org's counters until the server's TCP
    /// keepalive noticed, turning every other reservation on them away.
    /// Longer than the gateway waits for the commit and asks about it, so
    /// a session is only ended once the gateway has given up on it.
    pub(super) fn idle_limit(&self, timeout: Duration) -> Duration {
        self.commit_wait_for(timeout) + self.resolve_wait + self.idle_margin
    }
}

/// The settlement writer's waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterTiming {
    /// Server-side limit on one write's statements and lock waits (2 s);
    /// the writer waits half a second longer for it.
    pub write_timeout: Duration,
    /// How often a down store is probed (1 s).
    pub probe_every: Duration,
}

impl Default for WriterTiming {
    fn default() -> Self {
        Self {
            write_timeout: WRITE_TIMEOUT,
            probe_every: PROBE_EVERY,
        }
    }
}

impl WriterTiming {
    /// The longest one write may take on the client side: the server-side
    /// limit plus a margin, so the server gives up first.
    pub(super) fn write_limit(&self) -> Duration {
        self.write_timeout + WRITE_MARGIN
    }

    /// `BEGIN` with `write_timeout` as the statement and lock timeouts, in
    /// one round trip. The values are whole numbers of milliseconds, never
    /// text from outside.
    pub(super) fn write_begin(&self) -> String {
        let ms = self.write_timeout.as_millis().max(1);
        format!("BEGIN; SET LOCAL statement_timeout = {ms}; SET LOCAL lock_timeout = {ms}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_timing_is_unchanged() {
        // Arrange
        let gate = GateTiming::default();
        let writer = WriterTiming::default();

        // Act + Assert: the values before they became injectable.
        assert_eq!(
            gate,
            GateTiming {
                commit_wait: Duration::from_secs(2),
                resolve_wait: Duration::from_secs(1),
                idle_margin: Duration::from_secs(1),
            }
        );
        assert_eq!(
            writer,
            WriterTiming {
                write_timeout: Duration::from_secs(2),
                probe_every: Duration::from_secs(1),
            }
        );
        assert_eq!(writer.write_limit(), Duration::from_millis(2_500));
        assert_eq!(
            writer.write_begin(),
            "BEGIN; SET LOCAL statement_timeout = 2000; SET LOCAL lock_timeout = 2000"
        );
    }

    #[test]
    fn a_commit_waits_at_least_the_commit_wait_or_the_reservation_timeout() {
        // Arrange
        let timing = GateTiming::default();

        // Act + Assert
        assert_eq!(
            timing.commit_wait_for(Duration::from_millis(250)),
            Duration::from_secs(2)
        );
        assert_eq!(
            timing.commit_wait_for(Duration::from_secs(10)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn postgres_ends_a_reservation_left_idle_only_after_the_gateway_has_given_up_on_it() {
        // Arrange: production's timing and a test's, each with the default
        // reservation timeout and the longest allowed.
        let short = GateTiming {
            commit_wait: Duration::from_millis(100),
            resolve_wait: Duration::from_millis(50),
            idle_margin: Duration::from_millis(50),
        };
        for timing in [GateTiming::default(), short] {
            for timeout in [Duration::from_millis(250), Duration::from_secs(10)] {
                // Act
                let idle = timing.idle_limit(timeout);

                // Assert: past the wait for the commit's answer and the lookup.
                assert!(
                    idle > timing.commit_wait_for(timeout) + timing.resolve_wait,
                    "{timing:?} {timeout:?}"
                );
            }
        }
    }
}
