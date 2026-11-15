//! Money in responses: every `*_micros` field has a decimal dollar string
//! beside it, `*_usd`, equal to the micros ÷ 10⁶ exactly (`Micros`'
//! `Display`: `"12.50"`, `"0.000001"`). The stored rows, and so the audit
//! log, keep micros only.

use serde::Serialize;
use uuid::Uuid;

use crate::{
    admin::{Budget, PriceOverrideVersion},
    money::Micros,
};

/// `micros` as decimal dollars.
#[must_use]
pub fn usd(micros: i64) -> String {
    Micros::new(micros).to_string()
}

fn optional_usd(micros: Option<i64>) -> Option<String> {
    micros.map(usd)
}

/// A budget version, with `limit_usd`.
#[derive(Serialize)]
pub struct BudgetView {
    #[serde(flatten)]
    budget: Budget,
    limit_usd: Option<String>,
}

impl BudgetView {
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.budget.id
    }
}

impl From<Budget> for BudgetView {
    fn from(budget: Budget) -> Self {
        Self {
            limit_usd: optional_usd(budget.limit_micros),
            budget,
        }
    }
}

/// A price override version, with each rate in dollars per million tokens.
#[derive(Serialize)]
pub struct PriceOverrideView {
    #[serde(flatten)]
    version: PriceOverrideVersion,
    input_usd: Option<String>,
    output_usd: Option<String>,
    cache_write_5m_usd: Option<String>,
    cache_write_1h_usd: Option<String>,
    cache_read_usd: Option<String>,
}

impl PriceOverrideView {
    #[must_use]
    pub fn id(&self) -> Uuid {
        self.version.id
    }
}

impl From<PriceOverrideVersion> for PriceOverrideView {
    fn from(version: PriceOverrideVersion) -> Self {
        Self {
            input_usd: optional_usd(version.input_micros),
            output_usd: optional_usd(version.output_micros),
            cache_write_5m_usd: optional_usd(version.cache_write_5m_micros),
            cache_write_1h_usd: optional_usd(version.cache_write_1h_micros),
            cache_read_usd: optional_usd(version.cache_read_micros),
            version,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usd_is_the_micros_in_dollars_exactly() {
        for micros in [
            0,
            1,
            10,
            999_999,
            1_000_000,
            12_500_000,
            12_345_678,
            i64::MAX,
        ] {
            // Act
            let shown = usd(micros);

            // Assert: it parses back to the same micros.
            assert_eq!(Micros::parse_usd(&shown).unwrap().get(), micros, "{shown}");
        }
        assert_eq!(usd(12_500_000), "12.50");
        assert_eq!(usd(1), "0.000001");
    }
}
