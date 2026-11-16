//! Every test file is compiled. Under `tests/it` a file that no module
//! declares compiles to nothing, so its tests never run; beside `tests/it`
//! a new file or folder becomes a test binary of its own. Neither fails
//! anything else, so this does.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// The test binaries: everything in `tests/it`, and the overshoot load
/// scenarios, which must run alone (`tests/it/main.rs` says why).
const BINARIES: [&str; 2] = ["it", "overshoot"];
/// Data the tests and the library's unit tests read, not a binary.
const FIXTURES: &str = "fixtures";

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn name_of(path: &Path) -> String {
    path.file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| panic!("a name that isn't UTF-8: {}", path.display()))
        .to_owned()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    paths.sort();
    paths
}

/// The modules `file` declares with `mod name;`, at any visibility.
fn declared(file: &Path) -> BTreeSet<String> {
    let text =
        fs::read_to_string(file).unwrap_or_else(|error| panic!("read {}: {error}", file.display()));
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = ["pub(crate) ", "pub(super) ", "pub "]
                .iter()
                .find_map(|visibility| line.strip_prefix(visibility))
                .unwrap_or(line);
            let name = line.strip_prefix("mod ")?.strip_suffix(';')?;
            Some(name.trim().to_owned())
        })
        .collect()
}

/// Pushes onto `missing` every file and folder in `dir` that `module`
/// (the file whose modules live in `dir`) doesn't declare, and so on down.
fn undeclared(dir: &Path, module: &Path, missing: &mut Vec<PathBuf>) {
    let declared = declared(module);
    for path in entries(dir) {
        if path == module {
            continue;
        }
        if path.is_dir() {
            let name = name_of(&path);
            if !declared.contains(&name) {
                missing.push(path);
                continue;
            }
            // `x/`'s modules are declared in `x.rs` beside it, else `x/mod.rs`.
            let beside = dir.join(format!("{name}.rs"));
            let inside = path.join("mod.rs");
            let child = if beside.is_file() { beside } else { inside };
            if child.is_file() {
                undeclared(&path, &child, missing);
            } else {
                missing.push(child);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs")
            && !declared.contains(&name_of(&path))
        {
            missing.push(path);
        }
    }
}

#[test]
fn every_test_file_is_declared_by_its_parent_module() {
    // Arrange
    let mut missing = Vec::new();

    // Act
    for binary in BINARIES {
        let dir = tests_dir().join(binary);
        undeclared(&dir, &dir.join("main.rs"), &mut missing);
    }

    // Assert
    assert!(
        missing.is_empty(),
        "never compiled, so their tests never run (add `mod <name>;` to the \
         parent module): {missing:#?}"
    );
}

#[test]
fn the_only_test_binaries_are_it_and_overshoot() {
    // Arrange
    let expected: BTreeSet<String> = BINARIES
        .iter()
        .chain([&FIXTURES])
        .map(|name| (*name).to_owned())
        .collect();

    // Act: cargo makes a binary of every `tests/*.rs` and `tests/*/main.rs`.
    let found: BTreeSet<String> = entries(&tests_dir())
        .iter()
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .expect("a UTF-8 name")
                .to_owned()
        })
        .collect();

    // Assert
    assert_eq!(
        found, expected,
        "a new suite is a module of tests/it (tests/it/main.rs), not a file or \
         folder beside it"
    );
}
