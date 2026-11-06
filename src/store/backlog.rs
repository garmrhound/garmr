//! Back-pressure from the settlement queue to admission.
//!
//! Every admitted request ends in one settlement, so the queue must have
//! room for the settlements of every request in flight, not only those
//! already queued. [`Backlog`] counts both (`queued` belongs to the ledger
//! sink; `in_flight` is moved here: up as the gate starts on a request, back
//! down if it isn't admitted, and down when the sink hands the settlement
//! over), and a request that would take their sum past the high-water mark
//! is refused. A settlement then never meets a full queue.
//!
//! The mark also caps how many requests one gateway can have in flight:
//! three quarters of `database.settle_queue_entries`.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// The share of the queue that queued plus in-flight settlements may take
/// before admission pushes back. The rest absorbs a race of admissions.
const HIGH_WATER_PERCENT: usize = 75;

pub(super) struct Backlog {
    queued: Arc<AtomicUsize>,
    in_flight: AtomicUsize,
    high_water: usize,
    /// At the mark at the last look; logged on each change.
    backed_up: AtomicBool,
}

impl Backlog {
    pub(super) fn new(queued: Arc<AtomicUsize>, capacity: usize) -> Self {
        Self {
            queued,
            in_flight: AtomicUsize::new(0),
            high_water: (capacity.saturating_mul(HIGH_WATER_PERCENT) / 100).max(1),
            backed_up: AtomicBool::new(false),
        }
    }

    /// Keeps room for one request's settlement before it is admitted:
    /// counts it in flight first, then, if `may_refuse` and that puts the
    /// backlog past the mark, gives the room back and refuses. Counting
    /// first makes the check and the count one step, so a burst can't all
    /// pass the check together. The room is given back when the [`Slot`]
    /// drops, unless it was kept (the request was admitted).
    pub(super) fn reserve(&self, may_refuse: bool) -> Option<Slot<'_>> {
        let before = self.in_flight.fetch_add(1, Ordering::SeqCst);
        let slot = Slot(Some(self));
        let queued = self.queued.load(Ordering::SeqCst);
        let total = queued.saturating_add(before).saturating_add(1);
        let full = total > self.high_water;
        if self.backed_up.swap(full, Ordering::SeqCst) != full {
            if full {
                tracing::warn!(
                    queued,
                    in_flight = before,
                    high_water = self.high_water,
                    "settlements are backing up; new requests get 503 until the writer catches up"
                );
            } else {
                tracing::info!(
                    queued,
                    in_flight = before,
                    "settlements caught up; admitting again"
                );
            }
        }
        if full && may_refuse { None } else { Some(slot) }
    }

    /// Settlements queued, requests in flight, and the high-water mark.
    pub(super) fn stats(&self) -> (usize, usize, usize) {
        (
            self.queued.load(Ordering::Relaxed),
            self.in_flight.load(Ordering::Relaxed),
            self.high_water,
        )
    }

    /// A request's settlement was handed to the queue (or given up on).
    /// Never below zero: a ticket the gate didn't count (a test stand-in
    /// gate) moves nothing.
    pub(super) fn handed_over(&self) {
        let mut current = self.in_flight.load(Ordering::SeqCst);
        while current > 0 {
            match self.in_flight.compare_exchange_weak(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
}

/// Room kept for one request's settlement while it is being admitted.
/// Dropped, it gives the room back; [`Slot::keep`] keeps it until the
/// ledger sink hands the settlement over.
pub(super) struct Slot<'a>(Option<&'a Backlog>);

impl Slot<'_> {
    /// No backlog to keep room in (no ledger sink registered).
    pub(super) const NONE: Slot<'static> = Slot(None);

    /// The request was admitted: its room stays taken.
    pub(super) fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(backlog) = self.0.take() {
            backlog.handed_over();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backlog(capacity: usize) -> (Arc<AtomicUsize>, Backlog) {
        let queued = Arc::new(AtomicUsize::new(0));
        (Arc::clone(&queued), Backlog::new(queued, capacity))
    }

    fn in_flight(backlog: &Backlog) -> usize {
        backlog.in_flight.load(Ordering::SeqCst)
    }

    #[test]
    fn the_mark_is_three_quarters_of_the_queue() {
        // Arrange: 74 of 100 queued.
        let (queued, backlog) = backlog(100);
        queued.store(74, Ordering::SeqCst);

        // Act: the 75th fits; the 76th doesn't.
        let fits = backlog.reserve(true);
        let refused = backlog.reserve(true);

        // Assert
        assert!(fits.is_some());
        assert!(refused.is_none());
        assert_eq!(in_flight(&backlog), 1, "the refused one gave its room back");
    }

    #[test]
    fn room_is_given_back_unless_kept() {
        // Arrange
        let (_, backlog) = backlog(100);

        // Act
        drop(backlog.reserve(true));
        backlog.reserve(true).expect("room").keep();

        // Assert: the dropped one gave back; the kept one stays in flight
        // until its settlement is handed over.
        assert_eq!(in_flight(&backlog), 1);
        backlog.handed_over();
        assert_eq!(in_flight(&backlog), 0);
    }

    #[test]
    fn an_outage_admission_is_counted_but_never_refused() {
        // Arrange: already at the mark.
        let (queued, backlog) = backlog(100);
        queued.store(75, Ordering::SeqCst);

        // Act
        let slot = backlog.reserve(false);

        // Assert
        assert!(slot.is_some());
        assert_eq!(in_flight(&backlog), 1);
    }

    #[test]
    fn a_hand_over_the_gate_never_counted_moves_nothing() {
        // Arrange
        let (_, backlog) = backlog(100);

        // Act
        backlog.handed_over();

        // Assert
        assert_eq!(in_flight(&backlog), 0);
    }
}
