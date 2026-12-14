//! The `garmr-signature` header a signed callout call carries
//! (`docs/callouts.md`, "Signing and TLS"):
//! `t=<unix seconds>,v1=<lowercase hex HMAC-SHA256 of "<t>.<body>">`, over
//! the exact bytes sent. The secret comes from config (task 2) as a
//! `Secret`; nothing here logs or keeps it.

use axum::http::HeaderValue;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// The header's name.
pub const SIGNATURE_HEADER: &str = "garmr-signature";

/// The shortest secret config accepts.
pub const MIN_SECRET_BYTES: usize = 32;

/// The signature could not be built. Not expected (HMAC takes a key of any
/// length, and the value is ASCII); the caller treats it as a failure of
/// the call rather than sending unsigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the callout signature could not be built")]
pub struct SigningError;

/// The header value for `body`, sent at `unix_seconds`.
pub fn signature(
    secret: &[u8],
    unix_seconds: u64,
    body: &[u8],
) -> Result<HeaderValue, SigningError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| SigningError)?;
    mac.update(unix_seconds.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = hex::encode(mac.finalize().into_bytes());
    let mut value = HeaderValue::from_str(&format!("t={unix_seconds},v1={digest}"))
        .map_err(|_| SigningError)?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_matches_an_independent_hmac_sha256() {
        // Arrange: expected values from Python's hmac module, computed
        // apart from this code.
        let cases: [(&[u8], u64, &[u8], &str); 2] = [
            (
                &[b'k'; 32],
                1_765_600_000,
                br#"{"a":1}"#,
                "t=1765600000,v1=f3519a0c9f3928a7443d3b319cea769b5c2d54082c9a92645831850d3d7ecf44",
            ),
            (
                &[
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
                    22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41,
                    42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61,
                    62, 63,
                ],
                0,
                b"",
                "t=0,v1=f9bba9c5d4f47b62698f09be47621f201e0dc446c252bc70eaad8f7781e609bf",
            ),
        ];

        for (secret, at, body, expected) in cases {
            // Act
            let value = signature(secret, at, body).unwrap();

            // Assert
            assert_eq!(value.to_str().unwrap(), expected);
            assert!(value.is_sensitive());
        }
    }

    #[test]
    fn one_byte_of_body_changes_the_signature() {
        // Arrange
        let secret = [b's'; MIN_SECRET_BYTES];

        // Act
        let a = signature(&secret, 1, br#"{"decision":"deny"}"#).unwrap();
        let b = signature(&secret, 1, br#"{"decision":"deny "}"#).unwrap();

        // Assert
        assert_ne!(a, b);
    }
}
