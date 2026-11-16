//! What a test that starts the real `garmr` binary after
//! `Command::env_clear()` passes back, so coverage still sees the child.

use std::ffi::OsString;

/// Where an instrumented binary writes its coverage profile; `cargo llvm-cov`
/// sets it for the tests it runs.
const LLVM_PROFILE_FILE: &str = "LLVM_PROFILE_FILE";

/// `LLVM_PROFILE_FILE` as this process has it, for `Command::envs` after
/// `env_clear()`. Under coverage the child then writes its profile where
/// `cargo llvm-cov` reads, not as an uncounted `default_*.profraw` in its
/// working directory. Outside coverage it is unset, and the child's
/// environment is unchanged.
pub fn llvm_profile_file() -> Option<(&'static str, OsString)> {
    std::env::var_os(LLVM_PROFILE_FILE).map(|value| (LLVM_PROFILE_FILE, value))
}
