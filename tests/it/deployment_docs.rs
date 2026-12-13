//! Garmr's own accept loop limits every listener (a header-read timeout,
//! HTTP/1.1 only, a connection cap) and gives the gateway's routes a body
//! deadline, but per listener, not per client, and with no TLS (the accept
//! loop's plan). Three pages say so, and the same thing: the README's "Not
//! there yet" list, SECURITY.md (what is out of scope, and why) and the
//! operations page, which links the README bullet. This keeps them saying it,
//! with the defaults the code has, keeps the link pointing at a heading that
//! exists, and keeps every page from still saying the gaps the accept loop
//! closed.

use std::path::Path;

use garmr::accept::{BODY_DEADLINE, HEADER_READ_TIMEOUT, MAX_CONNECTIONS, WRITE_STALL_TIMEOUT};

const README: &str = "README.md";
const SECURITY: &str = "SECURITY.md";
const OPERATIONS: &str = "docs/operations.md";
const EXAMPLE_CONFIG: &str = "config/gateway.example.toml";
const NOT_THERE_YET_HEADING: &str = "### Not there yet (know these before deploying)";
/// The anchor GitHub makes from [`NOT_THERE_YET_HEADING`].
const NOT_THERE_YET_ANCHOR: &str = "not-there-yet-know-these-before-deploying";
/// What the deployment expectation must say, in any wording around it.
const EXPECTATION: [&str; 5] = [
    "HTTP/1.1",
    "HTTP/2",
    "reverse proxy",
    "terminates TLS",
    "per client",
];
/// The `[server]` keys that set the limits.
const KEYS: [&str; 4] = [
    "header_read_timeout_ms",
    "max_connections",
    "write_stall_timeout_ms",
    "body_deadline_ms",
];
/// Every page that once listed the gaps the accept loop closed.
const PAGES: [&str; 7] = [
    README,
    SECURITY,
    OPERATIONS,
    "docs/limitations.md",
    "docs/architecture.md",
    "docs/platforms.md",
    "CONTRIBUTING.md",
];
/// What those pages said before the accept loop, lower-cased.
const CLOSED_GAPS: [&str; 9] = [
    "no header-read timeout",
    "no header-read or body timeout",
    "no gateway body deadline",
    "no total deadline on reading a request body",
    "no cap on connections",
    "no connection cap",
    "cleartext http/2 is accepted",
    "accept cleartext http/2",
    "accepts cleartext http/2",
];

/// The code's defaults, as the pages write them.
fn defaults() -> [String; 4] {
    [
        format!("{} s", HEADER_READ_TIMEOUT.as_secs()),
        MAX_CONNECTIONS.to_string(),
        format!("{} s", WRITE_STALL_TIMEOUT.as_secs()),
        format!("{} s", BODY_DEADLINE.as_secs()),
    ]
}

fn read(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(root.join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// The lines under `heading` (a line of its own) up to the next heading of the
/// same or a higher level.
fn section<'a>(text: &'a str, heading: &str) -> Vec<&'a str> {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let lines = text.lines().skip_while(|line| *line != heading).skip(1);
    let mut kept = Vec::new();
    for line in lines {
        let depth = line.chars().take_while(|c| *c == '#').count();
        if depth > 0 && depth <= level && line[depth..].starts_with(' ') {
            break;
        }
        kept.push(line);
    }
    kept
}

/// GitHub's anchor for a heading: lower case, spaces to hyphens, everything
/// but letters, digits, hyphens and underscores dropped.
fn anchor(heading: &str) -> String {
    heading
        .trim_start_matches('#')
        .trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect()
}

/// The README's list entry about the listener limits.
fn readme_bullet(readme: &str) -> String {
    let bullets = section(readme, NOT_THERE_YET_HEADING);
    let bullet: Vec<&str> = bullets
        .iter()
        .copied()
        .filter(|line| line.starts_with("- ") && line.contains("header-read timeout"))
        .collect();
    assert_eq!(
        bullet.len(),
        1,
        "{README}: expected one bullet under {NOT_THERE_YET_HEADING:?} about the listener limits"
    );
    bullet[0].to_owned()
}

/// The expectation's phrases and the code's defaults that `text` lacks.
fn missing(text: &str) -> Vec<String> {
    EXPECTATION
        .into_iter()
        .map(str::to_owned)
        .chain(defaults())
        .filter(|phrase| !text.contains(phrase.as_str()))
        .collect()
}

#[test]
fn the_readme_states_the_listener_limits_their_keys_and_what_is_left_to_the_proxy() {
    // Arrange
    let readme = read(README);

    // Act
    let bullet = readme_bullet(&readme);

    // Assert
    assert_eq!(missing(&bullet), Vec::<String>::new(), "{README}'s bullet");
    for phrase in KEYS.into_iter().chain(["request_timeout", "408", "no TLS"]) {
        assert!(
            bullet.contains(phrase),
            "{README}'s bullet lacks {phrase:?}"
        );
    }
}

#[test]
fn security_md_says_the_same_expectation_in_its_scope() {
    // Arrange
    let security = read(SECURITY);
    let out_of_scope = section(&security, "## What's out of scope").join("\n");

    // Act
    let lacking = missing(&out_of_scope);

    // Assert
    assert_eq!(
        lacking,
        Vec::<String>::new(),
        "{SECURITY}'s out-of-scope list"
    );
}

#[test]
fn the_operations_page_links_the_readme_bullet_at_a_heading_that_exists() {
    // Arrange
    let operations = read(OPERATIONS);
    let link = format!("](../README.md#{NOT_THERE_YET_ANCHOR})");
    let topology = section(&operations, "## Deployment topology").join("\n");

    // Act
    let readme_anchors: Vec<String> = read(README)
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(anchor)
        .collect();

    // Assert
    assert!(
        readme_anchors.contains(&NOT_THERE_YET_ANCHOR.to_owned()),
        "{README} has no heading that makes #{NOT_THERE_YET_ANCHOR}"
    );
    let paragraph = topology
        .split("\n\n")
        .find(|text| text.contains(&link) && text.contains("header-read timeout"));
    assert!(
        paragraph.is_some(),
        "{OPERATIONS}'s deployment topology section lacks a paragraph about the header-read \
         timeout that links {link}"
    );
    assert_eq!(
        missing(&topology),
        Vec::<String>::new(),
        "{OPERATIONS}'s topology"
    );
}

#[test]
fn the_operations_page_and_the_example_config_name_every_server_key() {
    // Arrange
    let topology = section(&read(OPERATIONS), "## Deployment topology").join("\n");
    let example = read(EXAMPLE_CONFIG);

    for key in KEYS {
        // Act + Assert
        assert!(
            topology.contains(key),
            "{OPERATIONS}'s topology lacks {key}"
        );
        assert!(example.contains(key), "{EXAMPLE_CONFIG} lacks {key}");
    }
}

#[test]
fn no_page_still_says_the_gaps_the_accept_loop_closed() {
    for page in PAGES {
        // Arrange
        let text = read(page).to_lowercase();

        // Act
        let stale: Vec<&str> = CLOSED_GAPS
            .into_iter()
            .filter(|phrase| text.contains(phrase))
            .collect();

        // Assert
        assert_eq!(stale, Vec::<&str>::new(), "{page} still says these");
    }
}

/// The admin API gives every request 10 s, body included (and 8 at once), so
/// the body deadline is the gateway listener's. The three pages must
/// not say it of every listener.
#[test]
fn the_body_deadline_is_scoped_to_the_gateway_listener_in_every_page() {
    // Arrange
    let readme = readme_bullet(&read(README));
    let security = section(&read(SECURITY), "## What's out of scope").join("\n");
    let operations = section(&read(OPERATIONS), "## Deployment topology").join("\n");

    for (page, text) in [
        (README, readme),
        (SECURITY, security),
        (OPERATIONS, operations),
    ] {
        // Act + Assert: the scope, and the admin API's bound.
        assert!(
            text.contains("gateway listener") || text.contains("gateway's"),
            "{page} doesn't scope the body deadline to the gateway listener"
        );
        assert!(
            text.contains("admin API"),
            "{page} lacks the admin API's bound"
        );
        assert!(text.contains("10 s"), "{page} lacks the admin API's 10 s");
    }
}

#[test]
fn the_anchor_helper_matches_githubs_for_the_readme_heading() {
    // Arrange + Act + Assert
    assert_eq!(anchor(NOT_THERE_YET_HEADING), NOT_THERE_YET_ANCHOR);
    assert_eq!(anchor("## What's out of scope"), "whats-out-of-scope");
}

#[test]
fn a_section_ends_at_the_next_heading_of_its_level_or_above() {
    // Arrange
    let text = "## A\n### B\nin b\n#### C\nin c\n### D\nin d\n## E\nin e\n#not a heading\n";

    // Act + Assert
    assert_eq!(section(text, "### B"), ["in b", "#### C", "in c"]);
    assert_eq!(section(text, "## A").len(), 6);
    assert_eq!(section(text, "## E"), ["in e", "#not a heading"]);
}
