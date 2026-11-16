//! The release pipeline's promises that live in text files, not code: the
//! image is built with the commit `garmr version` prints, and the release
//! notes tell a downloader to set the executable bit. The pipeline itself
//! runs only on a `v*` tag, so these checks catch a regression first.

use std::path::Path;

fn read(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// The lines of the Dockerfile's first stage (up to the second `FROM`).
fn build_stage(dockerfile: &str) -> Vec<&str> {
    dockerfile
        .lines()
        .skip_while(|line| !line.starts_with("FROM "))
        .enumerate()
        .take_while(|(i, line)| *i == 0 || !line.starts_with("FROM "))
        .map(|(_, line)| line)
        .collect()
}

#[test]
fn the_build_stage_declares_the_commit_argument_before_cargo_build() {
    // Arrange
    let dockerfile = read("Dockerfile");
    let stage = build_stage(&dockerfile);

    // Act
    let arg = stage
        .iter()
        .position(|line| line.trim() == "ARG GARMR_GIT_COMMIT");
    let build = stage
        .iter()
        .position(|line| line.contains("cargo build --release"));

    // Assert
    let (Some(arg), Some(build)) = (arg, build) else {
        panic!("the build stage needs `ARG GARMR_GIT_COMMIT` and `cargo build --release`");
    };
    assert!(arg < build, "the ARG must come before the cargo build");
}

#[test]
fn the_release_image_is_built_with_the_tagged_commit() {
    // Arrange
    let workflow = read(".github/workflows/release.yml");

    // Act
    let passes_commit = workflow
        .lines()
        .any(|line| line.trim() == "build-args: GARMR_GIT_COMMIT=${{ github.sha }}");

    // Assert
    assert!(
        passes_commit,
        "release.yml's image build must pass GARMR_GIT_COMMIT=${{{{ github.sha }}}}"
    );
}

#[test]
fn the_release_notes_tell_downloaders_to_set_the_executable_bit() {
    // Arrange
    let workflow = read(".github/workflows/release.yml");

    // Act
    let notes_say_chmod = workflow
        .lines()
        .any(|line| line.contains("echo") && line.contains("chmod +x garmr-$VERSION-"));

    // Assert
    assert!(
        notes_say_chmod,
        "the release notes must show the chmod +x step"
    );
}

#[test]
fn the_build_stage_helper_stops_at_the_next_stage() {
    // Arrange
    let text = "# comment\nFROM a AS build\nRUN x\nFROM b\nRUN y\n";

    // Act
    let stage = build_stage(text);

    // Assert
    assert_eq!(stage, ["FROM a AS build", "RUN x"]);
}
