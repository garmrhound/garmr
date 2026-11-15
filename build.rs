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
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    let watched = ["HEAD", "packed-refs"]
        .into_iter()
        .map(str::to_owned)
        .chain(branch);
    for name in watched {
        if let Some(path) = git(&["rev-parse", "--git-path", &name])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    git(&["rev-parse", "--verify", "HEAD"])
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
