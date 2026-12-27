//! The `git` commands codenav runs: all read-only, and about the repository of a directory
//! whatever the environment says.
//!
//! In a hook and in `git rebase --exec`, git passes its repository down in variables that win
//! over the directory: with `--path` on another repository they are ignored. In a hook of the
//! same one, the index they name is the one being committed (`git commit -a` and
//! `git commit <file>` have one of their own), so it is kept.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rayon::prelude::*;

const GIT_DIR: &str = "GIT_DIR";
const WORK_TREE: &str = "GIT_WORK_TREE";
const INDEX_FILE: &str = "GIT_INDEX_FILE";

/// The variables that choose a repository, then those that choose its parts: what `git
/// rev-parse --local-env-vars` lists, without the settings of the caller (`git -c`).
const LOCATION: [&str; 6] = [
    GIT_DIR,
    WORK_TREE,
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    INDEX_FILE,
];
const PARTS: [&str; 6] = [
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_REFERENCE_BACKEND",
];

/// Git in the repository of a directory.
pub(crate) struct Git<'a> {
    root: &'a Path,
    /// The variables to change for its commands: a value, or `None` to remove them.
    env: Variables,
}

impl<'a> Git<'a> {
    /// The repository found from `root`, with nothing from the environment.
    pub fn around(root: &'a Path) -> Self {
        let env = without(&[&LOCATION[..], &PARTS[..]].concat());
        Git { root, env }
    }

    /// The one the caller means for `root`, which may take a look at all of its files: once
    /// per request.
    pub fn at(root: &'a Path) -> Self {
        let inherited = |name: &&str| env::var_os(name).is_some();
        let env = if LOCATION.iter().chain(&PARTS).any(inherited) {
            environment(root)
        } else {
            Vec::new()
        };
        Git { root, env }
    }

    /// A command that never takes optional locks (`.git/index.lock`), so it cannot make the
    /// user's own git commands fail.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        for (name, value) in &self.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
            .arg("-C")
            .arg(self.root)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null());
        command
    }

    /// The output of a command; None when git is missing or fails.
    pub fn read(&self, args: &[&str]) -> Option<Vec<u8>> {
        let out = self.command(args).stderr(Stdio::null()).output().ok()?;
        out.status.success().then_some(out.stdout)
    }

    /// Why there is no repository to read; None when there is one.
    pub fn problem(&self) -> Option<String> {
        let out = self.command(&["rev-parse", "--git-dir"]).output().ok()?;
        if out.status.success() {
            return None;
        }
        let reason = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let own = Repository::found_by(Git::around(self.root).command(&[]));
        let Some(git_dir) = env::var_os(GIT_DIR).filter(|_| own.is_none()) else {
            return Some(reason);
        };
        Some(format!(
            "{reason}\nGIT_DIR ({}) is not used: no work tree of it is known to have {} (set \
             GIT_WORK_TREE to its full path)",
            Path::new(&git_dir).display(),
            self.root.display()
        ))
    }
}

type Variables = Vec<(&'static str, Option<PathBuf>)>;

fn without(names: &[&'static str]) -> Variables {
    names.iter().map(|&name| (name, None)).collect()
}

/// The variables to change so that git, in `root`, uses the repository found there, or the
/// caller's when it has `root` in a work tree kept apart from its Git directory.
fn environment(root: &Path) -> Variables {
    let ignored = Git::around(root);
    let own = Repository::found_by(ignored.command(&[]));
    let callers = Repository::found_by(Command::new("git"));
    let index = env::var_os(INDEX_FILE).filter(|index| !index.is_empty());
    let index = index.map(|index| callers_path(callers.as_ref(), index));

    let tree = callers
        .as_ref()
        .and_then(|callers| work_tree_apart(root, callers, own.as_ref()));
    if let (Some(callers), Some(tree)) = (&callers, tree) {
        return vec![
            (GIT_DIR, Some(callers.git_dir.clone())),
            (WORK_TREE, Some(tree)),
            (INDEX_FILE, index),
        ];
    }
    match (own, callers) {
        (Some(own), callers) => {
            let is_callers = callers.is_some_and(|c| is_same(&own.git_dir, &c.git_dir));
            // A hook may have moved to another directory: the one of the index tells its
            // repository, unless it is a temporary file kept outside.
            let index = index.filter(|index| match index.parent().filter(is_git_dir) {
                Some(git_dir) => is_same(&own.git_dir, git_dir),
                None => is_callers,
            });
            let mut env = if is_callers {
                without(&LOCATION)
            } else {
                ignored.env
            };
            env.push((INDEX_FILE, index));
            env
        }
        (None, _) => ignored.env,
    }
}

/// The work tree of the caller's repository, if it has `root` in it. When `own`, the
/// repository found from `root`, is there, only if it is a directory inside that one.
fn work_tree_apart(root: &Path, callers: &Repository, own: Option<&Repository>) -> Option<PathBuf> {
    let given = env::var_os(WORK_TREE).map(PathBuf::from);
    let is_declared = match &given {
        Some(tree) => tree.is_absolute(),
        None => callers_git(&["config", "core.worktree"]).is_some(),
    };
    if given.is_none() && !is_declared && own.is_some() {
        return None;
    }
    let is_apart = |tree: &&Path| {
        is_inside(root, tree)
            && own
                .is_none_or(|own| is_inside(tree, &own.work_tree) && !is_same(tree, &own.work_tree))
    };
    let callers_tree = Some(callers.work_tree.as_path()).filter(is_apart);
    if is_declared {
        return callers_tree.map(Path::to_path_buf);
    }
    // Git takes the current directory, and passes `.` to the hooks, which may have moved
    // since: the files tell where the work tree is.
    let mut trees = callers_tree
        .into_iter()
        .chain(Some(root).filter(is_apart))
        .peekable();
    trees.peek()?;
    let files = tracked_files();
    if files.is_empty() {
        return is_same(&callers.work_tree, root).then(|| root.to_path_buf());
    }
    trees
        .find(|tree| has_most_of(tree, &files))
        .map(Path::to_path_buf)
}

/// The files in the index of the caller, from the top of the work tree, without those left
/// out of a sparse checkout.
fn tracked_files() -> Vec<String> {
    let out = callers_git(&["ls-files", "-t", "-z"]).unwrap_or_default();
    let files = String::from_utf8_lossy(&out);
    // A letter for the state, a space and the path.
    files
        .split('\0')
        .filter(|file| !file.starts_with('S'))
        .filter_map(|file| Some(file.get(2..)?.to_string()))
        .collect()
}

fn has_most_of(tree: &Path, files: &[String]) -> bool {
    let is_there = |file: &&String| tree.join(file).symlink_metadata().is_ok();
    files.par_iter().filter(is_there).count() * 2 > files.len()
}

/// The output of git in the caller's repository, with the current directory as its work
/// tree; None when it fails.
fn callers_git(args: &[&str]) -> Option<Vec<u8>> {
    let mut git = Command::new("git");
    git.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    let out = git.env(WORK_TREE, ".").output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// The path the disk, and so the graph, has for the `path` git reports, relative to `root`;
/// None when it is the same. On macOS git composes the accents (`core.precomposeUnicode`)
/// of names that may be saved otherwise, and both forms reach the same file. Elsewhere they
/// are different files.
pub(crate) fn path_on_disk(root: &Path, path: &str) -> Option<String> {
    if path.is_ascii() || !cfg!(target_os = "macos") {
        return None;
    }
    let mut parent = root.to_path_buf();
    let names = path.split('/').map(|name| {
        let found = (!name.is_ascii()).then(|| name_on_disk(&parent.join(name)));
        parent.push(name);
        found.flatten().unwrap_or_else(|| name.to_string())
    });
    let on_disk = names.collect::<Vec<_>>().join("/");
    (on_disk != path).then_some(on_disk)
}

/// The name of a file as it is saved; None if there is no such file, or if it is a link.
fn name_on_disk(file: &Path) -> Option<String> {
    let is_link = file.symlink_metadata().ok()?.is_symlink();
    let saved = file.canonicalize().ok().filter(|_| !is_link)?;
    Some(saved.file_name()?.to_str()?.to_string())
}

struct Repository {
    git_dir: PathBuf,
    work_tree: PathBuf,
}

impl Repository {
    /// The one `git` uses, as set up.
    fn found_by(mut git: Command) -> Option<Self> {
        let out = git
            .args(["rev-parse", "--absolute-git-dir", "--show-toplevel"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        let text = String::from_utf8(out.stdout).ok()?;
        let mut lines = text.lines().map(PathBuf::from);
        Some(Repository {
            git_dir: lines.next()?,
            work_tree: lines.next()?,
        })
    }
}

/// `path` of the caller's environment, made absolute: git takes it from the top of the work
/// tree when it runs inside, else from the current directory.
fn callers_path(callers: Option<&Repository>, path: OsString) -> PathBuf {
    let here = env::current_dir().unwrap_or_default();
    let top = callers.map(|c| &c.work_tree);
    let top = top.filter(|top| is_inside(&here, top));
    top.unwrap_or(&here).join(path)
}

fn is_git_dir(dir: &&Path) -> bool {
    dir.join("HEAD").is_file()
}

/// Whether `path` is `dir` or under it.
fn is_inside(path: &Path, dir: &Path) -> bool {
    canonical(path).starts_with(canonical(dir))
}

fn is_same(a: &Path, b: &Path) -> bool {
    canonical(a) == canonical(b)
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}
