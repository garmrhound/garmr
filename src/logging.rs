//! Log filter setup.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use tracing_subscriber::EnvFilter;

/// Usage records are accounting data: this directive keeps them whatever
/// `RUST_LOG` says (even `usage=off`). Turn them off in the sink, not here.
pub const USAGE_LOG_DIRECTIVE: &str = "usage=info";
/// sqlx warns about each `DATABASE_URL` query parameter it doesn't know with
/// the parameter's value in the event (a libpq `sslpassword`, say), and reads
/// the URL again each time it is asked to. Off, whatever `RUST_LOG` says.
pub const SQLX_URL_PARSE_DIRECTIVE: &str = "sqlx_postgres::options::parse=off";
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
    // Added last, so a directive of the same target in `RUST_LOG` is replaced.
    let filter = [USAGE_LOG_DIRECTIVE, SQLX_URL_PARSE_DIRECTIVE]
        .into_iter()
        .fold(filter, |filter, text| match text.parse() {
            Ok(directive) => filter.add_directive(directive),
            Err(_) => filter, // unreachable: pinned by tests
        });
    (filter, invalid)
}

/// Lets one event through per wall-clock window (a second, unless made
/// with [`LogThrottle::per`]) and counts the rest. Shared by the gateway's
/// and the admin API's authentication layers, the writer's replay log, the
/// "no such route" log, and the far zone's cut-short passes and claim
/// failures.
#[derive(Debug)]
pub(crate) struct LogThrottle {
    current_window: AtomicU64,
    suppressed: AtomicU64,
    window_secs: u64,
}

impl LogThrottle {
    pub(crate) const fn new() -> Self {
        Self::per(1)
    }

    /// One event per `window_secs` wall-clock seconds (at least one).
    pub(crate) const fn per(window_secs: u64) -> Self {
        Self {
            current_window: AtomicU64::new(u64::MAX),
            suppressed: AtomicU64::new(0),
            window_secs: if window_secs == 0 { 1 } else { window_secs },
        }
    }

    /// `Some(suppressed count)` if this event may be logged now.
    pub(crate) fn allow(&self) -> Option<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        self.allow_at(now)
    }

    fn allow_at(&self, second: u64) -> Option<u64> {
        let window = second / self.window_secs;
        if self.current_window.swap(window, Ordering::Relaxed) == window {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            None
        } else {
            Some(self.suppressed.swap(0, Ordering::Relaxed))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        str::FromStr,
        sync::{Arc, Mutex},
    };

    use sqlx::postgres::PgConnectOptions;
    use tracing_subscriber::fmt::MakeWriter;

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

    /// Everything sqlx logs while it reads `DATABASE_URL` as `url`, under the
    /// filter for `rust_log`.
    fn logged_while_reading(rust_log: Option<&str>, url: &str) -> String {
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);

        impl io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .expect("not poisoned")
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> MakeWriter<'a> for Captured {
            type Writer = Self;

            fn make_writer(&'a self) -> Self {
                self.clone()
            }
        }

        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(log_filter(rust_log).0)
            .with_writer(captured.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let _ = PgConnectOptions::from_str(url);
        });

        let bytes = captured.0.lock().expect("not poisoned").clone();
        String::from_utf8(bytes).expect("utf-8")
    }

    #[test]
    fn sqlx_never_logs_the_value_of_a_connect_parameter_it_ignores() {
        // Arrange: libpq's `sslpassword` is a secret sqlx doesn't know, and it
        // warns with the key and the value of every parameter it doesn't.
        let url = "postgres://u:p@127.0.0.1/g?sslpassword=hunter2-SECRET";

        for rust_log in [
            None,
            Some("warn"),
            Some("trace"),
            Some("sqlx_postgres=trace"),
            Some("sqlx_postgres::options::parse=trace"),
            Some("=[nonsense"),
        ] {
            // Act
            let logged = logged_while_reading(rust_log, url);

            // Assert
            assert!(!logged.contains("hunter2-SECRET"), "{rust_log:?}: {logged}");
        }
    }

    #[test]
    fn the_sqlx_directive_parses() {
        assert!(
            SQLX_URL_PARSE_DIRECTIVE
                .parse::<tracing_subscriber::filter::Directive>()
                .is_ok()
        );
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

    #[test]
    fn a_throttle_per_minute_allows_one_line_per_minute_and_counts_the_rest() {
        // Arrange
        let throttle = LogThrottle::per(60);

        // Act and Assert: one line in each 60 s window, the rest counted.
        assert_eq!(throttle.allow_at(120), Some(0));
        assert_eq!(throttle.allow_at(121), None);
        assert_eq!(throttle.allow_at(179), None);
        assert_eq!(throttle.allow_at(180), Some(2));
        assert_eq!(throttle.allow_at(200), None);
    }

    #[test]
    fn a_throttle_window_of_zero_seconds_is_one_second() {
        let throttle = LogThrottle::per(0);
        assert_eq!(throttle.allow_at(5), Some(0));
        assert_eq!(throttle.allow_at(5), None);
        assert_eq!(throttle.allow_at(6), Some(1));
    }

    #[test]
    fn rejection_log_throttle_allows_one_line_per_second_and_counts_the_rest() {
        let throttle = LogThrottle::new();

        assert_eq!(throttle.allow_at(10), Some(0));
        assert_eq!(throttle.allow_at(10), None);
        assert_eq!(throttle.allow_at(10), None);
        assert_eq!(
            throttle.allow_at(11),
            Some(2),
            "reports the 2 suppressed lines"
        );
        assert_eq!(throttle.allow_at(11), None);
    }
}
