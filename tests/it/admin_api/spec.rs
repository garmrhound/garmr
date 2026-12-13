//! `docs/admin-api.openapi.yaml` lists exactly the router's routes, marks
//! exactly the alias routes deprecated, and every route needs the admin
//! token.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use garmr::admin_api::{deprecated_routes, routes};
use sqlx::PgPool;

use crate::admin_api::fixtures::{admin, request, send};

const SPEC: &str = include_str!("../../../docs/admin-api.openapi.yaml");
const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// One operation under `paths:`: whether it says `deprecated: true`,
/// its optional `x-garmr-feature` Cargo feature gate, and its lines.
#[derive(Default)]
struct Operation {
    deprecated: bool,
    feature: Option<String>,
    text: String,
}

/// (METHOD, path) and the operation, for every operation under `paths:`.
/// Paths sit at two spaces of indent, their operations at four, an
/// operation's own keys at six.
fn spec_operations(spec: &str) -> BTreeMap<(String, String), Operation> {
    let mut operations: BTreeMap<(String, String), Operation> = BTreeMap::new();
    let mut in_paths = false;
    let mut path: Option<&str> = None;
    let mut current: Option<(String, String)> = None;
    for line in spec.lines() {
        if !line.starts_with(' ') {
            in_paths = line.trim_end() == "paths:";
            current = None;
            continue;
        }
        if !in_paths {
            continue;
        }
        if let Some(rest) = line.strip_prefix("  /") {
            path = rest.strip_suffix(':').map(|_| &line[2..line.len() - 1]);
            current = None;
        } else if let Some(method) = line
            .strip_prefix("    ")
            .and_then(|rest| rest.strip_suffix(':'))
            .filter(|method| METHODS.contains(method))
        {
            let path = path.expect("an operation under a path");
            let key = (method.to_uppercase(), path.to_owned());
            operations.insert(key.clone(), Operation::default());
            current = Some(key);
        } else if let Some(operation) = current.as_ref().and_then(|key| operations.get_mut(key)) {
            let trimmed = line.trim_end();
            operation.deprecated |= trimmed == "      deprecated: true";
            if let Some(feature) = trimmed
                .strip_prefix("      x-garmr-feature:")
                .map(str::trim)
            {
                assert!(
                    operation.feature.is_none(),
                    "duplicate x-garmr-feature on {current:?}"
                );
                operation.feature = Some(feature.to_owned());
            }
            operation.text.push_str(line);
            operation.text.push('\n');
        }
    }
    operations
}

/// Whether an operation's `x-garmr-feature` gate is enabled in this build.
/// An unknown feature name fails loudly so a typo in the spec cannot silently
/// hide a route.
fn feature_is_built(feature: Option<&str>) -> bool {
    match feature {
        None => true,
        Some("mcp") => cfg!(feature = "mcp"),
        Some(other) => panic!("unknown x-garmr-feature in spec: {other:?}"),
    }
}

fn spec_routes(spec: &str) -> BTreeSet<(String, String)> {
    spec_operations(spec)
        .into_iter()
        .filter(|(_, operation)| feature_is_built(operation.feature.as_deref()))
        .map(|(key, _)| key)
        .collect()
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
    let spec = spec_routes(SPEC);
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

fn alias_operations() -> BTreeSet<(String, String)> {
    deprecated_routes()
        .into_iter()
        .map(|(method, path)| (method.to_string(), path))
        .collect()
}

#[test]
fn the_spec_marks_exactly_the_alias_routes_deprecated() {
    // Arrange
    let aliases = alias_operations();

    // Act
    let deprecated: BTreeSet<_> = spec_operations(SPEC)
        .into_iter()
        .filter_map(|(key, operation)| operation.deprecated.then_some(key))
        .collect();

    // Assert: every alias is marked, and no canonical route is.
    assert_eq!(aliases.len(), 3, "{aliases:?}");
    let unmarked: Vec<_> = aliases.difference(&deprecated).collect();
    let canonical: Vec<_> = deprecated.difference(&aliases).collect();
    assert!(
        unmarked.is_empty(),
        "aliases not marked deprecated: {unmarked:?}"
    );
    assert!(
        canonical.is_empty(),
        "canonical routes marked deprecated: {canonical:?}"
    );
}

#[test]
fn every_deprecated_operation_documents_its_two_response_headers() {
    let operations = spec_operations(SPEC);

    for key in alias_operations() {
        // Act
        let text = &operations[&key].text;

        // Assert: on its success response, and through the error response
        // that carries them too.
        assert!(text.contains("Deprecation:"), "{key:?}");
        assert!(text.contains("Link:"), "{key:?}");
        assert!(text.contains("responses/DeprecatedError"), "{key:?}");
        assert!(text.contains("Garmr 1.0"), "{key:?}");
    }
}

/// The lines of the `components.schemas` entry `name`: schemas sit at four
/// spaces of indent, their keys deeper.
fn schema(name: &str) -> String {
    let header = format!("    {name}:");
    let mut lines = SPEC.lines().skip_while(|line| line.trim_end() != header);
    assert!(lines.next().is_some(), "no schema {name}");
    lines
        .take_while(|line| line.starts_with("     "))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_spec_shows_an_audit_entry_s_caller_as_changed_by() {
    // Act
    let entry = schema("AuditEntry");
    let required = entry
        .lines()
        .find(|line| line.trim_start().starts_with("required:"))
        .expect("a required list");

    // Assert
    assert!(required.contains("changed_by"), "{required}");
    assert!(
        entry
            .lines()
            .any(|line| line.starts_with("        changed_by:")),
        "{entry}"
    );
}

#[test]
fn the_spec_keeps_the_word_actor_out() {
    // Act: whole words only, so `extractor` and the like pass.
    let used: Vec<&str> = SPEC
        .lines()
        .filter(|line| {
            line.split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word.eq_ignore_ascii_case("actor"))
        })
        .collect();

    // Assert: the request's actor type (milestone 6a) has the word to itself.
    assert!(used.is_empty(), "{used:?}");
}

#[test]
fn a_feature_gated_operation_is_included_only_when_its_feature_is_built() {
    // Arrange
    let snippet = "\
openapi: 3.1.0
paths:
  /admin/v1/orgs:
    get:
      operationId: listOrgs
  /admin/v1/mcp/fake:
    get:
      operationId: listFakeMcp
      x-garmr-feature: mcp
";

    // Act
    let routes = spec_routes(snippet);

    // Assert
    let always = ("GET".to_owned(), "/admin/v1/orgs".to_owned());
    let gated = ("GET".to_owned(), "/admin/v1/mcp/fake".to_owned());
    assert!(
        routes.contains(&always),
        "unmarked route missing: {routes:?}"
    );
    assert_eq!(
        routes.contains(&gated),
        cfg!(feature = "mcp"),
        "feature-gated route visibility must match cfg!(feature = \"mcp\"): {routes:?}"
    );
}

#[test]
#[should_panic(expected = "unknown x-garmr-feature")]
fn an_unknown_feature_marker_fails_the_spec_check() {
    // Arrange
    let snippet = "\
openapi: 3.1.0
paths:
  /admin/v1/fake:
    get:
      operationId: fakeRoute
      x-garmr-feature: nonexistent
";

    // Act + Assert
    let _ = spec_routes(snippet);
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
