//! Response fields that change a request's price, read as small enums.
//!
//! A value Anthropic adds later becomes `Unknown`, never a free string: it is
//! not echoed into logs, and pricing charges it conservatively (ADR 0001).

use serde::Serialize;

/// Parsing shared by the three enums.
pub(crate) trait Dimension: Copy + Eq {
    /// The value for anything unrecognised or contradictory.
    const UNKNOWN: Self;
    fn from_wire(value: &str) -> Self;
}

/// `usage.service_tier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    Standard,
    Priority,
    Batch,
    Unknown,
}

impl ServiceTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Priority => "priority",
            Self::Batch => "batch",
            Self::Unknown => "unknown",
        }
    }
}

impl Dimension for ServiceTier {
    const UNKNOWN: Self = Self::Unknown;

    fn from_wire(value: &str) -> Self {
        match value {
            "standard" => Self::Standard,
            "priority" => Self::Priority,
            "batch" => Self::Batch,
            _ => Self::Unknown,
        }
    }
}

/// `usage.inference_geo`: where the request ran. `us` costs more than `global`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceGeo {
    Global,
    Us,
    Unknown,
}

impl InferenceGeo {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Us => "us",
            Self::Unknown => "unknown",
        }
    }
}

impl Dimension for InferenceGeo {
    const UNKNOWN: Self = Self::Unknown;

    fn from_wire(value: &str) -> Self {
        match value {
            "global" => Self::Global,
            "us" => Self::Us,
            _ => Self::Unknown,
        }
    }
}

/// `usage.speed`: `fast` mode is priced higher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Speed {
    Standard,
    Fast,
    Unknown,
}

impl Speed {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fast => "fast",
            Self::Unknown => "unknown",
        }
    }
}

impl Dimension for Speed {
    const UNKNOWN: Self = Self::Unknown;

    fn from_wire(value: &str) -> Self {
        match value {
            "standard" => Self::Standard,
            "fast" => Self::Fast,
            _ => Self::Unknown,
        }
    }
}

/// OpenAI's `service_tier`, as a response reports it. Fast mode is
/// reported as `priority` (it was renamed from priority processing); a
/// reported `fast` reads as the same tier. Anything else, such as `scale`
/// or `auto`, is `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiServiceTier {
    Default,
    Flex,
    Priority,
    Ultrafast,
    Unknown,
}

impl OpenAiServiceTier {
    /// Every tier a catalog may price.
    pub const KNOWN: [Self; 4] = [Self::Default, Self::Flex, Self::Priority, Self::Ultrafast];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Flex => "flex",
            Self::Priority => "priority",
            Self::Ultrafast => "ultrafast",
            Self::Unknown => "unknown",
        }
    }
}

impl Dimension for OpenAiServiceTier {
    const UNKNOWN: Self = Self::Unknown;

    fn from_wire(value: &str) -> Self {
        match value {
            "default" => Self::Default,
            "flex" => Self::Flex,
            "priority" | "fast" => Self::Priority,
            "ultrafast" => Self::Ultrafast,
            _ => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_tiers_round_trip_and_fast_reads_as_priority() {
        // Act + Assert
        for tier in OpenAiServiceTier::KNOWN {
            assert_eq!(OpenAiServiceTier::from_wire(tier.as_str()), tier);
            assert_eq!(serde_json::to_value(tier).unwrap(), tier.as_str());
        }
        assert_eq!(
            OpenAiServiceTier::from_wire("fast"),
            OpenAiServiceTier::Priority
        );
        for other in ["scale", "auto", "batch", "Default", "unknown", ""] {
            assert_eq!(
                OpenAiServiceTier::from_wire(other),
                OpenAiServiceTier::Unknown,
                "{other}"
            );
        }
    }

    #[test]
    fn every_known_value_round_trips_through_its_wire_name() {
        // Arrange
        let tiers = [
            ServiceTier::Standard,
            ServiceTier::Priority,
            ServiceTier::Batch,
        ];
        let geos = [InferenceGeo::Global, InferenceGeo::Us];
        let speeds = [Speed::Standard, Speed::Fast];

        // Act + Assert
        for tier in tiers {
            assert_eq!(ServiceTier::from_wire(tier.as_str()), tier);
        }
        for geo in geos {
            assert_eq!(InferenceGeo::from_wire(geo.as_str()), geo);
        }
        for speed in speeds {
            assert_eq!(Speed::from_wire(speed.as_str()), speed);
        }
    }

    #[test]
    fn unknown_is_shown_as_unknown_and_never_matches_its_own_name() {
        // "unknown" on the wire is just another unrecognised value.
        assert_eq!(ServiceTier::Unknown.as_str(), "unknown");
        assert_eq!(InferenceGeo::Unknown.as_str(), "unknown");
        assert_eq!(Speed::Unknown.as_str(), "unknown");
        assert_eq!(ServiceTier::from_wire("Standard"), ServiceTier::Unknown);
    }

    #[test]
    fn serde_names_match_as_str() {
        for tier in [
            ServiceTier::Standard,
            ServiceTier::Priority,
            ServiceTier::Batch,
            ServiceTier::Unknown,
        ] {
            assert_eq!(serde_json::to_value(tier).unwrap(), tier.as_str());
        }
        for geo in [
            InferenceGeo::Global,
            InferenceGeo::Us,
            InferenceGeo::Unknown,
        ] {
            assert_eq!(serde_json::to_value(geo).unwrap(), geo.as_str());
        }
        for speed in [Speed::Standard, Speed::Fast, Speed::Unknown] {
            assert_eq!(serde_json::to_value(speed).unwrap(), speed.as_str());
        }
    }
}
