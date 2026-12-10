//! What the bridge does of Git for a project: it sets kerfd up as the program Git merges
//! `project.kerf` with, and reads the repository with a `git` that takes no locks.

use kerf_collab::git;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

/// A read-only `git` in `dir` that takes no locks: its trimmed output, or
/// `None` when it fails or prints nothing.
#[expect(
    clippy::disallowed_methods,
    reason = "short-lived and waited on: a read-only git that takes no locks"
)]
pub(crate) fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Process::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// The program git runs to merge `project.kerf`, as kerfd chooses it: the
/// `KERF_MERGE_DRIVER` override, else this bridge's kerfd.
fn merge_driver(binary: &Path) -> Option<PathBuf> {
    let program = std::env::var_os("KERF_MERGE_DRIVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| binary.to_owned());
    kerf_paths::program_path(&program, std::env::var_os("PATH").as_deref())
}

/// Set the merge driver up in the repository the project in `directory` is, so that a
/// merge made outside Kerf merges `project.kerf` as kerfd does. Nothing for a project that
/// is no repository.
pub(crate) fn ensure_merge_driver(directory: &Path, binary: &Path) {
    if !git::is_repository(directory) {
        return;
    }
    if let Some(driver) = merge_driver(binary)
        && let Err(error) = git::ensure_merge_driver(directory, &driver)
    {
        log::warn!("the merge driver was not set up, so Git merges project.kerf as text: {error}");
    }
}
