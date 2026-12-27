//! Git for the tests, kept away from the repository they are run from. Shared by the unit
//! tests and, by path, by those in `tests/`.
//!
//! In a hook and in `git rebase --exec`, git passes its repository down in `GIT_DIR`,
//! `GIT_WORK_TREE`, `GIT_INDEX_FILE` and others, which win over `-C`: a test committing to
//! its own repository would commit to that one.

use std::io;
use std::path::Path;
use std::process::{Command, Output};

/// Makes `command`, and the git it may run, ignore the repository of the caller. The code
/// that runs git itself does not need it: see `src/git.rs`.
pub fn detached(mut command: Command) -> Command {
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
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
