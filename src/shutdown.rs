//! One deadline for the whole shutdown: from the signal, open requests
//! drain for at most [`DRAIN_LIMIT`], and the settlement flush gets what is
//! left of [`DEADLINE`], so the process is gone within [`DEADLINE`] of the
//! signal however the two halves go. 10 s is Docker's default stop grace
//! period and compose's `stop_grace_period`; 9 s leaves a second for the
//! runtime and the exit itself.
//!
//! Anything the flush can't write by the deadline is logged and counted as
//! lost (`LedgerWriter::finish`), as it would be under the `SIGKILL` that
//! follows the grace period anyway.

use std::time::Duration;

use tokio::time::Instant;

/// From the shutdown signal to the process ending.
pub const DEADLINE: Duration = Duration::from_secs(9);
/// The longest the drain may take, so the flush always keeps
/// `DEADLINE - DRAIN_LIMIT` (3 s).
pub const DRAIN_LIMIT: Duration = Duration::from_secs(6);
/// After [`DRAIN_LIMIT`], how long `main` still waits for the accept loops
/// to finish aborting what was open. Each loop starts its own drain clock
/// when it sees the stop, a moment after the signal, and drops the
/// connections it aborts (writing their records) before it returns; this
/// keeps `main` from cancelling that, so the records land before the flush
/// starts. Only a loop stuck past it is cut off.
pub const ABORT_GRACE: Duration = Duration::from_millis(250);

/// When a shutdown began, and so when each of its halves must end.
#[derive(Debug, Clone, Copy)]
pub struct ShutdownClock {
    signalled: Instant,
}

impl ShutdownClock {
    /// A shutdown that begins now.
    #[must_use]
    pub fn start() -> Self {
        Self {
            signalled: Instant::now(),
        }
    }

    /// When the drain must stop waiting for open requests.
    #[must_use]
    pub fn drain_ends(&self) -> Instant {
        self.signalled + DRAIN_LIMIT
    }

    /// When `main` stops waiting for the accept loops:
    /// [`Self::drain_ends`] plus [`ABORT_GRACE`].
    #[must_use]
    pub fn servers_end(&self) -> Instant {
        self.drain_ends() + ABORT_GRACE
    }

    /// When the process must be done: the end of the flush.
    #[must_use]
    pub fn deadline(&self) -> Instant {
        self.signalled + DEADLINE
    }

    /// What is left until [`Self::deadline`], zero once it has passed.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.deadline().saturating_duration_since(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drain_leaves_the_flush_at_least_three_seconds() {
        assert_eq!(DEADLINE - DRAIN_LIMIT, Duration::from_secs(3));
        assert!(DEADLINE < Duration::from_secs(10), "inside Docker's 10 s");
    }

    #[tokio::test(start_paused = true)]
    async fn main_waits_past_the_drain_limit_for_the_aborts_and_the_flush_keeps_most_of_its_time() {
        // Arrange
        let clock = ShutdownClock::start();

        // Act
        tokio::time::sleep_until(clock.servers_end()).await;

        // Assert
        assert!(clock.servers_end() > clock.drain_ends());
        assert_eq!(clock.remaining(), Duration::from_millis(2_750));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_drain_leaves_the_rest_of_the_deadline_for_the_flush() {
        // Arrange
        let clock = ShutdownClock::start();

        // Act
        tokio::time::sleep_until(clock.drain_ends()).await;

        // Assert
        assert_eq!(clock.remaining(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_quick_drain_leaves_the_flush_more() {
        // Arrange
        let clock = ShutdownClock::start();

        // Act
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Assert
        assert_eq!(clock.remaining(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_remains_once_the_deadline_has_passed() {
        // Arrange
        let clock = ShutdownClock::start();

        // Act
        tokio::time::sleep(Duration::from_secs(12)).await;

        // Assert
        assert_eq!(clock.remaining(), Duration::ZERO);
    }
}
