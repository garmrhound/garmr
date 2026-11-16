//! The admin API's old member paths, `/orgs/{id}/developers` and
//! `/developers/{id}`: they answer exactly as the `/members` routes do, say
//! they are deprecated in their response headers, log one notice per
//! authenticated call, and every response uses the new names, audit rows
//! written under the old ones included.
//!
//! The old body names (`developer_id`, the `developer` scopes,
//! `on_unknown_model`, `charge_reservation`) are read the same way, and
//! refused beside their new names.
//!
//! `paths`: the routes and their headers. `bodies`: the body names. `logs`:
//! the notice each call logs. `names`: the names in every response.

use serde_json::Value;

use crate::aliases::{fixtures::Reply, is_deprecation_notice};

mod bodies;
mod logs;
mod names;
mod paths;

const V1: &str = "/admin/v1";
/// RFC 9745 for 2026-11-16T00:00:00Z.
const DEPRECATED_SINCE: &str = "@1794787200";
const REQUEST_ID: &str = "x-garmr-request-id";

fn successor(path: &str) -> String {
    format!("<{path}>; rel=\"successor-version\"")
}

fn assert_deprecated(reply: &Reply, successor_path: &str, what: &str) {
    assert_eq!(
        reply.headers["deprecation"], DEPRECATED_SINCE,
        "{what}: {reply:?}"
    );
    assert_eq!(
        reply.headers["link"],
        successor(successor_path).as_str(),
        "{what}"
    );
    assert!(reply.headers.get("sunset").is_none(), "{what}");
}

fn assert_not_deprecated(reply: &Reply, what: &str) {
    assert!(
        reply.headers.get("deprecation").is_none(),
        "{what}: {reply:?}"
    );
    assert!(reply.headers.get("link").is_none(), "{what}: {reply:?}");
}

/// The same status and body, whichever route answered.
fn assert_same_answer(old: &Reply, new: &Reply, what: &str) {
    assert_eq!(old.status, new.status, "{what}: {old:?} {new:?}");
    assert_eq!(old.body, new.body, "{what}");
}

/// Starts keeping the log ([`crate::aliases::LOG`]). A test calls it before the
/// requests whose notices it reads.
fn watch_warnings() {
    crate::aliases::watch_log();
}

/// The deprecation notices logged while answering `reply`, as log entries.
fn notices_for(reply: &Reply) -> Vec<Value> {
    let id = reply.headers[REQUEST_ID].to_str().expect("a request ID");
    crate::aliases::LOG
        .text()
        .lines()
        .filter(|line| is_deprecation_notice(line))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["fields"]["request_id"] == id)
        .collect()
}
