//! `garmr version`: what this binary is, for bug reports and audits. The
//! commit comes from `build.rs` (`GARMR_GIT_COMMIT`), `unknown` when the
//! build had no git checkout and no commit was passed in, as in an image
//! built from a context without `.git`.

use crate::pricing::{BUILT_IN_CATALOGS, Catalog};

/// The commit this binary was built from, or [`UNKNOWN_COMMIT`].
pub const GIT_COMMIT: &str = match option_env!("GARMR_GIT_COMMIT") {
    Some(commit) => commit,
    None => UNKNOWN_COMMIT,
};
/// Shown when the build could not tell its commit.
pub const UNKNOWN_COMMIT: &str = "unknown";
/// `rust-version` in `Cargo.toml`: the oldest compiler that builds Garmr.
pub const MSRV: &str = env!("CARGO_PKG_RUST_VERSION");

/// The text `garmr version` prints: the crate version, the commit, each
/// built-in price catalog's version (or why it failed to load) and the
/// MSRV.
#[must_use]
pub fn version_text() -> String {
    let catalogs: Vec<String> = BUILT_IN_CATALOGS
        .iter()
        .map(|(name, _)| match Catalog::built_in_named(name) {
            Ok(catalog) => format!("  {name:<10} {}", catalog.version()),
            Err(_) => format!("  {name:<10} (failed to load)"),
        })
        .collect();
    format!(
        "garmr {version}\ncommit       {GIT_COMMIT}\nrust-version {MSRV}\nprice catalogs\n{}\n",
        catalogs.join("\n"),
        version = env!("CARGO_PKG_VERSION"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_names_the_crate_version_commit_msrv_and_each_catalog() {
        // Act
        let text = version_text();

        // Assert
        assert!(
            text.starts_with(&format!("garmr {}\n", env!("CARGO_PKG_VERSION"))),
            "{text}"
        );
        assert!(
            text.contains(&format!("commit       {GIT_COMMIT}\n")),
            "{text}"
        );
        assert!(!MSRV.is_empty());
        assert!(text.contains(&format!("rust-version {MSRV}\n")), "{text}");
        for (name, _) in BUILT_IN_CATALOGS {
            let catalog = Catalog::built_in_named(name).unwrap();
            assert!(
                text.contains(&format!("  {name:<10} {}", catalog.version())),
                "{text}"
            );
        }
        assert!(!text.contains("failed to load"), "{text}");
    }

    #[test]
    fn the_commit_is_hex_or_unknown() {
        // The build script passes only a checked hex commit.
        assert!(
            GIT_COMMIT == UNKNOWN_COMMIT
                || (GIT_COMMIT.len() >= 7 && GIT_COMMIT.bytes().all(|b| b.is_ascii_hexdigit())),
            "{GIT_COMMIT}"
        );
    }
}
