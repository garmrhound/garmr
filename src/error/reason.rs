//! Stable refusal reason codes (milestone 4b, decision 4): one per cause of
//! an error Garmr writes itself, sent as `error.garmr.reason` in both error
//! shapes and in the [`REASON_HEADER`] header.
//!
//! The strings are an API: clients branch on them. A code is never renamed
//! or reused for another cause; a new cause gets a new code. The table of
//! codes, with what a client should do next, is in `docs/clients.md`.

use axum::http::HeaderName;

/// Response header carrying the reason code of an error Garmr wrote.
pub const REASON_HEADER: HeaderName = HeaderName::from_static("x-garmr-reason");

/// Why Garmr refused or failed a request. Closed: every
/// [`GatewayError`](super::GatewayError) maps to exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReasonCode {
    /// No gateway key was sent.
    MissingApiKey,
    /// The gateway key is unknown, revoked or expired.
    InvalidApiKey,
    /// The gateway serves no such path.
    UnknownRoute,
    /// The request body is malformed or uses something Garmr refuses.
    InvalidRequest,
    /// One named request field is invalid (OpenAI's `param`).
    InvalidField,
    /// No provider on this route serves the requested model.
    ModelNotFound,
    /// The request body is over the gateway's limit.
    RequestTooLarge,
    /// The request's body didn't arrive within the gateway's deadline.
    RequestTimeout,
    /// The provider couldn't be reached or refused the operator's key.
    UpstreamUnavailable,
    /// The provider didn't answer in time.
    UpstreamTimeout,
    /// The provider answered with an error whose body Garmr replaced.
    UpstreamError,
    /// The key store couldn't be consulted.
    AuthUnavailable,
    /// A budget is used up (or this request's estimate doesn't fit it).
    BudgetExhausted,
    /// The budget store is unavailable or behind.
    BudgetUnavailable,
    /// Too many large bodies are being read at once.
    GatewayBusy,
    /// The model has no price, and the policy refuses unpriced models.
    ModelNotPriced,
    /// The request's provider has no prices at all.
    ProviderNotPriced,
    /// The request's cost can't be estimated.
    CostNotEstimable,
    /// Anything else that went wrong inside the gateway.
    InternalError,
    /// A model alias's provider failed before the first byte: a pinned
    /// alias's one, or every target of one with several (ADR 0006).
    AliasUnavailable,
}

impl ReasonCode {
    /// Every code, in the order `docs/clients.md` lists them.
    pub const ALL: [Self; 20] = [
        Self::MissingApiKey,
        Self::InvalidApiKey,
        Self::UnknownRoute,
        Self::InvalidRequest,
        Self::InvalidField,
        Self::ModelNotFound,
        Self::RequestTooLarge,
        Self::RequestTimeout,
        Self::UpstreamUnavailable,
        Self::UpstreamTimeout,
        Self::UpstreamError,
        Self::AuthUnavailable,
        Self::BudgetExhausted,
        Self::BudgetUnavailable,
        Self::GatewayBusy,
        Self::ModelNotPriced,
        Self::ProviderNotPriced,
        Self::CostNotEstimable,
        Self::InternalError,
        Self::AliasUnavailable,
    ];

    /// The stable snake_case string sent to clients.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingApiKey => "missing_api_key",
            Self::InvalidApiKey => "invalid_api_key",
            Self::UnknownRoute => "unknown_route",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidField => "invalid_field",
            Self::ModelNotFound => "model_not_found",
            Self::RequestTooLarge => "request_too_large",
            Self::RequestTimeout => "request_timeout",
            Self::UpstreamUnavailable => "upstream_unavailable",
            Self::UpstreamTimeout => "upstream_timeout",
            Self::UpstreamError => "upstream_error",
            Self::AuthUnavailable => "auth_unavailable",
            Self::BudgetExhausted => "budget_exhausted",
            Self::BudgetUnavailable => "budget_unavailable",
            Self::GatewayBusy => "gateway_busy",
            Self::ModelNotPriced => "model_not_priced",
            Self::ProviderNotPriced => "provider_not_priced",
            Self::CostNotEstimable => "cost_not_estimable",
            Self::InternalError => "internal_error",
            Self::AliasUnavailable => "alias_unavailable",
        }
    }
}

impl std::fmt::Display for ReasonCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_code_is_unique_snake_case_ascii() {
        // Act
        let strings: Vec<_> = ReasonCode::ALL.iter().map(|code| code.as_str()).collect();

        // Assert
        let unique: HashSet<_> = strings.iter().collect();
        assert_eq!(unique.len(), strings.len(), "{strings:?}");
        for code in strings {
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
            assert!(!code.starts_with('_') && !code.ends_with('_'), "{code}");
        }
    }

    #[test]
    fn the_codes_are_the_frozen_strings() {
        // Assert: a change here breaks clients; add a code, never rename one.
        let strings: Vec<_> = ReasonCode::ALL.iter().map(|code| code.as_str()).collect();
        assert_eq!(
            strings,
            [
                "missing_api_key",
                "invalid_api_key",
                "unknown_route",
                "invalid_request",
                "invalid_field",
                "model_not_found",
                "request_too_large",
                "request_timeout",
                "upstream_unavailable",
                "upstream_timeout",
                "upstream_error",
                "auth_unavailable",
                "budget_exhausted",
                "budget_unavailable",
                "gateway_busy",
                "model_not_priced",
                "provider_not_priced",
                "cost_not_estimable",
                "internal_error",
                "alias_unavailable",
            ]
        );
    }

    #[test]
    fn the_header_name_is_x_garmr_reason() {
        assert_eq!(REASON_HEADER.as_str(), "x-garmr-reason");
        assert_eq!(ReasonCode::GatewayBusy.to_string(), "gateway_busy");
    }
}
