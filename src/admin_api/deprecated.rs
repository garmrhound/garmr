//! Renamed admin API names, still served until Garmr 1.0 (see
//! `docs/deprecations.md`).
//!
//! An old path is the new route's handler behind [`alias_route`]: every
//! call that got past the login logs one warning that names no request value
//! (the path's name or id, the query and the body never appear in it) and
//! answers with the RFC 9745 `Deprecation` header and a `Link` to the
//! successor version, on any status the handler returns. The link repeats the
//! client's own path, so it is left out unless every byte of that path is an
//! RFC 3986 path character. The login layer wraps the alias, so a call
//! without a valid token is a plain 401 with no warning and neither header
//! (the login's own rate-limited rejection line is unchanged).
//!
//! An old name in a request body is read by the handler that owns the body,
//! through one [`Spellings`] per request; [`finish`] logs the same warning
//! for each old name used, and refuses a body that spells one name both
//! ways.

use axum::{
    Extension,
    extract::{OriginalUri, Request, State},
    http::{HeaderName, HeaderValue, header::LINK},
    middleware::{Next, from_fn_with_state},
    response::Response,
    routing::MethodRouter,
};

use super::error::ApiError;
use crate::{
    alias::{Deprecation, Rename, Spellings},
    request_id::RequestId,
};

const DEPRECATION: HeaderName = HeaderName::from_static("deprecation");
/// 2026-11-16T00:00:00Z, the day the aliases were introduced, as an RFC 9745
/// Date structured field. Garmr 1.0 has no date, so there is no `Sunset`.
const DEPRECATED_SINCE: &str = "@1794787200";

/// `router` served at the old path of `rename`: the same handler, plus the
/// notice, the log line and the response headers.
pub(super) fn alias_route<S>(router: MethodRouter<S>, rename: Rename) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(from_fn_with_state(rename, mark_deprecated))
}

/// The 400 for a body that spells one name both ways: the rename's own
/// text, which names both spellings and no value from the body.
pub(super) fn both_spellings(rename: Rename) -> ApiError {
    ApiError::bad_request(rename.both)
}

/// Ends a request body's [`Spellings`]: one warning for each old name it
/// used, or the 400 if it used both spellings of one. Called as soon as the
/// body is read, so an old name is noticed whatever the rest of the call
/// does.
pub(super) fn finish(id: &RequestId, spellings: Spellings) -> Result<(), ApiError> {
    let notices = spellings.finish().map_err(both_spellings)?;
    log_names(id, &notices);
    Ok(())
}

/// One warning per name in `notices`: the old and the new spelling, and the
/// request's ID. The same static line for a path alias and a body alias, so
/// a log search finds either.
pub(super) fn log_names(id: &RequestId, notices: &[Deprecation]) {
    for notice in notices {
        let rename = notice.rename();
        tracing::warn!(
            deprecated = rename.old,
            replacement = rename.new,
            request_id = id.as_str(),
            "deprecated admin API name; read until Garmr 1.0"
        );
    }
}

async fn mark_deprecated(
    State(rename): State<Rename>,
    Extension(id): Extension<RequestId>,
    // The path as the client sent it: the admin router has stripped its prefix.
    OriginalUri(uri): OriginalUri,
    request: Request,
    next: Next,
) -> Response {
    log_names(&id, &[Deprecation::from(rename)]);
    let link = successor_path(uri.path(), rename).and_then(|path| successor_link(&path));
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(DEPRECATION, HeaderValue::from_static(DEPRECATED_SINCE));
    if let Some(link) = link {
        headers.insert(LINK, link);
    }
    response
}

/// `path` on the route `rename` points to: the one segment where the old
/// route differs from the new one is swapped, and the rest (the org, the
/// member, by id or by name) is the request's own. `None` if `path` isn't
/// the old route's.
fn successor_path(path: &str, rename: Rename) -> Option<String> {
    let (index, (old, new)) = rename
        .old
        .split('/')
        .zip(rename.new.split('/'))
        .enumerate()
        .find(|(_, (old, new))| old != new)?;
    if path.split('/').nth(index) != Some(old) {
        return None;
    }
    let swapped: Vec<&str> = path
        .split('/')
        .enumerate()
        .map(|(position, segment)| if position == index { new } else { segment })
        .collect();
    Some(swapped.join("/"))
}

/// `Link: <path>; rel="successor-version"`, or `None` if `path` isn't made
/// of RFC 3986 path characters (the link would not name a path, and `path`
/// is the client's own text) or isn't a valid header value. The response
/// then goes without the link.
fn successor_link(path: &str) -> Option<HeaderValue> {
    if !is_rfc3986_path(path) {
        return None;
    }
    HeaderValue::from_str(&format!("<{path}>; rel=\"successor-version\"")).ok()
}

/// Whether every byte of `path` is an RFC 3986 path character: a `pchar`
/// (unreserved, sub-delims, `:` or `@`) or the `/` separator, or a `%` that
/// starts a percent-encoded octet (two hex digits). The request's path is
/// as the client sent it, and the HTTP stack lets a few bytes through that a
/// URI path may not hold (`"`, `\`, `|`, `%` alone).
fn is_rfc3986_path(path: &str) -> bool {
    const PATH_PUNCTUATION: &[u8] = b"-._~!$&'()*+,;=:@/";
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = match (byte, tail) {
            (b'%', [high, low, tail @ ..])
                if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() =>
            {
                tail
            }
            (b'%', _) => return false,
            (byte, tail) if byte.is_ascii_alphanumeric() || PATH_PUNCTUATION.contains(&byte) => {
                tail
            }
            _ => return false,
        };
    }
    true
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        middleware::from_fn,
        routing::get,
    };
    use time::{OffsetDateTime, macros::datetime};
    use tower::ServiceExt;

    use super::*;
    use crate::{
        alias::{MEMBER_ID, MEMBER_PATH, ON_UNPRICED_MODEL, ORG_MEMBERS_PATH},
        request_id::assign_request_id,
    };

    #[test]
    fn a_body_naming_both_spellings_is_a_400_with_the_renames_own_text() {
        // Arrange
        let mut spellings = Spellings::default();
        spellings.saw(MEMBER_ID, false);
        spellings.saw(MEMBER_ID, true);

        // Act
        let error = finish(&RequestId::generate(), spellings).expect_err("both spellings");

        // Assert
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.kind(), "invalid_request");
        assert!(format!("{error:?}").contains(MEMBER_ID.both), "{error:?}");
    }

    #[test]
    fn a_body_with_one_spelling_of_each_name_is_accepted() {
        // Arrange
        let mut spellings = Spellings::default();
        spellings.saw(MEMBER_ID, true);
        spellings.saw(ON_UNPRICED_MODEL, false);

        // Act + Assert
        assert!(finish(&RequestId::generate(), spellings).is_ok());
        assert!(finish(&RequestId::generate(), Spellings::default()).is_ok());
    }

    #[test]
    fn the_deprecation_date_is_the_day_the_aliases_began() {
        // Act
        let seconds = DEPRECATED_SINCE.trim_start_matches('@').parse().unwrap();
        let date = OffsetDateTime::from_unix_timestamp(seconds).unwrap();

        // Assert: an RFC 9745 Date, 2026-11-16 at midnight UTC.
        assert!(DEPRECATED_SINCE.starts_with('@'));
        assert_eq!(date, datetime!(2026-11-16 0:00 UTC));
    }

    #[test]
    fn the_successor_swaps_the_one_renamed_segment() {
        // Act + Assert
        assert_eq!(
            successor_path("/admin/v1/orgs/acme/developers", ORG_MEMBERS_PATH).as_deref(),
            Some("/admin/v1/orgs/acme/members")
        );
        assert_eq!(
            successor_path(
                "/admin/v1/orgs/6f1c2b0e-0000-4000-8000-000000000001/developers",
                ORG_MEMBERS_PATH
            )
            .as_deref(),
            Some("/admin/v1/orgs/6f1c2b0e-0000-4000-8000-000000000001/members")
        );
        assert_eq!(
            successor_path("/admin/v1/developers/alice", MEMBER_PATH).as_deref(),
            Some("/admin/v1/members/alice")
        );
    }

    #[test]
    fn a_name_that_is_the_old_word_is_not_swapped() {
        // Act + Assert: only the route's own segment changes.
        assert_eq!(
            successor_path("/admin/v1/orgs/developers/developers", ORG_MEMBERS_PATH).as_deref(),
            Some("/admin/v1/orgs/developers/members")
        );
        assert_eq!(
            successor_path("/admin/v1/developers/developers", MEMBER_PATH).as_deref(),
            Some("/admin/v1/members/developers")
        );
    }

    #[test]
    fn no_successor_for_a_path_that_is_not_the_old_route() {
        for (path, rename) in [
            ("/admin/v1/orgs/acme/members", ORG_MEMBERS_PATH),
            ("/orgs/acme/developers", ORG_MEMBERS_PATH),
            ("/admin/v1/orgs/acme", ORG_MEMBERS_PATH),
            ("/admin/v1/members/alice", MEMBER_PATH),
            ("", MEMBER_PATH),
        ] {
            // Act + Assert
            assert_eq!(successor_path(path, rename), None, "{path}");
        }
    }

    #[test]
    fn the_link_points_to_the_successor_version() {
        // Act
        let link = successor_link("/admin/v1/orgs/acme/members");

        // Assert
        assert_eq!(
            link.unwrap(),
            "</admin/v1/orgs/acme/members>; rel=\"successor-version\""
        );
    }

    #[test]
    fn a_link_that_is_not_a_header_value_is_left_out() {
        // Act + Assert
        assert_eq!(successor_link("/admin/v1/orgs/a\nb/members"), None);
    }

    /// Every ASCII character RFC 3986 allows in a path outside a
    /// percent-encoded octet: `pchar` (unreserved, sub-delims, `:`, `@`) and
    /// the `/` separator.
    const PATH_CHARACTERS: &str =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~!$&'()*+,;=:@/";

    #[test]
    fn exactly_the_rfc_3986_path_characters_are_path_characters() {
        for character in (0u8..=0x7f).map(char::from) {
            // Act
            let path = format!("/a{character}b");

            // Assert: `%` alone starts an octet, so it needs its digits.
            assert_eq!(
                is_rfc3986_path(&path),
                PATH_CHARACTERS.contains(character),
                "{character:?}"
            );
        }
    }

    #[test]
    fn a_percent_encoded_octet_is_a_path_character_in_any_case() {
        for path in [
            "/a%0d%0ab",
            "/a%0D%0Ab",
            "/a%2Fb",
            "/%C3%A9",
            "/%00%ff%FF%aB",
            "/a%25b",
        ] {
            // Act + Assert
            assert!(is_rfc3986_path(path), "{path}");
        }
    }

    #[test]
    fn a_percent_sign_without_two_hex_digits_is_not_a_path_character() {
        for path in ["/a%", "/a%2", "/a%zz", "/a%2g", "/a%g2", "/a%%20", "/a%2/b"] {
            // Act + Assert
            assert!(!is_rfc3986_path(path), "{path}");
        }
    }

    #[test]
    fn a_character_outside_ascii_is_not_a_path_character() {
        for path in ["/é", "/a\u{7f}b", "/\u{1f600}", "/a\u{a0}b", "/a\u{0}b"] {
            // Act + Assert
            assert!(!is_rfc3986_path(path), "{path:?}");
        }
    }

    #[test]
    fn the_link_keeps_a_percent_encoded_name_as_sent() {
        for name in ["a%0d%0ab", "a%2Fb", "%C3%A9"] {
            // Act
            let link = successor_link(&format!("/admin/v1/members/{name}"));

            // Assert
            assert_eq!(
                link.unwrap(),
                format!("</admin/v1/members/{name}>; rel=\"successor-version\"").as_str()
            );
        }
    }

    #[test]
    fn a_link_is_left_out_for_a_path_that_is_not_a_uri_path() {
        for path in [
            "/admin/v1/members/a\"b",
            "/admin/v1/members/a b",
            "/admin/v1/members/a<b>",
            "/admin/v1/members/a\\b",
            "/admin/v1/members/a|b",
            "/admin/v1/members/a[b]",
            "/admin/v1/members/a{b}",
            "/admin/v1/members/a^b",
            "/admin/v1/members/a`b",
            "/admin/v1/members/é",
            "/admin/v1/members/a%zzb",
            "/admin/v1/members/a%",
        ] {
            // Act + Assert
            assert_eq!(successor_link(path), None, "{path}");
        }
    }

    async fn ok() -> &'static str {
        "ok"
    }

    /// The old route under a router that strips `/admin/v1`, as the admin
    /// API's does, with a request ID.
    fn app(status: fn() -> StatusCode) -> Router {
        let api = Router::new().route(
            "/orgs/{id}/developers",
            alias_route(get(move || async move { status() }), ORG_MEMBERS_PATH),
        );
        Router::new()
            .nest("/admin/v1", api)
            .layer(from_fn(assign_request_id))
    }

    async fn get_path(app: Router, path: &str) -> axum::response::Response {
        app.oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_alias_response_names_its_deprecation_and_successor() {
        // Act
        let response = get_path(app(|| StatusCode::OK), "/admin/v1/orgs/acme/developers").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["deprecation"], "@1794787200");
        assert_eq!(
            response.headers()["link"],
            "</admin/v1/orgs/acme/members>; rel=\"successor-version\""
        );
    }

    #[tokio::test]
    async fn the_successor_link_leaves_out_the_query() {
        // Act
        let response = get_path(
            app(|| StatusCode::OK),
            "/admin/v1/orgs/acme/developers?after=abc&limit=5",
        )
        .await;

        // Assert
        assert_eq!(
            response.headers()["link"],
            "</admin/v1/orgs/acme/members>; rel=\"successor-version\""
        );
    }

    #[tokio::test]
    async fn an_error_from_the_handler_carries_the_headers_too() {
        // Act
        let response = get_path(
            app(|| StatusCode::NOT_FOUND),
            "/admin/v1/orgs/acme/developers",
        )
        .await;

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().contains_key("deprecation"));
        assert!(response.headers().contains_key("link"));
    }

    #[tokio::test]
    async fn a_route_without_the_alias_layer_carries_neither_header() {
        // Arrange
        let canonical = Router::new()
            .nest(
                "/admin/v1",
                Router::new().route("/orgs/{id}/members", get(ok)),
            )
            .layer(from_fn(assign_request_id));

        // Act
        let response = get_path(canonical, "/admin/v1/orgs/acme/members").await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("deprecation"));
        assert!(!response.headers().contains_key("link"));
    }
}
