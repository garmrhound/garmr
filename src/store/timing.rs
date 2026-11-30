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
/// How long before `finish` must return a shutting-down writer stops
/// starting writes; see [`WriterTiming::finish_grace`].
const FINISH_MARGIN: Duration = Duration::from_millis(500);
/// How long before `finish` must return every write is cut short, so the
/// writer can still log what it was writing before it is stopped.
pub(super) const CUT_MARGIN: Duration = Duration::from_millis(250);
/// The shortest wait the `*_with_timing` constructors pass on: a zero
/// would spin a retry loop, panic a timer, or let Postgres end a session
/// the gateway is still waiting on.
pub(super) const MIN_WAIT: Duration = Duration::from_millis(1);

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
    /// `self` with every wait at least [`MIN_WAIT`].
    #[must_use]
    pub(super) fn floored(self) -> Self {
        Self {
            commit_wait: self.commit_wait.max(MIN_WAIT),
            resolve_wait: self.resolve_wait.max(MIN_WAIT),
            idle_margin: self.idle_margin.max(MIN_WAIT),
        }
    }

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
    /// `self` with every wait at least [`MIN_WAIT`].
    #[must_use]
    pub(super) fn floored(self) -> Self {
        Self {
            write_timeout: self.write_timeout.max(MIN_WAIT),
            probe_every: self.probe_every.max(MIN_WAIT),
        }
    }

    /// How much of `finish`'s time is kept back from starting writes. Not
    /// a whole write's limit: at shutdown every write is cut short
    /// [`CUT_MARGIN`] before `finish` returns (`Writer::limited`), so a
    /// write started late can't outlive it, and after a full drain the
    /// flush keeps 2.5 of its 3 s for writing.
    pub(super) fn finish_grace(&self) -> Duration {
        FINISH_MARGIN
    }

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
        assert_eq!(writer.finish_grace(), Duration::from_millis(500));
        assert_eq!(
            writer.write_begin(),
            "BEGIN; SET LOCAL statement_timeout = 2000; SET LOCAL lock_timeout = 2000"
        );
    }

    #[test]
    fn a_zero_wait_is_raised_to_the_least_one() {
        // Arrange
        let gate = GateTiming {
            commit_wait: Duration::ZERO,
            resolve_wait: Duration::ZERO,
            idle_margin: Duration::ZERO,
        };
        let writer = WriterTiming {
            write_timeout: Duration::ZERO,
            probe_every: Duration::ZERO,
        };

        // Act
        let (gate, writer) = (gate.floored(), writer.floored());

        // Assert: Postgres still outwaits the gateway, and nothing is zero.
        assert_eq!(gate.idle_margin, MIN_WAIT);
        assert!(
            gate.idle_limit(Duration::ZERO)
                > gate.commit_wait_for(Duration::ZERO) + gate.resolve_wait
        );
        assert_eq!(writer.write_timeout, MIN_WAIT);
        assert_eq!(writer.probe_every, MIN_WAIT);
        assert_eq!(GateTiming::default().floored(), GateTiming::default());
        assert_eq!(WriterTiming::default().floored(), WriterTiming::default());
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
