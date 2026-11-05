//! Whether a request fits its budgets, given what has been spent. One rule
//! for both sources of spend: the locked counters in Postgres, and the
//! in-memory copy used during an outage (`outage`).

use super::counters::{Counters, Spent, SpentBy, stored};
use crate::{
    budget::{AdmitError, rules::Limit},
    money::Micros,
    policy::Enforcement,
};

/// What a request holds: its estimated cost and tokens (nothing in loose
/// mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Charge {
    pub(super) micros: Micros,
    pub(super) tokens: u64,
}

impl Charge {
    pub(super) const NOTHING: Self = Self {
        micros: Micros::ZERO,
        tokens: 0,
    };

    /// Whether this charge doesn't fit `limit` given `spent`: the limit is
    /// already reached (so a zero limit blocks everything), or adding the
    /// charge would pass it.
    pub(super) fn exceeds(self, limit: &Limit, spent: Spent) -> bool {
        let over =
            |spent: i64, charge: i64, cap: i64| spent >= cap || spent.saturating_add(charge) > cap;
        let micros = limit
            .micros
            .is_some_and(|cap| over(spent.micros, self.micros.get(), cap.get()));
        let tokens = limit
            .tokens
            .is_some_and(|cap| over(spent.tokens, self.tokens_stored(), stored(cap)));
        micros || tokens
    }

    pub(super) fn tokens_stored(self) -> i64 {
        stored(self.tokens)
    }
}

/// What admission checks a request against: each limit, and whether its
/// policy is `alert` (let it through, flagged) rather than `block`.
pub(super) struct Check {
    pub(super) counters: Counters,
    pub(super) limits: Vec<(Limit, bool)>,
}

impl Check {
    /// Judges a request holding `charge` against `spent`. Strict refuses a
    /// charge that doesn't fit; loose refuses only a budget already used
    /// up. Returns whether an `alert` limit was passed.
    pub(super) fn judge(
        &self,
        enforcement: Enforcement,
        charge: Charge,
        spent: &SpentBy,
    ) -> Result<bool, AdmitError> {
        let mut over_limit = false;
        for (limit, alert) in &self.limits {
            let spent = spent.of(self.counters.subject(limit.scope), limit.period);
            let refused = match enforcement {
                Enforcement::Strict => charge.exceeds(limit, spent),
                Enforcement::Loose => spent.reaches(limit),
            };
            if refused {
                if !alert {
                    return Err(exhausted(limit));
                }
                over_limit = true;
            }
        }
        Ok(over_limit)
    }
}

pub(super) fn exhausted(limit: &Limit) -> AdmitError {
    AdmitError::Exhausted {
        scope: limit.scope,
        period: limit.period,
    }
}
