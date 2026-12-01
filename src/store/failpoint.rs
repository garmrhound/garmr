//! Failure injection for the settlement guarantee's tests: a plan that
//! fails chosen await points of one gate or one writer, each once.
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
    /// A loose ticket's zero `reserve`, written with its settle.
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
}

impl Failpoint {
    /// Every admission point, in the order a reservation reaches them.
    pub const ADMIT: [Failpoint; 7] = [
        Failpoint::AdmitConnect,
        Failpoint::AdmitBegin,
        Failpoint::AdmitLock,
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
}

#[cfg(feature = "failpoints")]
mod armed {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::Failpoint;

    /// The points one instance fails, each once.
    #[derive(Clone, Debug, Default)]
    pub struct Failpoints {
        plan: Arc<Vec<(Failpoint, AtomicBool)>>,
    }

    impl Failpoints {
        /// Fails each of `points` the first time it is reached.
        #[must_use]
        pub fn once(points: &[Failpoint]) -> Self {
            Self {
                plan: Arc::new(
                    points
                        .iter()
                        .map(|point| (*point, AtomicBool::new(false)))
                        .collect(),
                ),
            }
        }

        /// A connection reset at `point` if the plan fails it and hasn't yet.
        pub(in crate::store) fn hit(&self, point: Failpoint) -> Result<(), sqlx::Error> {
            let armed = self
                .plan
                .iter()
                .find(|(planned, _)| *planned == point)
                .is_some_and(|(_, fired)| !fired.swap(true, Ordering::SeqCst));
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
