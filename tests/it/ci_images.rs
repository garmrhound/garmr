//! CI's Postgres must be the one `compose.yaml` runs, so the database tests
//! in CI exercise the image a developer runs locally. Dependabot moves the
//! digest in `compose.yaml` only; a workflow that names an older image
//! would test against a Postgres nobody else uses.

use std::{fs, path::Path};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// Every `image: postgres…` value in `text`, with its line number.
fn postgres_images(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let value = line.trim().strip_prefix("image:")?.trim();
            value
                .starts_with("postgres:")
                .then(|| (index + 1, value.to_owned()))
        })
        .collect()
}

fn workflow_files() -> Vec<std::path::PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(root().join(".github/workflows"))
        .expect(".github/workflows is readable")
        .map(|entry| entry.expect("a readable entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == "yml" || ext == "yaml")
        })
        .collect();
    paths.sort();
    paths
}

#[test]
fn postgres_images_finds_only_postgres_image_lines() {
    // Arrange
    let text = "services:\n  db:\n    image: postgres:17-alpine@sha256:ab\n    other: postgres:1\n  web:\n    image: nginx:1\n";

    // Act
    let images = postgres_images(text);

    // Assert
    assert_eq!(images, vec![(3, "postgres:17-alpine@sha256:ab".to_owned())]);
}

#[test]
fn every_workflow_runs_the_postgres_image_compose_runs() {
    // Arrange
    let compose = fs::read_to_string(root().join("compose.yaml")).expect("compose.yaml");
    let compose_images = postgres_images(&compose);
    assert_eq!(
        compose_images.len(),
        1,
        "compose.yaml should name one postgres image: {compose_images:?}"
    );
    let expected = &compose_images[0].1;

    // Act
    let mut found = 0;
    let mut different = Vec::new();
    for path in workflow_files() {
        let text = fs::read_to_string(&path).expect("a readable workflow");
        for (line, image) in postgres_images(&text) {
            found += 1;
            if &image != expected {
                different.push(format!("{}:{line}: {image}", path.display()));
            }
        }
    }

    // Assert
    assert!(
        found > 0,
        "no workflow names a postgres image; is the scan stale?"
    );
    assert!(
        different.is_empty(),
        "these workflow images differ from compose.yaml's {expected}:\n{}",
        different.join("\n")
    );
}
