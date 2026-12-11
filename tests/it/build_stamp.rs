//! `build.rs`'s commit stamp: the branch's ref is watched even while it is
//! packed (no loose file), so the next commit, which writes the loose ref,
//! reruns the build script and `garmr version` names the new commit. Before
//! this, a packed ref left the stamp at the commit the binary was first
//! built at (the bench's 2026-12-10 stale stamp).

use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[allow(dead_code)]
#[path = "../../build.rs"]
mod build_script;

use build_script::watch_target;

/// Runs git in `repo` with no user or system config, failing the test if
/// git fails. `None` if git isn't installed (the test then skips).
fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=stamp",
            "-c",
            "user.email=stamp@example.invalid",
        ])
        .args(args)
        .output()
        .ok()?;
    assert!(output.status.success(), "git {args:?}: {output:?}");
    Some(
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim()
            .to_owned(),
    )
}

/// A fresh repository with one commit on `branch`, its refs packed and
/// pruned (so the branch has no loose ref file), or `None` without git.
fn packed_repo(branch: &str) -> Option<PathBuf> {
    let repo = std::env::temp_dir().join(format!("garmr-stamp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&repo).expect("repo dir");
    if git(&repo, &["init", "-q", "-b", branch]).is_none() {
        eprintln!("SKIPPED: git is not installed");
        return None;
    }
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    git(&repo, &["pack-refs", "--all", "--prune"]);
    Some(repo)
}

fn refs(repo: &Path) -> PathBuf {
    repo.join(".git").join("refs")
}

#[test]
fn a_packed_branch_watches_the_directory_its_next_commit_writes_into() {
    for branch in ["main", "feature/nested"] {
        // Arrange: the branch is packed, so its loose ref doesn't exist.
        let Some(repo) = packed_repo(branch) else {
            return;
        };
        let loose = refs(&repo).join("heads").join(branch);
        assert!(!loose.exists(), "{branch} still has a loose ref");

        // Act
        let target = watch_target(&loose, &refs(&repo)).map(Path::to_path_buf);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "second"]);

        // Assert: a directory that exists, under refs, and holds the loose
        // ref the commit wrote, so Cargo's rescan of it sees the change.
        let target = target.unwrap_or_else(|| panic!("{branch}: nothing watched"));
        assert!(target.is_dir(), "{branch}: {target:?}");
        assert!(target.starts_with(refs(&repo)), "{branch}: {target:?}");
        assert!(loose.exists(), "{branch}: the commit wrote no loose ref");
        assert!(loose.starts_with(&target), "{branch}: {target:?}");
        let _ = std::fs::remove_dir_all(&repo);
    }
}

#[test]
fn a_loose_branch_ref_is_watched_itself() {
    // Arrange
    let Some(repo) = packed_repo("main") else {
        return;
    };
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "second"]);
    let loose = refs(&repo).join("heads").join("main");

    // Act
    let target = watch_target(&loose, &refs(&repo));

    // Assert
    assert_eq!(target, Some(loose.as_path()));
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn nothing_above_refs_is_ever_watched() {
    // Arrange: a path under a refs directory that doesn't exist.
    let root = std::env::temp_dir().join(format!("garmr-stamp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("root");
    let refs = root.join(".git").join("refs");
    let loose = refs.join("heads").join("main");

    // Act
    let target = watch_target(&loose, &refs);

    // Assert: not `.git` or the checkout, though both exist.
    assert_eq!(target, None);
    let _ = std::fs::remove_dir_all(&root);
}
