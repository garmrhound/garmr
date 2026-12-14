//! Spend counters kept in memory: the outage path's copy of Postgres's
//! counters (`outage`), and the only counters in ephemeral mode
//! (`memory`). One type, so both judge by the same numbers the same way
//! (`check`).

use std::collections::HashMap;

use time::UtcDateTime;

use super::counters::{CounterKey, Counters, Delta, Spent, SpentBy};
use crate::period::PeriodStarts;

/// How many counter changes between sweeps of past periods' counters.
const PRUNE_EVERY: u32 = 4096;

/// Spend by counter, in memory. A counter never seen has spent nothing.
#[derive(Debug, Default)]
pub(super) struct SpendCounters {
    spent: HashMap<CounterKey, Spent>,
    changes: u32,
}

impl SpendCounters {
    /// The nine counters' spend; a counter never seen has spent nothing.
    pub(super) fn spent(&self, counters: &Counters) -> SpentBy {
        counters
            .entries()
            .iter()
            .map(|&(subject, period, start)| {
                let spent = self
                    .spent
                    .get(&(subject, period, start))
                    .copied()
                    .unwrap_or_default();
                ((subject, period), spent)
            })
            .collect()
    }

    /// Moves all nine by `delta`, never below zero, as the database does.
    pub(super) fn add(&mut self, counters: &Counters, delta: Delta) {
        for key in counters.entries() {
            self.add_to(*key, delta);
        }
        self.changes += 1;
        if self.changes >= PRUNE_EVERY {
            self.prune(PeriodStarts::at(UtcDateTime::now()));
        }
    }

    /// Moves one counter by `delta`, never below zero.
    pub(super) fn add_to(&mut self, key: CounterKey, delta: Delta) {
        let spent = self.spent.entry(key).or_default();
        *spent = Spent {
            micros: spent.micros.saturating_add(delta.micros).max(0),
            tokens: spent.tokens.saturating_add(delta.tokens).max(0),
            #[cfg(feature = "mcp")]
            tool_calls: spent.tool_calls.saturating_add(delta.tool_calls).max(0),
        };
    }

    /// Replaces every counter of the periods `starts` names with `spent`,
    /// as read from Postgres: a counter of those periods that `spent`
    /// leaves out has spent nothing. Counters of other periods are kept.
    pub(super) fn replace(
        &mut self,
        starts: PeriodStarts,
        spent: impl IntoIterator<Item = (CounterKey, Spent)>,
    ) {
        self.spent
            .retain(|&(_, period, start), _| start != starts.get(period));
        self.spent.extend(
            spent
                .into_iter()
                .filter(|&((_, period, start), _)| start == starts.get(period)),
        );
    }

    /// One counter's spend (tests only, through `Outage::spent_in_memory`).
    #[cfg(any(test, feature = "failpoints"))]
    pub(super) fn get(&self, key: &CounterKey) -> Spent {
        self.spent.get(key).copied().unwrap_or_default()
    }

    /// Sets counters' spend outright (startup only).
    pub(super) fn extend(&mut self, spent: impl IntoIterator<Item = (CounterKey, Spent)>) {
        self.spent.extend(spent);
    }

    /// Forgets counters of periods that have ended; no request checks them.
    fn prune(&mut self, current: PeriodStarts) {
        self.spent
            .retain(|&(_, period, start), _| start >= current.get(period));
        self.changes = 0;
    }
}

#[cfg(test)]
mod tests {
    use time::{Date, macros::utc_datetime};
    use uuid::Uuid;

    use super::*;
    use crate::{identity::test_support::alice, period::Period};

    const AT: UtcDateTime = utc_datetime!(2026-11-06 12:00);

    fn counters() -> Counters {
        Counters::of(&alice(), PeriodStarts::at(AT))
    }

    #[test]
    fn spend_is_added_to_all_nine_counters_and_never_goes_below_zero() {
        // Arrange
        let mut spend = SpendCounters::default();

        // Act
        spend.add(
            &counters(),
            Delta {
                micros: 700,
                tokens: 7,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            },
        );
        let after_add = spend.spent(&counters());
        spend.add(
            &counters(),
            Delta {
                micros: -900,
                tokens: -9,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            },
        );
        let after_refund = spend.spent(&counters());

        // Assert
        let who = alice();
        for subject in [who.org_id, who.team_id, who.membership_id] {
            for period in Period::ALL {
                let added = after_add.of(subject, period);
                assert_eq!((added.micros, added.tokens), (700, 7));
                let refunded = after_refund.of(subject, period);
                assert_eq!((refunded.micros, refunded.tokens), (0, 0));
            }
        }
    }

    #[test]
    fn a_resync_replaces_the_current_periods_and_keeps_the_others() {
        // Arrange: spend this day and on a day long gone.
        let mut spend = SpendCounters::default();
        let starts = PeriodStarts::at(AT);
        let today = starts.get(Period::Daily);
        let old: Date = time::macros::date!(2026 - 01 - 01);
        let (counted, dropped, kept) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let five = Spent {
            micros: 5,
            tokens: 1,
            #[cfg(feature = "mcp")]
            tool_calls: 0,
        };
        spend.extend([
            ((counted, Period::Daily, today), five),
            ((dropped, Period::Daily, today), five),
            ((kept, Period::Daily, old), five),
        ]);
        let read = Spent {
            micros: 40,
            tokens: 4,
            #[cfg(feature = "mcp")]
            tool_calls: 0,
        };

        // Act: Postgres says `counted` spent 40 today, and says nothing of
        // `dropped` (nothing spent) or of an old day.
        spend.replace(
            starts,
            [
                ((counted, Period::Daily, today), read),
                ((dropped, Period::Daily, old), read),
            ],
        );

        // Assert
        assert_eq!(spend.get(&(counted, Period::Daily, today)).micros, 40);
        assert_eq!(spend.get(&(dropped, Period::Daily, today)).micros, 0);
        assert_eq!(spend.get(&(kept, Period::Daily, old)).micros, 5);
        assert_eq!(spend.get(&(dropped, Period::Daily, old)).micros, 0);
    }

    #[test]
    fn past_periods_are_swept_from_memory() {
        // Arrange: spend on a day long gone.
        let mut spend = SpendCounters::default();
        let old: Date = time::macros::date!(2026 - 01 - 01);
        spend.extend([(
            (Uuid::from_u128(1), Period::Daily, old),
            Spent {
                micros: 5,
                tokens: 0,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            },
        )]);

        // Act
        spend.prune(PeriodStarts::at(AT));

        // Assert
        assert!(spend.spent.is_empty());
    }
}
