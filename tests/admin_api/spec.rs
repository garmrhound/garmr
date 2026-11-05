//! `docs/admin-api.openapi.yaml` lists exactly the router's routes, and
//! every route needs the admin token.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use garmr::admin_api::routes;
use sqlx::PgPool;

use crate::fixtures::{admin, request, send};

const SPEC: &str = include_str!("../../docs/admin-api.openapi.yaml");
const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// (METHOD, path) for every operation under `paths:`. Paths sit at two
/// spaces of indent, their operations at four.
fn spec_routes() -> BTreeSet<(String, String)> {
    let mut routes = BTreeSet::new();
    let mut in_paths = false;
    let mut path: Option<&str> = None;
    for line in SPEC.lines() {
        if !line.starts_with(' ') {
            in_paths = line.trim_end() == "paths:";
            continue;
        }
        if !in_paths {
            continue;
        }
        if let Some(rest) = line.strip_prefix("  /") {
            path = rest.strip_suffix(':').map(|_| &line[2..line.len() - 1]);
        } else if let Some(method) = line
            .strip_prefix("    ")
            .and_then(|rest| rest.strip_suffix(':'))
            .filter(|method| METHODS.contains(method))
        {
            let path = path.expect("an operation under a path");
            routes.insert((method.to_uppercase(), path.to_owned()));
        }
    }
    routes
}

fn router_routes() -> BTreeSet<(String, String)> {
    routes()
        .into_iter()
        .map(|(method, path)| (method.to_string(), path))
        .collect()
}

#[test]
fn the_spec_lists_exactly_the_router_s_routes() {
    // Act
    let spec = spec_routes();
    let router = router_routes();

    // Assert
    let missing: Vec<_> = router.difference(&spec).collect();
    let extra: Vec<_> = spec.difference(&router).collect();
    assert!(
        missing.is_empty(),
        "routes missing from the spec: {missing:?}"
    );
    assert!(extra.is_empty(), "spec routes the router lacks: {extra:?}");
    assert!(router.len() > 20);
}

#[sqlx::test]
async fn every_listed_route_exists_and_needs_the_token(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let id = uuid::Uuid::nil().to_string();

    for (method, path) in routes() {
        // Act: the table's routes are the router's, with the token checked.
        let path = path.replace("{id}", &id);
        let reply = send(&app, request(method.as_str(), &path, None, None)).await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}
