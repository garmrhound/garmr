//! Log filter setup.

use tracing_subscriber::EnvFilter;

/// Usage records are accounting data: this directive keeps them whatever
/// `RUST_LOG` says (even `usage=off`). Turn them off in the sink, not here.
pub const USAGE_LOG_DIRECTIVE: &str = "usage=info";
const DEFAULT_LEVEL: &str = "info";

/// The log filter for `rust_log` (the `RUST_LOG` value, if set), plus whether
/// that value was invalid and the default was used instead.
#[must_use]
pub fn log_filter(rust_log: Option<&str>) -> (EnvFilter, bool) {
    let (filter, invalid) = match rust_log.map(EnvFilter::try_new) {
        Some(Ok(filter)) => (filter, false),
        Some(Err(_)) => (EnvFilter::new(DEFAULT_LEVEL), true),
        None => (EnvFilter::new(DEFAULT_LEVEL), false),
    };
    let filter = match USAGE_LOG_DIRECTIVE.parse() {
        Ok(directive) => filter.add_directive(directive),
        Err(_) => filter, // unreachable: pinned by a test
    };
    (filter, invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_directive_parses() {
        assert!(
            USAGE_LOG_DIRECTIVE
                .parse::<tracing_subscriber::filter::Directive>()
                .is_ok()
        );
    }

    #[test]
    fn usage_records_survive_a_warn_only_filter() {
        let (filter, invalid) = log_filter(Some("warn"));

        assert!(!invalid);
        assert!(filter.to_string().contains(USAGE_LOG_DIRECTIVE));
    }

    #[test]
    fn invalid_rust_log_falls_back_and_is_reported() {
        let (filter, invalid) = log_filter(Some("=[nonsense"));

        assert!(invalid);
        assert!(filter.to_string().contains("info"));
    }

    #[test]
    fn missing_rust_log_is_not_invalid() {
        assert!(!log_filter(None).1);
    }
}
