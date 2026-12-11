//! Build script: rebuilds when a migration changes (`sqlx::migrate!` embeds
//! them), and records the commit `garmr version` prints.

use std::{path::Path, process::Command};

/// The variable `src/cli/version.rs` reads. Set it in the environment to
/// pass a commit in (a container build has no `.git`); it is still checked.
const COMMIT_ENV: &str = "GARMR_GIT_COMMIT";
/// Hex digits of the commit kept: enough to be unique in practice.
const SHORT_COMMIT_LEN: usize = 12;
/// Fewer than this is not a commit (git's own shortest abbreviation).
const MIN_COMMIT_LEN: usize = 7;

fn main() {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-env-changed={COMMIT_ENV}");
    let commit = std::env::var(COMMIT_ENV)
        .ok()
        .or_else(git_commit)
        .and_then(|commit| checked(&commit));
    if let Some(commit) = commit {
        println!("cargo:rustc-env={COMMIT_ENV}={commit}");
    }
}

/// The checked-out commit, rerunning this script when it moves. `None`
/// outside a git checkout or without git.
fn git_commit() -> Option<String> {
    // HEAD changes on a checkout; the branch's ref (loose or packed) on a
    // commit. Only existing paths: a missing one would rerun every build.
    for name in ["HEAD", "packed-refs"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    // The branch's loose ref is missing while it is packed, and the next
    // commit writes it: watch it, or the nearest directory above it under
    // `refs`, so that commit reruns this script (a stale stamp otherwise).
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--git-path", &branch])
        && let Some(refs) = git(&["rev-parse", "--git-path", "refs"])
        && let Some(target) = watch_target(Path::new(&path), Path::new(&refs))
    {
        println!("cargo:rerun-if-changed={}", target.display());
    }
    git(&["rev-parse", "--verify", "HEAD"])
}

/// What to watch for a ref file at `path` that may not exist yet: the file
/// itself, else its nearest existing directory still under `refs` (Cargo
/// rescans a watched directory, so the file's creation there counts as a
/// change). `None` if nothing under `refs` exists: never a directory above
/// it, whose rescan would take in all of git's objects.
pub(crate) fn watch_target<'a>(path: &'a Path, refs: &Path) -> Option<&'a Path> {
    path.ancestors()
        .take_while(|dir| dir.starts_with(refs))
        .find(|dir| dir.exists())
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The commit shortened, if it is hex of a plausible length; anything else
/// is dropped rather than embedded in the binary.
fn checked(commit: &str) -> Option<String> {
    let commit = commit.trim();
    let hex = commit.len() >= MIN_COMMIT_LEN && commit.bytes().all(|b| b.is_ascii_hexdigit());
    hex.then(|| commit[..commit.len().min(SHORT_COMMIT_LEN)].to_ascii_lowercase())
}
