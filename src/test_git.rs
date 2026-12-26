//! Git for the tests, kept away from the repository they are run from. Shared by the unit
//! tests and, by path, by those in `tests/`.
//!
//! In a hook and in `git rebase --exec`, git passes its repository down in `GIT_DIR`,
//! `GIT_WORK_TREE`, `GIT_INDEX_FILE` and others, which win over `-C`: a test committing to
//! its own repository would commit to that one.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Once;

/// The `GIT_*` variables of this process.
fn inherited() -> impl Iterator<Item = OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_string_lossy().starts_with("GIT_"))
}

/// Makes `command`, and the git it may run, ignore the repository of the caller.
pub fn detached(mut command: Command) -> Command {
    for name in inherited() {
        command.env_remove(name);
    }
    command
}

/// Makes this whole process ignore the repository of the caller, for the tests of code that
/// runs git itself.
#[allow(dead_code)] // The tests in `tests/` run that code in another process.
pub fn detach_process() {
    static DETACHED: Once = Once::new();
    DETACHED.call_once(|| {
        for name in inherited() {
            // SAFETY: the other threads read the environment only through `std`, which
            // locks it.
            unsafe { std::env::remove_var(name) };
        }
    });
}

/// Runs git in `root` with a throwaway identity.
pub fn run(root: &Path, args: &[&str]) -> io::Result<Output> {
    let mut command = detached(Command::new("git"));
    command.arg("-C").arg(root);
    for setting in ["user.name=t", "user.email=t@t", "commit.gpgsign=false"] {
        command.args(["-c", setting]);
    }
    command.args(args).output()
}

/// Runs `test` of this test binary as from a hook of a repository created in `dir`, and
/// checks that it passes and leaves that repository as it was.
pub fn check_from_a_hook(dir: &Path, test: &str) {
    let git = |args: &[&str]| {
        let out = run(dir, args).unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out.stdout
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "one"]);
    let state = || {
        (
            git(&["log", "--all", "--format=%H"]),
            git(&["status", "-s"]),
        )
    };
    let before = state();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env("GIT_DIR", dir.join(".git"))
        .env("GIT_WORK_TREE", dir)
        .env("GIT_INDEX_FILE", dir.join(".git/index"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "no test {test}: {text}");
    assert_eq!(state(), before, "{test} changed the repository");
}
