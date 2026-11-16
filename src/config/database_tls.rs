//! The rule for a database URL that reaches a server beyond this host: its
//! TLS must be verified, or the file opts out with
//! `[database] allow_insecure_tls`. Beside the `[database]` validation, so
//! `config` doesn't import `store`; `main` and `garmr check` warn through
//! `DatabaseConfig::is_cleartext_remote`.
//!
//! Only `sslmode=verify-full` counts as verified. Under sqlx, `verify-ca`
//! checks the chain against the bundled public roots as well as
//! `sslrootcert`, and no hostname, so any publicly trusted certificate
//! passes it: no protection from someone on the path.
//!
//! The URL is read the way connecting reads it (`PgConnectOptions`), so the
//! verdict matches where the connection goes, including `host=` and
//! `hostaddr=` parameters and the `PGHOST`, `PGHOSTADDR` and `PGSSLMODE`
//! variables for what the URL leaves out.

use std::{net::IpAddr, str::FromStr};

use sqlx::postgres::{PgConnectOptions, PgSslMode};

use super::ConfigError;

/// Static text: the URL carries the database password and the host, and
/// neither is ever echoed.
const UNVERIFIED_TLS: &str = "DATABASE_URL reaches a non-local server without verified TLS: use \
     sslmode=verify-full, or set [database] allow_insecure_tls = true";
/// Static text, for the same reason: sqlx's own message can quote the value.
const UNREADABLE_URL: &str = "DATABASE_URL is not a valid Postgres connection URL";

/// Whether `url` lets the connection to a non-local server go unprotected:
/// `sslmode` is `disable`, `allow` or `prefer` (the default, which silently
/// falls back to plain text), `require`, which encrypts but doesn't check
/// the server's certificate, or `verify-ca`, which doesn't check whom the
/// certificate is for. Only `verify-full` passes. A URL sqlx can't read is
/// an error, never "fine": nothing can be said of where it would connect.
fn is_cleartext_remote(url: &str) -> Result<bool, ConfigError> {
    let options = PgConnectOptions::from_str(url)
        .map_err(|_| ConfigError::Invalid(UNREADABLE_URL.to_owned()))?;
    let host = options.get_host();
    let local = options.get_socket().is_some()
        || host.starts_with('/')
        || host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let verified = matches!(options.get_ssl_mode(), PgSslMode::VerifyFull);
    Ok(!local && !verified)
}

/// Judges `url` once, at load. `Ok(true)`: it reaches a non-local server
/// without verified TLS and the file allowed it with `allow_insecure_tls`
/// (startup warns). `Err`: it is unreadable, or that and no allowance.
pub(super) fn check(url: &str, allow_insecure_tls: bool) -> Result<bool, ConfigError> {
    let cleartext_remote = is_cleartext_remote(url)?;
    if cleartext_remote && !allow_insecure_tls {
        return Err(ConfigError::Invalid(UNVERIFIED_TLS.to_owned()));
    }
    Ok(cleartext_remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Some(verdict)` for a URL sqlx reads, `None` for one it doesn't.
    fn verdict(url: &str) -> Option<bool> {
        is_cleartext_remote(url).ok()
    }

    #[test]
    fn only_a_remote_server_without_verified_tls_is_cleartext() {
        let cases = [
            ("postgres://u:p@db.internal/garmr?sslmode=prefer", true),
            ("postgres://u:p@10.0.0.5/garmr?sslmode=disable", true),
            ("postgres://u:p@db.internal/garmr?sslmode=allow", true),
            ("postgres://u:p@db.internal/garmr?sslmode=require", true),
            ("postgres://u:p@db.internal/garmr?sslmode=verify-ca", true),
            (
                "postgres://u:p@db.internal/garmr?sslmode=verify-ca&sslrootcert=/etc/ca.pem",
                true,
            ),
            (
                "postgres://u:p@db.internal/garmr?sslmode=verify-full",
                false,
            ),
            ("postgres://u:p@localhost/garmr", false),
            ("postgres://u:p@127.0.0.1/garmr", false),
            ("postgres://u:p@[::1]/garmr", false),
            ("postgres://u:p@%2Fvar%2Frun%2Fpostgresql/garmr", false),
        ];

        for (url, expected) in cases {
            assert_eq!(verdict(url), Some(expected), "{url}");
        }
    }

    #[test]
    fn the_host_is_the_one_connecting_would_use() {
        let cases = [
            // Case: the host name is case-insensitive.
            ("postgres://u:p@LOCALHOST/garmr", false),
            ("postgres://u:p@Localhost/garmr", false),
            // `host` and `hostaddr` replace the authority's host.
            (
                "postgres://u:p@db.internal/garmr?host=/var/run/postgresql",
                false,
            ),
            ("postgres://u:p@localhost/garmr?host=db.internal", true),
            ("postgres://u:p@localhost/garmr?hostaddr=10.0.0.5", true),
            ("postgres://u:p@db.internal/garmr?hostaddr=10.0.0.5", true),
            // Spellings of loopback that aren't one, or aren't one host.
            ("postgres://u:p@[::ffff:127.0.0.1]/garmr", true),
            ("postgres://u:p@127.1/garmr", true),
            ("postgres://u:p@localhost./garmr", true),
            ("postgres://u:p@0.0.0.0/garmr", true),
            ("postgres://u:p@%6cocalhost/garmr", true),
            ("postgres://u:p@localhost,db.internal/garmr", true),
        ];

        for (url, expected) in cases {
            assert_eq!(verdict(url), Some(expected), "{url}");
        }
    }

    #[test]
    fn the_sslmode_is_the_one_connecting_would_use() {
        let cases = [
            // The value is case-insensitive; the key is not (an unknown
            // parameter, so the default applies).
            (
                "postgres://u:p@db.internal/garmr?sslmode=VERIFY-FULL",
                false,
            ),
            ("postgres://u:p@db.internal/garmr?SSLMODE=verify-full", true),
            // The last one wins.
            (
                "postgres://u:p@db.internal/garmr?sslmode=verify-full&sslmode=disable",
                true,
            ),
            (
                "postgres://u:p@db.internal/garmr?sslmode=disable&sslmode=verify-full",
                false,
            ),
        ];

        for (url, expected) in cases {
            assert_eq!(verdict(url), Some(expected), "{url}");
        }
    }

    #[test]
    fn a_url_sqlx_cannot_read_is_an_error_with_static_text() {
        let urls = [
            "not a url",
            "",
            "postgres://u:p@db.internal/garmr?sslmode=verify_full",
            "postgres://u:p@db.internal/garmr?sslmode=verify-full&port=abc",
            "postgres://u:p@db.internal/garmr?hostaddr=not-an-ip",
            "postgres://u:p@/garmr",
        ];

        for url in urls {
            for allow in [false, true] {
                let error = check(url, allow).unwrap_err();

                assert_eq!(
                    error.to_string(),
                    format!("invalid config: {UNREADABLE_URL}")
                );
            }
        }
    }

    #[test]
    fn check_reports_a_cleartext_remote_only_when_the_file_allowed_it() {
        let remote = "postgres://u:p@db.internal/garmr?sslmode=require";
        let verified = "postgres://u:p@db.internal/garmr?sslmode=verify-full";
        let local = "postgres://u:p@127.0.0.1/garmr?sslmode=disable";

        assert!(check(remote, false).is_err());
        assert!(check(remote, true).unwrap());
        for url in [verified, local] {
            assert!(!check(url, false).unwrap(), "{url}");
            assert!(!check(url, true).unwrap(), "{url}");
        }
    }
}
