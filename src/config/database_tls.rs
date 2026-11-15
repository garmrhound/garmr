//! The rule for a database URL that reaches a server beyond this host: its
//! TLS must be verified, or the file opts out with
//! `[database] allow_insecure_tls`. Beside the `[database]` validation, so
//! `config` doesn't import `store`; `main` warns through
//! `DatabaseConfig::is_cleartext_remote`.

use std::{net::IpAddr, str::FromStr};

use sqlx::postgres::{PgConnectOptions, PgSslMode};

use super::ConfigError;

/// Static text: the URL carries the database password and the host, and
/// neither is ever echoed.
const UNVERIFIED_TLS: &str = "DATABASE_URL reaches a non-local server without verified TLS: use \
     sslmode=verify-full (or verify-ca), or set [database] allow_insecure_tls = true";

/// Whether `url` lets the connection to a non-local server go unprotected:
/// `sslmode` is `disable`, `allow` or `prefer` (the default, which silently
/// falls back to plain text), or `require`, which encrypts but doesn't check
/// the server's certificate, so anyone on the path can pose as the server.
/// Only `verify-ca` and `verify-full` pass. A malformed URL answers `false`;
/// connecting reports it.
pub(super) fn is_cleartext_remote(url: &str) -> bool {
    let Ok(options) = PgConnectOptions::from_str(url) else {
        return false;
    };
    let host = options.get_host();
    let local = options.get_socket().is_some()
        || host.starts_with('/')
        || host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let verified = matches!(
        options.get_ssl_mode(),
        PgSslMode::VerifyCa | PgSslMode::VerifyFull
    );
    !local && !verified
}

/// Refuses a `url` that [`is_cleartext_remote`] unless the file set
/// `allow_insecure_tls`.
pub(super) fn require_verified_tls(url: &str, allow_insecure_tls: bool) -> Result<(), ConfigError> {
    if allow_insecure_tls || !is_cleartext_remote(url) {
        return Ok(());
    }
    Err(ConfigError::Invalid(UNVERIFIED_TLS.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_remote_server_without_verified_tls_is_cleartext() {
        let cases = [
            ("postgres://u:p@db.internal/garmr", true),
            ("postgres://u:p@db.internal/garmr?sslmode=prefer", true),
            ("postgres://u:p@10.0.0.5/garmr?sslmode=disable", true),
            ("postgres://u:p@db.internal/garmr?sslmode=require", true),
            ("postgres://u:p@db.internal/garmr?sslmode=verify-ca", false),
            (
                "postgres://u:p@db.internal/garmr?sslmode=verify-full",
                false,
            ),
            ("postgres://u:p@localhost/garmr", false),
            ("postgres://u:p@127.0.0.1/garmr", false),
            ("postgres://u:p@[::1]/garmr", false),
            ("postgres://u:p@%2Fvar%2Frun%2Fpostgresql/garmr", false),
            ("not a url", false),
        ];

        for (url, expected) in cases {
            assert_eq!(is_cleartext_remote(url), expected, "{url}");
        }
    }
}
