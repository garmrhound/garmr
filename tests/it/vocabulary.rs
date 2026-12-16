//! The vocabulary freeze (milestone 4b, Task 9) keeps the docs honest: no
//! page or shipped config uses a name that was renamed, except where the old
//! name is the point (the deprecations page, a line that says "deprecated",
//! the schema block of the data model).
//!
//! The scan covers the README, every Markdown page under `docs/`, subfolders
//! included (not the ADRs, which are not edited after acceptance, nor the
//! benchmark runs' raw notes under `docs/benchmarks/runs/`), the config
//! examples and the starter `garmr init` writes. It looks for exact old spellings, so persona prose
//! ("developer tools", "developer machines") is left alone.

use std::path::Path;

/// Old spellings no page may use, lower case. The first group is the
/// renamed input names; the second names Garmr's entity in a phrase.
const OLD_TOKENS: [&str; 14] = [
    "per_developer",
    "on_unknown_model",
    "charge_reservation",
    "team_default_developer",
    "developer_id",
    "[[developers]]",
    "/developers",
    "developer/daily",
    "`developer`",
    "[upstream]",
    "per developer",
    "per-developer",
    "developer budget",
    "developer label",
];

/// The page that lists every old name: the only one with no limit.
const DEPRECATIONS: &str = "docs/deprecations.md";
const GLOSSARY: &str = "docs/glossary.md";
/// The data model documents the schema, whose names keep the old words.
const DATA_MODEL: &str = "docs/data-model.md";
/// Its mapping table from schema names to public names.
const SCHEMA_SECTION: &str = "## Schema names and public names";
const CODE_FENCE: &str = "```";

const README: &str = "README.md";
/// The README's roadmap repeats the PRD's milestone titles, which keep the
/// words of their day ("budgets per developer and team").
const ROADMAP_SECTION: &str = "## Roadmap";
/// The architecture page's class diagrams draw the Rust types, whose fields
/// keep the code's own names (`Identity.developer`).
const ARCHITECTURE: &str = "docs/architecture.md";
const CORE_TYPES_SECTION: &str = "## Core types";
/// A section of a page that may keep the old words, by page.
const EXEMPT_SECTIONS: [(&str, &str); 3] = [
    (DATA_MODEL, SCHEMA_SECTION),
    (README, ROADMAP_SECTION),
    (ARCHITECTURE, CORE_TYPES_SECTION),
];
const DOCS_README: &str = "docs/README.md";
const SHIPPED_CONFIGS: [&str; 4] = [
    "config/gateway.example.toml",
    "config/seed.example.toml",
    "config/gateway.compose.toml",
    "src/cli/starter.toml",
];

struct Page {
    path: String,
    text: String,
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// Every page the scan covers, as repo-relative paths with `/`.
fn scanned_pages() -> Vec<Page> {
    let mut paths = vec![README.to_owned()];
    let mut docs = Vec::new();
    markdown_under("docs", &mut docs);
    docs.sort();
    paths.extend(docs);
    paths.extend(SHIPPED_CONFIGS.map(str::to_owned));
    paths
        .into_iter()
        .map(|path| Page {
            text: read(&path),
            path,
        })
        .collect()
}

/// Folders under `docs/` the scan leaves alone: accepted ADRs, and the raw
/// notes of benchmark runs, kept as measured.
const UNSCANNED_DOCS: [&str; 2] = ["docs/adr", "docs/benchmarks/runs"];

/// Every `.md` file under `dir` (repo-relative, `/`-separated), subfolders
/// included, but for [`UNSCANNED_DOCS`].
fn markdown_under(dir: &str, found: &mut Vec<String>) {
    if UNSCANNED_DOCS.contains(&dir) {
        return;
    }
    for entry in std::fs::read_dir(root().join(dir)).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let path = format!("{dir}/{name}");
        if entry.file_type().unwrap().is_dir() {
            markdown_under(&path, found);
        } else if name.ends_with(".md") {
            found.push(path);
        }
    }
}

/// The lines of `path`'s `text` that may use an old name, by line number.
fn exempt_lines(path: &str, text: &str) -> Vec<bool> {
    if path == DEPRECATIONS {
        return text.lines().map(|_| true).collect();
    }
    let schema_page = path == DATA_MODEL;
    let exempt_section = EXEMPT_SECTIONS
        .into_iter()
        .find_map(|(page, heading)| (page == path).then_some(heading));
    let mut in_fence = false;
    let mut in_exempt_section = false;
    text.lines()
        .map(|line| {
            if line.starts_with(CODE_FENCE) {
                in_fence = !in_fence;
                return schema_page;
            }
            if line.starts_with("## ") {
                in_exempt_section = Some(line) == exempt_section;
            }
            line.to_lowercase().contains("deprecated")
                || in_exempt_section
                || (schema_page && in_fence)
        })
        .collect()
}

/// One entry per old name found outside what the page may keep:
/// `path:line: token`.
fn violations(path: &str, text: &str) -> Vec<String> {
    let exempt = exempt_lines(path, text);
    text.lines()
        .zip(exempt)
        .enumerate()
        .filter(|(_, (_, exempt))| !exempt)
        .flat_map(|(index, (line, _))| {
            let lower = line.to_lowercase();
            OLD_TOKENS
                .into_iter()
                .filter(move |token| lower.contains(token))
                .map(move |token| format!("{path}:{}: {token}", index + 1))
        })
        .collect()
}

#[test]
fn no_page_or_shipped_config_uses_a_renamed_name() {
    // Arrange
    let pages = scanned_pages();

    // Act
    let found: Vec<String> = pages
        .iter()
        .flat_map(|page| violations(&page.path, &page.text))
        .collect();

    // Assert
    assert!(
        found.is_empty(),
        "old names outside docs/deprecations.md (rename them, or say \"deprecated\" on the line):\n{}",
        found.join("\n")
    );
}

#[test]
fn the_scan_covers_the_pages_and_leaves_the_adrs_alone() {
    // Arrange
    let pages = scanned_pages();
    let paths: Vec<&str> = pages.iter().map(|page| page.path.as_str()).collect();

    // Assert
    for expected in [README, DOCS_README, GLOSSARY, DEPRECATIONS, DATA_MODEL]
        .into_iter()
        .chain(SHIPPED_CONFIGS)
        .chain(["docs/operations.md", "docs/clients.md", "docs/admin-api.md"])
        .chain(["docs/security/threat-model.md"])
    {
        assert!(paths.contains(&expected), "{expected} is not scanned");
    }
    assert!(
        paths.iter().all(|path| !path.starts_with("docs/adr/")),
        "the ADRs are not edited: {paths:?}"
    );
    assert!(
        paths
            .iter()
            .all(|path| !path.starts_with("docs/benchmarks/runs/")),
        "benchmark runs' notes are kept as measured: {paths:?}"
    );
}

#[test]
fn the_scan_flags_every_old_token() {
    for token in OLD_TOKENS {
        // Arrange
        let text = format!("# Page\n\nSomething with {token} in it.\n");

        // Act
        let found = violations("docs/operations.md", &text);

        // Assert
        assert_eq!(found, [format!("docs/operations.md:3: {token}")]);
    }
}

#[test]
fn the_scan_is_not_case_sensitive_about_phrases() {
    // Arrange
    let text = "Budgets are per Developer.\nOne Developer Budget each.\n";

    // Act
    let found = violations("README.md", text);

    // Assert
    assert_eq!(
        found,
        [
            "README.md:1: per developer",
            "README.md:2: developer budget"
        ]
    );
}

#[test]
fn the_scan_skips_a_line_that_says_deprecated() {
    // Arrange
    let text = "`per_developer` is deprecated: use `per_member`.\nDeprecated: `[upstream]`.\n";

    // Act + Assert
    assert!(violations("README.md", text).is_empty());
}

#[test]
fn the_scan_skips_the_deprecations_page_entirely() {
    // Arrange
    let text = "| `per_developer` | `per_member` |\n| `[[developers]]` | `[[members]]` |\n";

    // Act + Assert
    assert!(violations(DEPRECATIONS, text).is_empty());
    assert_eq!(violations("docs/glossary.md", text).len(), 2);
}

#[test]
fn the_data_model_keeps_its_schema_block_and_mapping_table_only() {
    // Arrange
    let text = "\
# Data model

Prose with `developer_id`.

```mermaid
erDiagram
    memberships {
        uuid developer_id FK
    }
```

## Schema names and public names

| Schema | Public |
|---|---|
| `developer_id` | `member_id` |

## Next section

More prose with `developer_id`.
";

    // Act
    let found = violations(DATA_MODEL, text);

    // Assert: the prose before the fence and after the section, nothing between.
    assert_eq!(
        found,
        [
            format!("{DATA_MODEL}:3: developer_id"),
            format!("{DATA_MODEL}:20: developer_id"),
        ]
    );
}

#[test]
fn the_schema_exemption_belongs_to_the_data_model_alone() {
    // Arrange
    let text =
        "```\nuuid developer_id FK\n```\n\n## Schema names and public names\n\ndeveloper_id\n";

    // Act + Assert
    assert_eq!(violations("docs/operations.md", text).len(), 2);
    assert!(violations(DATA_MODEL, text).is_empty());
}

#[test]
fn the_architecture_page_keeps_its_core_types_only() {
    // Arrange
    let text = "\
## Modules

`developer_id` in prose.

## Core types

+Uuid org_id, team_id, developer_id

## Design rules

`developer_id` again.
";

    // Act
    let found = violations(ARCHITECTURE, text);

    // Assert
    assert_eq!(
        found,
        [
            format!("{ARCHITECTURE}:3: developer_id"),
            format!("{ARCHITECTURE}:11: developer_id"),
        ]
    );
}

#[test]
fn the_readme_keeps_its_roadmap_only() {
    // Arrange
    let text = "\
Budgets per developer.

## Roadmap

2. Budgets per developer and team

## Contributing

Budgets per developer.
";

    // Act
    let found = violations(README, text);

    // Assert
    assert_eq!(
        found,
        [
            format!("{README}:1: per developer"),
            format!("{README}:9: per developer"),
        ]
    );
}

#[test]
fn persona_prose_is_not_an_old_name() {
    // Arrange
    let text = "Developer tools and agents.\nKeeping developers on Garmr.\nDeveloper machines / CI.\n\
                The DCO and developer experience.\n";

    // Act + Assert
    assert!(violations("docs/clients.md", text).is_empty());
}

#[test]
fn the_deprecations_page_lists_every_alias_and_what_stays() {
    // Arrange
    let page = read(DEPRECATIONS);
    let aliases = [
        "GATEWAY_CONFIG",
        "[upstream]",
        "per_developer",
        "[[developers]]",
        "scope = \"developer\"",
        "team_default_developer",
        "on_unknown_model",
        "charge_reservation",
        "/admin/v1/orgs/{id}/developers",
        "/admin/v1/developers/{id}",
        "developer_id",
        "Garmr 1.0",
    ];
    let renamed_without_alias = [
        "developer", // the metrics label, the usage log field, the header value
        "exhausted",
        "unpriceable",
        "no_price_book",
        "budget_exhausted",
        "cost_not_estimable",
        "provider_not_priced",
        "Prometheus",
    ];
    let stays = [
        "developers_slug_unique",
        "developers_email_format",
        "developers_org_fk",
        "memberships_developer_fk",
        "unknown_model",
        "upstream_unavailable",
        "upstream_timeout",
        "upstream_error",
        "data-model.md",
        "Deprecation",
        "rel=\"successor-version\"",
    ];

    // Assert
    for name in aliases
        .into_iter()
        .chain(renamed_without_alias)
        .chain(stays)
    {
        assert!(
            page.contains(name),
            "{DEPRECATIONS} does not mention {name}"
        );
    }
}

#[test]
fn the_deprecations_page_names_every_alias_the_code_reads() {
    // Arrange
    let page = read(DEPRECATIONS);

    // Assert: each spelling the TOML tails hide, and each alias route.
    for spelling in garmr::alias::DEPRECATED_SPELLINGS {
        assert!(
            page.contains(spelling),
            "{DEPRECATIONS} does not mention {spelling}"
        );
    }
    for (_, path) in garmr::admin_api::deprecated_routes() {
        assert!(
            page.contains(&path),
            "{DEPRECATIONS} does not mention {path}"
        );
    }
}

#[test]
fn the_glossary_defines_the_vocabulary() {
    // Arrange
    let page = read(GLOSSARY);
    let terms = [
        "**org**",
        "**team**",
        "**member**",
        "**membership**",
        "**key**",
        "**budget**",
        "**enforcement**",
        "**policy**",
        "**provider**",
        "**unlisted**",
        "**unpriced**",
        "**extension**",
        "**canonical model**",
        "**model alias**",
        "**pinned alias**",
        "**provider location**",
    ];

    // Assert
    for term in terms {
        assert!(page.contains(term), "{GLOSSARY} does not define {term}");
    }
    for word in ["strict", "loose", "hard cap", "soft cap", "unknown_model"] {
        assert!(page.contains(word), "{GLOSSARY} does not mention {word}");
    }
}

#[test]
fn the_glossary_marks_the_reserved_names_as_not_configurable_yet() {
    // Arrange
    let page = read(GLOSSARY);

    // Act
    let reserved = page
        .matches("reserved, not configurable before milestone 8")
        .count();

    // Assert: ADR 0006's two names still reserved (canonical model,
    // provider location), each marked; model and pinned aliases are
    // configurable since 5a slice 5.
    assert_eq!(reserved, 2, "{GLOSSARY} marks {reserved} reserved names");
}

#[test]
fn both_new_pages_are_linked_from_the_readmes() {
    for (readme, links) in [
        (DOCS_README, ["deprecations.md", "glossary.md"]),
        (README, ["docs/deprecations.md", "docs/glossary.md"]),
    ] {
        // Arrange
        let text = read(readme);

        // Assert
        for link in links {
            assert!(text.contains(&format!("]({link}")), "{readme} lacks {link}");
        }
    }
}

#[test]
fn the_data_model_maps_schema_names_to_public_names() {
    // Arrange
    let page = read(DATA_MODEL);

    // Act
    let section = page
        .split(SCHEMA_SECTION)
        .nth(1)
        .expect("the data model has a schema-to-public names section");

    // Assert
    for (schema, public) in [
        ("developers", "member"),
        ("developer_id", "member_id"),
        ("team_default_developer", "team_default_member"),
        ("on_unknown_model", "on_unpriced_model"),
        ("charge_reservation", "hold_estimate"),
    ] {
        assert!(section.contains(schema), "no row for {schema}");
        assert!(section.contains(public), "no public name {public}");
    }
}
