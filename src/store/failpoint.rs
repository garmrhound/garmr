//! Failure injection for the settlement guarantee's tests: a plan that
//! fails chosen await points of one gate or one writer, each planned entry
//! once (`once`), or one after another (`in_order`).
//!
//! Compiled only with the `failpoints` feature, which the crate's own
//! dev-dependency turns on for tests; a release build has [`Failpoints`] as
//! an empty type whose [`Failpoints::hit`] always passes. The plan belongs
//! to one gate (`PgBudgetGate::with_failpoints`) or one writer
//! (`ledger_with_failpoints`), never to the process, so the other tests in
//! `tests/it`, which share one process, never see it.

/// An await point of admission or settlement that a test can make fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failpoint {
    /// Waiting for a pool connection.
    AdmitConnect,
    /// The reservation's `BEGIN`.
    AdmitBegin,
    /// Locking the request's spend counters.
    AdmitLock,
    /// Reading the live budget claims on the locked counters (and deleting
    /// dead ones).
    AdmitClaims,
    /// Holding the charge and writing the `reserve` entry.
    AdmitReserve,
    /// The `COMMIT`, never sent: the connection dies first, so Postgres
    /// rolls the transaction back.
    AdmitCommitUnsent,
    /// The `COMMIT`, sent and applied, its answer lost.
    AdmitCommitAnswerLost,
    /// Asking another connection whether an unanswered `COMMIT` went
    /// through.
    AdmitLookup,
    /// One settlement's `BEGIN` (`ledger::write`).
    SettleBegin,
    /// A `reserve` written with its settle: a loose ticket's zero one, or
    /// a far-zone one (the name predates the far zone).
    SettleLooseReserve,
    /// The `settle` entry.
    SettleInsert,
    /// Locking the spend counters the settlement moves.
    SettleLock,
    /// Moving the counters by `final − held`.
    SettleCount,
    /// The `COMMIT`, never sent: Postgres rolls the settlement back.
    SettleCommitUnsent,
    /// The `COMMIT`, sent and applied, its answer lost.
    SettleCommitAnswerLost,
    /// A batch's `BEGIN` (`batch::write_batch`).
    BatchBegin,
    /// A batch's `settle` entries.
    BatchInsert,
    /// A batch's counter moves.
    BatchCount,
    /// A batch's `COMMIT`, never sent.
    BatchCommitUnsent,
    /// A batch's `COMMIT`, sent and applied, its answer lost.
    BatchCommitAnswerLost,
    /// Replaying a hold buffered during an outage: its `BEGIN`
    /// (`gate::write_hold`).
    ReplayHoldBegin,
    /// The replayed hold's counter locks.
    ReplayHoldLock,
    /// The replayed hold's counter move and `reserve` entry.
    ReplayHoldReserve,
    /// The replayed hold's `COMMIT`, never sent.
    ReplayHoldCommitUnsent,
    /// The replayed hold's `COMMIT`, sent and applied, its answer lost.
    ReplayHoldCommitAnswerLost,
}

#[cfg(feature = "failpoints")]
impl Failpoint {
    /// Every admission point, in the order a reservation reaches them.
    pub const ADMIT: [Failpoint; 8] = [
        Failpoint::AdmitConnect,
        Failpoint::AdmitBegin,
        Failpoint::AdmitLock,
        Failpoint::AdmitClaims,
        Failpoint::AdmitReserve,
        Failpoint::AdmitCommitUnsent,
        Failpoint::AdmitCommitAnswerLost,
        Failpoint::AdmitLookup,
    ];

    /// Every point of one strict settlement's write, in order (a loose
    /// one also reaches [`Failpoint::SettleLooseReserve`] after `BEGIN`).
    pub const SETTLE: [Failpoint; 6] = [
        Failpoint::SettleBegin,
        Failpoint::SettleInsert,
        Failpoint::SettleLock,
        Failpoint::SettleCount,
        Failpoint::SettleCommitUnsent,
        Failpoint::SettleCommitAnswerLost,
    ];

    /// Every point of a strict batch's write, in order.
    pub const BATCH: [Failpoint; 5] = [
        Failpoint::BatchBegin,
        Failpoint::BatchInsert,
        Failpoint::BatchCount,
        Failpoint::BatchCommitUnsent,
        Failpoint::BatchCommitAnswerLost,
    ];

    /// Every point of a buffered hold's replay, in order.
    pub const REPLAY_HOLD: [Failpoint; 5] = [
        Failpoint::ReplayHoldBegin,
        Failpoint::ReplayHoldLock,
        Failpoint::ReplayHoldReserve,
        Failpoint::ReplayHoldCommitUnsent,
        Failpoint::ReplayHoldCommitAnswerLost,
    ];
}

#[cfg(feature = "failpoints")]
mod armed {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::Failpoint;

    /// The points one instance fails, each planned entry once.
    #[derive(Clone, Debug, Default)]
    pub struct Failpoints {
        plan: Arc<Vec<(Failpoint, AtomicBool)>>,
        /// Whether an entry fails only once every entry before it has.
        in_order: bool,
    }

    impl Failpoints {
        /// Fails each of `points` the first time it is reached. A point
        /// listed twice still fails once: plan repeats with [`Self::in_order`].
        #[must_use]
        pub fn once(points: &[Failpoint]) -> Self {
            Self {
                plan: Arc::new(
                    points
                        .iter()
                        .map(|point| (*point, AtomicBool::new(false)))
                        .collect(),
                ),
                in_order: false,
            }
        }

        /// Fails `points` one after another: an entry fails only once
        /// every entry before it has, so a point may be planned twice and
        /// a later point can fail a retry of what an earlier one failed.
        #[must_use]
        pub fn in_order(points: &[Failpoint]) -> Self {
            Self {
                in_order: true,
                ..Self::once(points)
            }
        }

        /// A connection reset at `point` if the plan fails it and hasn't yet.
        pub(in crate::store) fn hit(&self, point: Failpoint) -> Result<(), sqlx::Error> {
            let armed = if self.in_order {
                // Only the first entry not yet fired is armed.
                self.plan
                    .iter()
                    .find(|(_, fired)| !fired.load(Ordering::SeqCst))
                    .is_some_and(|(planned, fired)| {
                        *planned == point && !fired.swap(true, Ordering::SeqCst)
                    })
            } else {
                self.plan
                    .iter()
                    .find(|(planned, _)| *planned == point)
                    .is_some_and(|(_, fired)| !fired.swap(true, Ordering::SeqCst))
            };
            if armed {
                return Err(sqlx::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "injected failure",
                )));
            }
            Ok(())
        }

        /// Whether every planned point was reached (a test that plans a
        /// point the code never reaches proves nothing).
        #[must_use]
        pub fn all_fired(&self) -> bool {
            self.plan
                .iter()
                .all(|(_, fired)| fired.load(Ordering::SeqCst))
        }
    }
}

#[cfg(feature = "failpoints")]
pub use armed::Failpoints;

/// Without the `failpoints` feature: nothing to plan, nothing ever fails.
#[cfg(not(feature = "failpoints"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct Failpoints {
    _none: (),
}

#[cfg(not(feature = "failpoints"))]
impl Failpoints {
    #[inline]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    pub(in crate::store) fn hit(self, _point: Failpoint) -> Result<(), sqlx::Error> {
        Ok(())
    }
}

#[cfg(all(test, feature = "failpoints"))]
mod tests {
    use super::*;

    #[test]
    fn a_planned_point_fails_once_and_others_never() {
        // Arrange
        let points = Failpoints::once(&[Failpoint::AdmitLock]);

        // Act
        let first = points.hit(Failpoint::AdmitLock);
        let second = points.hit(Failpoint::AdmitLock);
        let other = points.hit(Failpoint::AdmitBegin);

        // Assert
        assert!(matches!(first, Err(sqlx::Error::Io(_))));
        assert!(second.is_ok());
        assert!(other.is_ok());
        assert!(points.all_fired());
    }

    #[test]
    fn points_in_order_fail_one_after_another_and_may_repeat() {
        // Arrange
        let points = Failpoints::in_order(&[
            Failpoint::SettleCommitAnswerLost,
            Failpoint::SettleInsert,
            Failpoint::SettleInsert,
        ]);

        // Act: the insert is not yet armed, then the commit fails, then
        // the insert twice, then nothing.
        let early_insert = points.hit(Failpoint::SettleInsert);
        let commit = points.hit(Failpoint::SettleCommitAnswerLost);
        let first_retry = points.hit(Failpoint::SettleInsert);
        let second_retry = points.hit(Failpoint::SettleInsert);
        let third_retry = points.hit(Failpoint::SettleInsert);

        // Assert
        assert!(early_insert.is_ok());
        assert!(commit.is_err());
        assert!(first_retry.is_err());
        assert!(second_retry.is_err());
        assert!(third_retry.is_ok());
        assert!(points.all_fired());
    }

    #[test]
    fn an_unreached_point_is_reported() {
        // Arrange
        let points = Failpoints::once(&[Failpoint::AdmitLookup]);

        // Act
        let reached = points.hit(Failpoint::AdmitConnect);

        // Assert
        assert!(reached.is_ok());
        assert!(!points.all_fired());
    }
}
