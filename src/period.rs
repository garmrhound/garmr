//! Budget periods. All are in UTC, and a request is charged to the periods it
//! started in, even if it finishes after midnight (ADR 0002).

use serde::Deserialize;
use time::{Date, Duration, Month, UtcDateTime};

/// How often a budget resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    /// Midnight to midnight, UTC.
    Daily,
    /// ISO weeks: Monday 00:00 UTC to the next Monday.
    Weekly,
    /// The first of the month 00:00 UTC to the first of the next month.
    Monthly,
}

impl Period {
    /// Every period, in the fixed order used when locking spend counters.
    pub const ALL: [Self; 3] = [Self::Daily, Self::Weekly, Self::Monthly];

    /// The value stored in the database (`budgets.period`, `spend_counters.period`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }

    /// The period stored as `value`, the inverse of [`Period::as_str`].
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|period| period.as_str() == value)
    }

    /// The first day of the period that contains `at`.
    ///
    /// Takes `UtcDateTime`, not `OffsetDateTime`: converting an offset time
    /// to UTC can panic at the edges of the calendar, and the gateway's own
    /// clock (`UtcDateTime::now()`) is the only source of `at`, never a
    /// client-supplied time.
    #[must_use]
    pub fn start(self, at: UtcDateTime) -> Date {
        let date = at.date();
        let days_back = match self {
            Self::Daily => 0,
            Self::Weekly => date.weekday().number_days_from_monday(),
            Self::Monthly => date.day() - 1,
        };
        date.saturating_sub(Duration::days(i64::from(days_back)))
    }

    /// Midnight UTC at the start of the period after the one that contains
    /// `at`: when a budget of this period that refused at `at` resets.
    /// `None` only at the end of the calendar.
    #[must_use]
    pub fn next_start(self, at: UtcDateTime) -> Option<UtcDateTime> {
        let start = self.start(at);
        let next = match self {
            Self::Daily => start.next_day()?,
            Self::Weekly => start.checked_add(Duration::weeks(1))?,
            Self::Monthly => {
                let year = match start.month() {
                    Month::December => start.year().checked_add(1)?,
                    _ => start.year(),
                };
                Date::from_calendar_date(year, start.month().next(), 1).ok()?
            }
        };
        Some(next.midnight().as_utc())
    }
}

/// The start of each period for one instant, computed once per request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeriodStarts {
    daily: Date,
    weekly: Date,
    monthly: Date,
}

impl PeriodStarts {
    #[must_use]
    pub fn at(at: UtcDateTime) -> Self {
        Self {
            daily: Period::Daily.start(at),
            weekly: Period::Weekly.start(at),
            monthly: Period::Monthly.start(at),
        }
    }

    #[must_use]
    pub fn get(&self, period: Period) -> Date {
        match period {
            Period::Daily => self.daily,
            Period::Weekly => self.weekly,
            Period::Monthly => self.monthly,
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::{date, datetime, utc_datetime};

    use super::*;

    #[test]
    fn daily_starts_at_utc_midnight() {
        // Arrange
        let cases = [
            (utc_datetime!(2026-11-05 00:00:00), date!(2026 - 11 - 05)),
            (
                utc_datetime!(2026-11-05 23:59:59.999_999_999),
                date!(2026 - 11 - 05),
            ),
            (utc_datetime!(2026-11-06 00:00:00), date!(2026 - 11 - 06)),
        ];

        for (at, expected) in cases {
            // Act
            let start = Period::Daily.start(at);

            // Assert
            assert_eq!(start, expected, "{at}");
        }
    }

    #[test]
    fn weekly_starts_on_the_iso_monday() {
        // Arrange
        let cases = [
            // Sunday last instant belongs to the week that began on Monday.
            (
                utc_datetime!(2026-11-08 23:59:59.999),
                date!(2026 - 11 - 02),
            ),
            // Monday midnight starts a new week.
            (utc_datetime!(2026-11-09 00:00:00), date!(2026 - 11 - 09)),
            // A week spanning New Year starts in the old year.
            (utc_datetime!(2027-01-01 12:00), date!(2026 - 12 - 28)),
            (utc_datetime!(2026-12-31 12:00), date!(2026 - 12 - 28)),
        ];

        for (at, expected) in cases {
            // Act
            let start = Period::Weekly.start(at);

            // Assert
            assert_eq!(start, expected, "{at}");
        }
    }

    #[test]
    fn monthly_starts_on_the_first() {
        // Arrange
        let cases = [
            (
                utc_datetime!(2026-11-30 23:59:59.999),
                date!(2026 - 11 - 01),
            ),
            (utc_datetime!(2026-12-01 00:00), date!(2026 - 12 - 01)),
            (utc_datetime!(2026-12-31 23:59:59), date!(2026 - 12 - 01)),
            (utc_datetime!(2027-01-01 00:00), date!(2027 - 01 - 01)),
            // Leap day.
            (utc_datetime!(2028-02-29 18:00), date!(2028 - 02 - 01)),
            (utc_datetime!(2028-03-01 00:00), date!(2028 - 03 - 01)),
        ];

        for (at, expected) in cases {
            // Act
            let start = Period::Monthly.start(at);

            // Assert
            assert_eq!(start, expected, "{at}");
        }
    }

    #[test]
    fn local_times_count_in_the_utc_period_they_fall_in() {
        // Arrange: 01:00 on 1 January in UTC+2 is still 31 December in UTC.
        let at = datetime!(2027-01-01 01:00 +02:00).to_utc();

        // Act
        let starts = PeriodStarts::at(at);

        // Assert
        assert_eq!(starts.get(Period::Daily), date!(2026 - 12 - 31));
        assert_eq!(starts.get(Period::Weekly), date!(2026 - 12 - 28));
        assert_eq!(starts.get(Period::Monthly), date!(2026 - 12 - 01));
    }

    #[test]
    fn a_daily_budget_resets_at_the_next_utc_midnight() {
        // Arrange
        let cases = [
            (
                utc_datetime!(2026-11-15 00:00),
                utc_datetime!(2026-11-16 00:00),
            ),
            (
                utc_datetime!(2026-11-15 23:59:59.999_999_999),
                utc_datetime!(2026-11-16 00:00),
            ),
            (
                utc_datetime!(2026-12-31 12:00),
                utc_datetime!(2027-01-01 00:00),
            ),
        ];

        for (at, expected) in cases {
            // Act
            let next = Period::Daily.next_start(at);

            // Assert
            assert_eq!(next, Some(expected), "{at}");
        }
    }

    #[test]
    fn a_weekly_budget_resets_at_the_next_iso_monday() {
        // Arrange
        let cases = [
            // Sunday 2026-11-15, Monday 2026-11-16.
            (
                utc_datetime!(2026-11-15 23:59),
                utc_datetime!(2026-11-16 00:00),
            ),
            (
                utc_datetime!(2026-11-16 00:00),
                utc_datetime!(2026-11-23 00:00),
            ),
            // Across New Year.
            (
                utc_datetime!(2027-01-01 12:00),
                utc_datetime!(2027-01-04 00:00),
            ),
        ];

        for (at, expected) in cases {
            // Act
            let next = Period::Weekly.next_start(at);

            // Assert
            assert_eq!(next, Some(expected), "{at}");
        }
    }

    #[test]
    fn a_monthly_budget_resets_on_the_next_first() {
        // Arrange
        let cases = [
            (
                utc_datetime!(2026-11-01 00:00),
                utc_datetime!(2026-12-01 00:00),
            ),
            (
                utc_datetime!(2026-12-31 23:59),
                utc_datetime!(2027-01-01 00:00),
            ),
            (
                utc_datetime!(2028-02-29 18:00),
                utc_datetime!(2028-03-01 00:00),
            ),
            (
                utc_datetime!(2027-01-31 12:00),
                utc_datetime!(2027-02-01 00:00),
            ),
        ];

        for (at, expected) in cases {
            // Act
            let next = Period::Monthly.next_start(at);

            // Assert
            assert_eq!(next, Some(expected), "{at}");
        }
    }

    #[test]
    fn no_reset_is_given_past_the_end_of_the_calendar() {
        // Arrange
        let last = Date::MAX.midnight().as_utc();

        // Act + Assert
        for period in Period::ALL {
            assert_eq!(period.next_start(last), None, "{period:?}");
        }
    }

    #[test]
    fn stored_names_are_lowercase() {
        assert_eq!(
            Period::ALL.map(Period::as_str),
            ["daily", "weekly", "monthly"]
        );
    }

    #[test]
    fn period_starts_match_each_period() {
        // Arrange
        let at = utc_datetime!(2026-11-05 10:30);

        // Act
        let starts = PeriodStarts::at(at);

        // Assert
        for period in Period::ALL {
            assert_eq!(starts.get(period), period.start(at), "{period:?}");
        }
    }
}
