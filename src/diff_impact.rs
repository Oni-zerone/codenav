//! Impact of local changes or of a branch: reads `git diff`, maps the changed lines to the
//! symbols they belong to, finds everything that depends on them, and lists the code that
//! was removed (which the updated graph no longer has).

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::extract::{self, Def, FileFacts, MemberUseKind};
use crate::git::{self, Git};
use crate::graph::{Confidence, Graph, SymKind};
use crate::lang::Lang;
use crate::members::{MemberDecl, MemberOwner};
use crate::query;
use crate::tests_for;
use crate::vcs;

/// Which changes to analyse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffSource {
    /// Every uncommitted change (staged or not, and untracked files) against HEAD.
    WorkingTree,
    /// Staged changes against HEAD.
    Staged,
    /// Commits on the current branch since it left `base` (`base...HEAD`).
    Base(String),
}

impl DiffSource {
    fn describe(&self) -> String {
        match self {
            DiffSource::WorkingTree => "uncommitted changes vs HEAD".into(),
            DiffSource::Staged => "staged changes vs HEAD".into(),
            DiffSource::Base(b) => format!("{b}...HEAD"),
        }
    }
}

/// Changed lines in the new version of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Lines `a..=b` are new or changed.
    Lines(u32, u32),
    /// Lines were removed right after line `c` (nothing added).
    After(u32),
}

/// What one diff says about a file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FileDiff {
    pub ranges: Vec<Range>,
    /// Removed or changed lines in the old version.
    pub old_ranges: Vec<(u32, u32)>,
    pub added: bool,
    pub deleted: bool,
    pub renamed_from: Option<String>,
    /// How many lines each change adds (or removes, when negative) after an old line.
    shifts: Vec<(u32, i64)>,
}

impl FileDiff {
    /// Whether the diff removes or changes one of the old lines `first..=last`.
    fn touches_old(&self, first: u32, last: u32) -> bool {
        self.old_ranges
            .iter()
            .any(|&(a, b)| first <= b && a <= last)
    }

    /// Where an old line is in the new version, or would be if it is gone.
    fn new_line(&self, old: u32) -> u32 {
        let before = self.shifts.iter().filter(|&&(line, _)| line < old);
        let shift: i64 = before.map(|&(_, lines)| lines).sum();
        (i64::from(old) + shift).max(1) as u32
    }
}

/// Parses `git diff -U0` output (with `a/` and `b/` prefixes) per path: new paths, or the
/// old path for deleted files. Hunk bodies are skipped by their line counts, so code that
/// looks like a header (`+++ x`, `--- x`) is not taken for one.
pub fn parse_diff(text: &str) -> BTreeMap<String, FileDiff> {
    let mut files: BTreeMap<String, FileDiff> = BTreeMap::new();
    let mut old: Option<String> = None;
    let mut current: Option<String> = None;
    let mut rename_from: Option<String> = None;
    let (mut old_left, mut new_left) = (0u32, 0u32);
    for line in text.lines() {
        if old_left > 0 || new_left > 0 {
            match line.as_bytes().first() {
                Some(b'-') => old_left = old_left.saturating_sub(1),
                Some(b'+') => new_left = new_left.saturating_sub(1),
                Some(b' ') => {
                    old_left = old_left.saturating_sub(1);
                    new_left = new_left.saturating_sub(1);
                }
                Some(b'\\') => {}
                _ => {
                    old_left = 0;
                    new_left = 0;
                }
            }
            if old_left > 0 || new_left > 0 || !line.starts_with("diff --git ") {
                continue;
            }
        }
        if line.starts_with("diff --git ") {
            old = None;
            current = None;
            rename_from = None;
        } else if let Some(p) = line.strip_prefix("rename from ") {
            rename_from = Some(p.trim_matches('"').to_string());
        } else if let Some(p) = line.strip_prefix("rename to ") {
            let new = p.trim_matches('"').to_string();
            files.entry(new.clone()).or_default().renamed_from = rename_from.clone();
            current = Some(new);
        } else if let Some(p) = line.strip_prefix("--- ") {
            old = path_of(p, "a/");
        } else if let Some(p) = line.strip_prefix("+++ ") {
            current = match path_of(p, "b/") {
                Some(new) => {
                    let entry = files.entry(new.clone()).or_default();
                    entry.added = old.is_none();
                    if entry.renamed_from.is_none() {
                        entry.renamed_from = rename_from.clone();
                    }
                    Some(new)
                }
                None => old
                    .clone()
                    .inspect(|o| files.entry(o.clone()).or_default().deleted = true),
            };
        } else if let (Some(hunk), Some(path)) = (line.strip_prefix("@@ "), current.as_ref()) {
            // `@@ -a[,b] +c[,d] @@`
            let side = |sign: char| -> (u32, u32) {
                let part = hunk
                    .split_whitespace()
                    .find(|p| p.starts_with(sign))
                    .unwrap_or("");
                let mut it = part.get(1..).unwrap_or("").split(',');
                let start = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                let count = it.next().and_then(|s| s.parse().ok()).unwrap_or(1);
                (start, count)
            };
            let (a, b) = side('-');
            let (c, d) = side('+');
            let entry = files.get_mut(path).expect("hunk after its file header");
            // Without old lines, `a` is the one the new lines come after.
            let last_old = if b > 0 { a + b - 1 } else { a };
            if b > 0 {
                entry.old_ranges.push((a, last_old));
            }
            entry.shifts.push((last_old, i64::from(d) - i64::from(b)));
            if !entry.deleted {
                entry.ranges.push(if d == 0 {
                    Range::After(c)
                } else {
                    Range::Lines(c, c + d - 1)
                });
            }
            old_left = b;
            new_left = d;
        }
    }
    files
}

fn path_of(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim();
    if raw == "/dev/null" {
        return None;
    }
    let raw = raw.trim_matches('"');
    Some(raw.strip_prefix(prefix).unwrap_or(raw).to_string())
}

/// The output of a git command, with unquoted paths.
fn read(git: &Git, args: &[&str]) -> Result<String> {
    let out = git
        .command(&["-c", "core.quotePath=false"])
        .args(args)
        .output()
        .map_err(|e| anyhow!("cannot run git ({e}): diff_impact needs git"))?;
    if !out.status.success() {
        // Without a repository `git diff` only tells how to use it.
        let problem = git.problem();
        let reason = problem.unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).into_owned());
        bail!("git {} failed: {}", args[0], reason.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `git diff` for `source`, paths relative to the root and limited to it, fixed prefixes
/// whatever the user's diff settings.
fn git_diff(git: &Git, source: &DiffSource) -> Result<String> {
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "-U0",
        "-M",
        "--relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    let range;
    match source {
        DiffSource::WorkingTree => args.push("HEAD"),
        DiffSource::Staged => args.push("--cached"),
        DiffSource::Base(base) => {
            range = format!("{base}...HEAD");
            args.push(&range);
        }
    }
    args.extend(["--", "."]);
    read(git, &args)
}

/// The commit the diff starts from.
fn old_revision(git: &Git, source: &DiffSource) -> Result<String> {
    match source {
        DiffSource::Base(base) => Ok(read(git, &["merge-base", base, "HEAD"])?.trim().to_string()),
        _ => Ok("HEAD".to_string()),
    }
}

/// The uncommitted files the diff does not tell about: untracked ones, each followed by a
/// NUL, for `WorkingTree`; those that differ from HEAD, a line each, for `Base`.
fn uncommitted(git: &Git, source: &DiffSource) -> Result<String> {
    match source {
        DiffSource::WorkingTree => read(
            git,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
            ],
        ),
        DiffSource::Staged => Ok(String::new()),
        DiffSource::Base(_) => read(
            git,
            &["diff", "--name-only", "--relative", "HEAD", "--", "."],
        ),
    }
}

/// How far and how wide to look.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    pub depth: u32,
    /// Affected nodes listed.
    pub limit: usize,
    pub min: Confidence,
    /// Only the changed and affected files under this directory (repo-relative), and the
    /// tests depending on them wherever they are.
    pub path: Option<&'a str>,
}

/// Whether `file` is under the directory `dir` (everything when there is none).
fn within(file: &str, dir: Option<&str>) -> bool {
    let Some(dir) = dir.map(normalize_dir).filter(|d| !d.is_empty()) else {
        return true;
    };
    file.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `./a/b/` → `a/b`; `.` → `` (the whole repository).
fn normalize_dir(dir: &str) -> &str {
    let dir = dir.trim_start_matches("./").trim_end_matches('/');
    if dir == "." { "" } else { dir }
}

/// Gives the files of `diff` the paths they have in the graph, and returns those git has for
/// the ones that change, by the new path.
fn name_as_on_disk(root: &Path, diff: &mut BTreeMap<String, FileDiff>) -> HashMap<String, String> {
    let renamed = diff
        .keys()
        .filter_map(|p| Some((git::path_on_disk(root, p)?, p.clone())));
    let mut git_names: HashMap<String, String> = renamed.collect();
    git_names.retain(|on_disk, in_git| {
        let file = diff.remove(in_git);
        // Git may have both names for the one file: that of the disk says what changed.
        let is_new = !diff.contains_key(on_disk);
        if let Some(file) = file.filter(|_| is_new) {
            diff.insert(on_disk.clone(), file);
        }
        is_new
    });
    git_names
}

pub fn diff_impact(
    g: &Graph,
    root: &Path,
    source: &DiffSource,
    opts: &Options,
) -> Result<DiffImpact> {
    if let DiffSource::Base(base) = source
        && (base.is_empty() || base.starts_with('-'))
    {
        bail!("`base` must be a branch, tag or commit, got `{base}`");
    }
    let git = &Git::at(root);
    let (text, (old_rev, uncommitted)) = rayon::join(
        || git_diff(git, source),
        || {
            rayon::join(
                // The old version, to tell which symbols were removed.
                || old_revision(git, source),
                || uncommitted(git, source),
            )
        },
    );
    let (mut diff, old_rev, uncommitted) = (parse_diff(&text?), old_rev?, uncommitted?);
    if *source == DiffSource::WorkingTree {
        // Untracked files are uncommitted too (and the index includes them).
        for path in uncommitted.split('\0').filter(|p| !p.is_empty()) {
            let entry = diff.entry(path.to_string()).or_default();
            entry.added = true;
            entry.ranges = vec![Range::Lines(1, u32::MAX)];
        }
    }
    let git_names = name_as_on_disk(root, &mut diff);
    let path = opts.path.map(normalize_dir);
    let path_on_disk = path.and_then(|path| git::path_on_disk(root, path));
    let opts = &Options {
        path: path_on_disk.as_deref().or(opts.path),
        ..*opts
    };
    let old_paths: Vec<&str> = diff
        .iter()
        .filter(|(p, _)| within(p, opts.path))
        .filter_map(|(p, fd)| old_path(p, fd))
        .collect();
    let in_git = old_paths.iter();
    let in_git = in_git.map(|&p| git_names.get(p).map_or(p, String::as_str));
    let old_files = vcs::files_at(git, &old_rev, &in_git.collect::<Vec<_>>());
    let old_files: HashMap<&str, Option<String>> = old_paths.into_iter().zip(old_files).collect();
    let sources = Sources {
        old: &|path| old_files.get(path).cloned().flatten(),
        new: &|path| std::fs::read_to_string(root.join(path)).ok(),
    };
    let mut impact = impact_of(g, source, &diff, &sources, opts);

    if let DiffSource::Base(_) = source {
        // The graph reflects the working tree: uncommitted edits shift its lines.
        let overlap: Vec<String> = uncommitted
            .lines()
            .map(|p| git::path_on_disk(root, p).unwrap_or_else(|| p.to_string()))
            .filter(|p| impact.changed_files.contains(p))
            .collect();
        if !overlap.is_empty() {
            let dirty = format!(
                "uncommitted edits in {}: changed lines are matched against the working tree, \
                 so symbols there may be off",
                overlap.join(", ")
            );
            impact.warning = Some(match impact.warning.take() {
                Some(w) => format!("{w}; {dirty}"),
                None => dirty,
            });
        }
    }
    Ok(impact)
}

/// What a diff changes and what depends on it, rendered whole (`full`) or summary first
/// (`summary`, for a text answer too long for its budget).
pub struct DiffImpact {
    describe: String,
    path: Option<String>,
    changed_files: BTreeSet<String>,
    changed: BTreeSet<usize>,
    /// Everything that depends on the changed symbols, closest first.
    hits: Vec<query::Dependent>,
    limit: usize,
    added: Vec<String>,
    deleted: Vec<String>,
    renamed: Vec<String>,
    removed: Vec<String>,
    not_indexed: Vec<String>,
    /// Set when the changed lines may not match the graph's.
    pub warning: Option<String>,
}

/// Tells the reader that the callers of removed code are not listed.
const GONE_NOTE: &str = "removed or moved code has no node in the updated graph, so its callers \
                         are not listed: search its names (search_symbols, grep) for code that \
                         may break";

/// The content of a file by path.
pub type ReadSource<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The files before the diff, and as the graph has them.
pub struct Sources<'a> {
    pub old: ReadSource<'a>,
    pub new: ReadSource<'a>,
}

/// The analysis on a parsed diff, limited to `opts.path`.
pub fn impact_of(
    g: &Graph,
    source: &DiffSource,
    diff: &BTreeMap<String, FileDiff>,
    sources: &Sources,
    opts: &Options,
) -> DiffImpact {
    let mut changed: BTreeSet<usize> = BTreeSet::new();
    let mut changed_files = BTreeSet::new();
    let mut not_indexed = Vec::new();
    let mut added = Vec::new();
    let mut deleted = Vec::new();
    let mut renamed = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let files: Vec<(&str, &FileDiff)> = diff
        .iter()
        .map(|(path, fd)| (path.as_str(), fd))
        .filter(|(path, _)| within(path, opts.path))
        .collect();
    let old_versions = OldVersion::read_all(&files, sources.old);
    let nodes_of = nodes_by_file(g);
    for ((path, fd), old) in files.into_iter().zip(old_versions) {
        let in_file = nodes_of.get(path).map_or(&[][..], Vec::as_slice);
        changed_files.insert(path.to_string());
        if let Some(from) = &fd.renamed_from {
            renamed.push(format!("{from} → {path}"));
        }
        if let Some(old) = &old {
            removed.extend(old.removed_symbols(g, in_file, fd));
        }
        if fd.deleted {
            deleted.push(path.to_string());
            continue;
        }
        if fd.added {
            added.push(path.to_string());
        }
        let Some(&file) = g.by_file.get(path) else {
            not_indexed.push(path.to_string());
            continue;
        };
        let syms: Vec<usize> = symbols(g, in_file.iter().copied()).collect();
        let mut nodes: BTreeSet<usize> = fd
            .ranges
            .iter()
            .flat_map(|&range| changed_in(g, file, &syms, range))
            .collect();
        // Whoever builds a type breaks when a field comes or goes, whether it uses that
        // field or not: the owner counts. A new field has no users to look for.
        let fields = match &old {
            Some(old) => old.compare_fields(g, file, &syms, fd, &|| (sources.new)(path)),
            None => FieldChanges::default(),
        };
        let is_new = |n: usize| g.is_field(n) && !fields.known.contains(&field_key(g, n));
        nodes = nodes
            .into_iter()
            .map(|n| if is_new(n) { g.field_owner(n) } else { n })
            .collect();
        for (name, owner) in fields.removed {
            nodes.insert(owner);
            removed.push(name);
        }
        // In a new file everything is new: its symbols, not its top-level gaps, matter.
        if fd.added {
            nodes.remove(&file);
        }
        changed.extend(nodes);
    }

    let changed_list: Vec<usize> = changed.iter().copied().collect();
    let mut seeds = query::seeds_with_overrides(g, &changed_list, opts.min);
    // A changed field is listed by itself, but whoever depends on its owner may break too:
    // not every use of a field is known. The owners come last, so that an equally sure use
    // of the field is the one shown.
    let owners: BTreeSet<usize> = changed.iter().map(|&n| g.field_owner(n)).collect();
    let owners = owners.difference(&changed);
    seeds.extend(owners.map(|&owner| (owner, Confidence::Exact)));
    // A field is among the seeds because it changed: whoever may use it counts.
    let follow = query::Follow {
        min: opts.min,
        guessed_uses: true,
    };
    let mut hits = query::dependents(g, &seeds, opts.depth, follow);
    // The tests covering the change count wherever they are.
    hits.retain(|h| within(&g.nodes[h.0].file, opts.path) || tests_for::is_test_node(g, h.0));
    let path = opts.path.map(normalize_dir).filter(|d| !d.is_empty());
    let warning = path
        .filter(|&p| !g.by_file.keys().any(|f| within(f, Some(p))))
        .map(|p| {
            format!(
                "no indexed file under {p}: `path` is a directory relative to the repository root"
            )
        });
    DiffImpact {
        describe: source.describe(),
        path: path.map(str::to_string),
        changed_files,
        changed,
        hits,
        limit: opts.limit,
        added,
        deleted,
        renamed,
        removed,
        not_indexed,
        warning,
    }
}

/// The nodes of each file, the file itself included.
fn nodes_by_file(g: &Graph) -> HashMap<&str, Vec<usize>> {
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in g.nodes.iter().enumerate() {
        by_file.entry(&n.file).or_default().push(i);
    }
    by_file
}

/// The nodes among `nodes` that are symbols, not files.
fn symbols<'a>(
    g: &'a Graph,
    nodes: impl Iterator<Item = usize> + 'a,
) -> impl Iterator<Item = usize> + 'a {
    nodes.filter(|&n| g.nodes[n].kind != SymKind::File)
}

/// Distinct `keys`, the most frequent first.
fn rank(keys: impl Iterator<Item = String>) -> Vec<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for k in keys {
        *counts.entry(k).or_default() += 1;
    }
    let mut v: Vec<(String, usize)> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().map(|(k, _)| k).collect()
}

/// Opens the summary: what comes first and what gets cut.
const SUMMARY_NOTE: &str = "summary first (too long for the budget): changed and affected \
                            directories and tests, then affected and changed symbols file by \
                            file; what is cut is at the end";

impl DiffImpact {
    /// The diff analysed and how much it changes.
    fn head(&self, g: &Graph) -> Value {
        let mut out = json!({ "diff": self.describe });
        if let Some(path) = &self.path {
            out["path"] = json!(path);
        }
        out["changed_files"] = json!(self.changed_files.len());
        out["changed_symbols"] = json!(symbols(g, self.changed.iter().copied()).count());
        out
    }

    /// Counts of the affected side, over the first `limit` dependents for the files.
    fn affected(&self, g: &Graph, out: &mut Value) -> BTreeMap<String, Vec<Value>> {
        let by_file = query::dependents_by_file(g, &self.hits, self.limit);
        out["affected_symbols"] = json!(symbols(g, self.hits.iter().map(|h| h.0)).count());
        out["affected_files"] = json!(by_file.len());
        out["truncated"] = json!(self.hits.len() > self.limit);
        by_file
    }

    /// The changed nodes per file: `Name (kind) L3-9`, or `(top-level code)` for a file.
    fn changed_by_file<'a>(&self, g: &'a Graph) -> BTreeMap<&'a str, Vec<String>> {
        let mut by_file: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for &c in &self.changed {
            let n = &g.nodes[c];
            let label = if n.kind == SymKind::File {
                "(top-level code)".to_string()
            } else {
                format!(
                    "{} ({}) L{}-{}",
                    g.qualified_name(c),
                    n.kind.as_str(),
                    n.line,
                    n.end_line
                )
            };
            by_file.entry(n.file.as_str()).or_default().push(label);
        }
        by_file
    }

    /// The file and symbol lists that have entries, by key.
    fn lists(&self) -> impl Iterator<Item = (&'static str, &Vec<String>)> {
        [
            ("new_files", &self.added),
            ("deleted_files", &self.deleted),
            ("renamed_files", &self.renamed),
            ("removed_symbols", &self.removed),
            ("not_indexed", &self.not_indexed),
        ]
        .into_iter()
        .filter(|(_, list)| !list.is_empty())
    }

    /// Whether some code was removed or moved, so its callers cannot be listed.
    fn gone(&self) -> bool {
        !(self.deleted.is_empty() && self.renamed.is_empty() && self.removed.is_empty())
    }

    /// Communities and modules touched by the change or its impact, most nodes first.
    fn touched(&self, g: &Graph) -> (Vec<String>, Vec<String>) {
        let touched = || {
            self.changed
                .iter()
                .copied()
                .chain(self.hits.iter().map(|h| h.0))
        };
        let communities = rank(
            touched()
                .filter_map(|n| g.nodes[n].community)
                .filter_map(|c| g.communities.get(c as usize))
                .map(|c| c.label.clone()),
        );
        let modules = rank(touched().map(|n| query::component(&g.nodes[n].file, 2)));
        (communities, modules)
    }

    /// Everything, the changed symbols first.
    pub fn full(&self, g: &Graph) -> Value {
        let mut out = self.head(g);
        out["changed"] = json!(self.changed_by_file(g));
        for (key, list) in self.lists() {
            out[key] = json!(list);
        }
        if self.gone() {
            out["note"] = json!(GONE_NOTE);
        }
        let (communities, modules) = self.touched(g);
        out["communities"] = json!(communities);
        out["modules"] = json!(modules);
        let by_file = self.affected(g, &mut out);
        out["by_file"] = json!(by_file);
        if let Some(w) = &self.warning {
            out["warning"] = json!(w);
        }
        out
    }

    /// For a text answer too long for its budget: the whole picture first (changed files
    /// per directory, the tests to run, affected symbols per directory), then removed code,
    /// then the affected and the changed symbols file by file, which is what gets cut.
    /// Over the same first `limit` dependents as `full`.
    pub fn summary(&self, g: &Graph) -> Value {
        let mut out = self.head(g);
        let by_file = self.affected(g, &mut out);
        out["note"] = json!(if self.gone() {
            format!("{SUMMARY_NOTE}. {GONE_NOTE}")
        } else {
            SUMMARY_NOTE.to_string()
        });
        if let Some(w) = &self.warning {
            out["warning"] = json!(w);
        }
        let files: BTreeSet<&str> = self.changed_files.iter().map(String::as_str).collect();
        let symbol_files: Vec<&str> = symbols(g, self.changed.iter().copied())
            .map(|n| g.nodes[n].file.as_str())
            .collect();
        out["changed_by_directory"] = query::files_by_directory(&files, &symbol_files);
        out["test_files"] = self.tests(g);
        let shown = &self.hits[..self.hits.len().min(self.limit)];
        out["affected_by_directory"] = query::nodes_by_directory(g, shown.iter().map(|h| h.0));
        for (key, list) in self.lists().filter(|(key, _)| *key != "new_files") {
            out[key] = json!(list);
        }
        out["communities"] = json!(self.touched(g).0);
        out["by_file"] = json!(by_file);
        if !self.added.is_empty() {
            out["new_files"] = json!(self.added);
        }
        out["changed"] = json!(self.changed_by_file(g));
        out
    }

    /// Test files to run, one line per directory: `direct` holds changed tests and tests
    /// depending on the change directly, `indirect` those reaching it through other code.
    fn tests(&self, g: &Graph) -> Value {
        let test_file = |n: usize| tests_for::is_test_node(g, n).then(|| g.nodes[n].file.as_str());
        let mut direct: BTreeSet<&str> =
            self.changed.iter().filter_map(|&c| test_file(c)).collect();
        let mut indirect = BTreeSet::new();
        for &(n, depth, _, _) in &self.hits {
            if let Some(file) = test_file(n) {
                if depth <= 1 {
                    direct.insert(file);
                } else {
                    indirect.insert(file);
                }
            }
        }
        indirect.retain(|f| !direct.contains(f));
        query::tests_by_directory(&direct, &indirect)
    }
}

/// Nodes a changed range belongs to: each symbol (or the file, for top-level code) with
/// changed lines not covered by one of its nested symbols. A pure deletion belongs to the
/// innermost symbol around both of its sides (none between symbols).
fn changed_in(g: &Graph, file: usize, syms: &[usize], range: Range) -> Vec<usize> {
    let span = |n: usize| (g.nodes[n].line, g.nodes[n].end_line);
    match range {
        Range::After(c) => syms
            .iter()
            .copied()
            .filter(|&s| span(s).0 <= c && c < span(s).1)
            .max_by_key(|&s| (span(s).0, std::cmp::Reverse(span(s).1)))
            .into_iter()
            .collect(),
        Range::Lines(a, b) => {
            let overlapping: Vec<usize> = syms
                .iter()
                .copied()
                .filter(|&s| span(s).0 <= b && a <= span(s).1)
                .collect();
            let mut out = Vec::new();
            for owner in std::iter::once(file).chain(overlapping.iter().copied()) {
                let (lo, hi) = if owner == file {
                    (a, b.min(span(file).1))
                } else {
                    (a.max(span(owner).0), b.min(span(owner).1))
                };
                // Direct children (symbols whose parent is `owner`) inside [lo, hi].
                let mut kids: Vec<(u32, u32)> = overlapping
                    .iter()
                    .filter(|&&s| g.nodes[s].parent == Some(owner))
                    .map(|&s| {
                        let (first, last) = span(s);
                        // The lines that open and close a type are its own, also when they
                        // hold a field (`interface Point { x: number }`).
                        if g.is_field(s) && owner != file {
                            let (open, close) = span(owner);
                            (first.max(open + 1), last.min(close.saturating_sub(1)))
                        } else {
                            (first, last)
                        }
                    })
                    .map(|(first, last)| (first.max(lo), last.min(hi)))
                    .filter(|(first, last)| first <= last)
                    .collect();
                kids.sort_unstable();
                let mut next = lo;
                for (s, e) in kids {
                    if s > next {
                        break;
                    }
                    next = next.max(e.saturating_add(1));
                }
                if next <= hi {
                    out.push(owner);
                }
            }
            out
        }
    }
}

/// A changed file as it was before the diff.
struct OldVersion<'a> {
    path: &'a str,
    facts: FileFacts,
}

/// Where a changed file (`path`) was before the diff; None if there is nothing to compare:
/// a file that is new, only renamed, or not source code.
fn old_path<'a>(path: &'a str, fd: &'a FileDiff) -> Option<&'a str> {
    if fd.added || (fd.ranges.is_empty() && fd.old_ranges.is_empty()) {
        return None;
    }
    let path = fd.renamed_from.as_deref().unwrap_or(path);
    Lang::from_path(Path::new(path)).map(|_| path)
}

/// The facts of a file, if it is source code.
fn facts_of(path: &str, source: Option<String>) -> Option<FileFacts> {
    let lang = Lang::from_path(Path::new(path))?;
    extract::extract(path, lang, source?.as_bytes()).ok()
}

/// What a field of the old version belonged to, through the fields it was nested in.
#[derive(Clone, Copy)]
struct OldOwner<'a> {
    name: &'a str,
    /// `None` for a constant without a node (see `MemberOwner::Constant`).
    def: Option<&'a Def>,
}

/// A field of the old version.
struct OldField<'a> {
    owner: OldOwner<'a>,
    /// Its name within the owner: `theme::ink`.
    name: String,
    decl: &'a MemberDecl,
}

/// A field of a file, to find it in both versions: the node of its owner, and its name
/// there (see `query::field_name`).
type FieldKey = (usize, String);

fn field_key(g: &Graph, field: usize) -> FieldKey {
    let owner = g.field_owner(field);
    (owner, query::field_name(g, owner, field))
}

/// The fields of a changed file before the diff, compared with those in the graph.
#[derive(Default)]
struct FieldChanges {
    /// Where the old ones are, or would be if they were still there.
    known: BTreeSet<FieldKey>,
    /// Those gone while their owner is not: `path::Owner::name (field)`, and the owner.
    removed: BTreeSet<(String, usize)>,
}

impl<'a> OldVersion<'a> {
    /// The old version of each of `files`, parsed in parallel; None for those without one
    /// to compare (see `old_path`).
    fn read_all(files: &[(&'a str, &'a FileDiff)], source: ReadSource) -> Vec<Option<Self>> {
        let sources: Vec<Option<(&'a str, String)>> = files
            .iter()
            .map(|&(path, fd)| {
                let path = old_path(path, fd)?;
                Some((path, source(path)?))
            })
            .collect();
        sources
            .into_par_iter()
            .map(|old| {
                let (path, source) = old?;
                let facts = facts_of(path, Some(source))?;
                Some(OldVersion { path, facts })
            })
            .collect()
    }

    /// Definitions touched by removed lines that no longer exist in the file, whose nodes
    /// now are `in_file`: `path::Name (kind)`.
    fn removed_symbols(&self, g: &Graph, in_file: &[usize], fd: &FileDiff) -> Vec<String> {
        let defs = &self.facts.defs;
        let still_there: BTreeSet<&str> = if fd.deleted {
            BTreeSet::new()
        } else {
            in_file
                .iter()
                .map(|&n| &g.nodes[n])
                .filter(|n| n.kind != SymKind::Field)
                .map(|n| n.name.as_str())
                .collect()
        };
        let mut out: Vec<String> = defs
            .iter()
            .filter(|d| {
                fd.touches_old(d.start_line, d.end_line) && !still_there.contains(d.name.as_str())
            })
            .map(|d| {
                // Qualify by the innermost definition around it (a method's class).
                let owner = defs
                    .iter()
                    .filter(|o| {
                        o.start_byte <= d.start_byte
                            && d.end_byte <= o.end_byte
                            && (o.start_byte, o.end_byte) != (d.start_byte, d.end_byte)
                    })
                    .max_by_key(|o| o.start_byte);
                let (name, kind) = match owner {
                    Some(o) if o.kind.is_type() && d.kind == SymKind::Function => {
                        (format!("{}::{}", o.name, d.name), SymKind::Method)
                    }
                    Some(o) => (format!("{}::{}", o.name, d.name), d.kind),
                    None => (d.name.clone(), d.kind),
                };
                format!("{}::{name} ({})", self.path, kind.as_str())
            })
            .collect();
        out.dedup();
        out
    }

    /// Every field, in source order.
    fn fields(&self) -> Vec<OldField<'_>> {
        let mut fields: Vec<OldField> = Vec::new();
        for decl in &self.facts.members.decls {
            let (owner, name) = match &decl.owner {
                MemberOwner::Def(d) => {
                    let def = &self.facts.defs[*d];
                    let name = def.name.as_str();
                    (
                        OldOwner {
                            name,
                            def: Some(def),
                        },
                        decl.name.clone(),
                    )
                }
                MemberOwner::Constant(name) => (OldOwner { name, def: None }, decl.name.clone()),
                MemberOwner::Member(m) => {
                    let outer = &fields[*m];
                    (outer.owner, format!("{}::{}", outer.name, decl.name))
                }
            };
            fields.push(OldField { owner, name, decl });
        }
        fields
    }

    /// Compares the old fields with those among `syms`, the symbols of the node `file`.
    /// `new_source` reads the file as it is now.
    fn compare_fields(
        &self,
        g: &Graph,
        file: usize,
        syms: &[usize],
        fd: &FileDiff,
        new_source: &dyn Fn() -> Option<String>,
    ) -> FieldChanges {
        let fields = syms.iter().copied().filter(|&n| g.is_field(n));
        let now: BTreeSet<FieldKey> = fields.map(|n| field_key(g, n)).collect();
        let literal_keys = OnceCell::new();
        // A constant given a type, or wrapped in a call, has no fields any more, but its
        // literal may have the same keys.
        let still_a_key = |owner: usize, name: &str| {
            let constant = &g.nodes[owner];
            let keys = || literal_keys_of(&g.nodes[file].file, new_source());
            constant.kind == SymKind::Constant
                && literal_keys
                    .get_or_init(keys)
                    .range((name.to_string(), constant.line)..)
                    .next()
                    .is_some_and(|(key, line)| key == name && *line <= constant.end_line)
        };

        let mut owners: HashMap<(&str, Option<usize>), Option<FieldKey>> = HashMap::new();
        let mut changes = FieldChanges::default();
        for field in self.fields() {
            let OldOwner { name: owner, def } = field.owner;
            let place = owners
                .entry((owner, def.map(|d| d.start_byte)))
                .or_insert_with(|| self.owner_now(g, file, syms, &now, fd, field.owner));
            let Some((node, prefix)) = place else {
                continue;
            };
            let key = (*node, format!("{prefix}{}", field.name));
            if fd.touches_old(field.decl.line, field.decl.end_line)
                && !now.contains(&key)
                && !still_a_key(*node, &field.decl.name)
            {
                let name = format!("{}::{owner}::{} (field)", self.path, field.name);
                changes.removed.insert((name, *node));
            }
            changes.known.insert(key);
        }
        changes
    }

    /// Where the fields of `owner` are now, if it is still there: its node among `syms`,
    /// or the file for a constant without one that still has some keys; and what their
    /// names start with there. `now` has the fields of the file.
    fn owner_now(
        &self,
        g: &Graph,
        file: usize,
        syms: &[usize],
        now: &BTreeSet<FieldKey>,
        fd: &FileDiff,
        owner: OldOwner,
    ) -> Option<FieldKey> {
        // At the same distance, a definition the diff leaves alone is closer than one it
        // removes.
        let distance = |n: usize, d: &Def| {
            let lines = g.nodes[n].line.abs_diff(fd.new_line(d.start_line));
            (lines, fd.touches_old(d.start_line, d.start_line))
        };
        // Of several with that name (a constant and an interface, two modules), each is
        // the closest definition of its kind.
        let is_its_own = |n: usize| {
            let same_kind = self.facts.defs.iter();
            let same_kind = same_kind.filter(|d| d.name == owner.name && d.kind == g.nodes[n].kind);
            match (same_kind.min_by_key(|d| distance(n, d)), owner.def) {
                (None, _) => true,
                (Some(closest), Some(def)) => std::ptr::eq(closest, def),
                (Some(_), None) => false,
            }
        };
        let kind = owner.def.map_or(SymKind::Constant, |d| d.kind);
        let node = syms
            .iter()
            .copied()
            .filter(|&n| g.nodes[n].name == owner.name)
            .filter(|&n| g.nodes[n].kind.is_type() || g.nodes[n].kind == SymKind::Constant)
            .filter(|&n| is_its_own(n))
            .min_by_key(|&n| (g.nodes[n].kind != kind, owner.def.map(|d| distance(n, d))));
        if let Some(node) = node {
            return Some((node, String::new()));
        }
        let prefix = format!("{}::", owner.name);
        now.iter()
            .any(|(node, name)| *node == file && name.starts_with(&prefix))
            .then_some((file, prefix))
    }
}

/// The keys of the literals of a file that are not fields in the graph, with their lines.
fn literal_keys_of(path: &str, source: Option<String>) -> BTreeSet<(String, u32)> {
    let uses = facts_of(path, source).map_or_else(Vec::new, |facts| facts.members.uses);
    uses.into_iter()
        .filter(|u| u.kind == MemberUseKind::Key)
        .map(|u| (u.name, u.line))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Edge, EdgeKind, Node};

    /// Files with one function `f` each (lines 2-4), and `(caller, callee)` calls by node
    /// id: `a.rs::f` for a function, `a.rs` for a file's top-level code.
    fn graph(files: &[&str], calls: &[(&str, &str)]) -> Graph {
        let mut g = Graph::new(Path::new("/repo"));
        let node = |id: String, kind, file: &str, line, end_line, parent| Node {
            name: id.rsplit("::").next().unwrap().into(),
            id,
            kind,
            file: file.into(),
            lang: None,
            line,
            end_line,
            signature: String::new(),
            doc: None,
            parent,
            community: None,
        };
        for file in files {
            let at = g.nodes.len();
            g.nodes
                .push(node(file.to_string(), SymKind::File, file, 1, 10, None));
            let name = format!("{file}::f");
            g.nodes
                .push(node(name, SymKind::Function, file, 2, 4, Some(at)));
        }
        let node_at = |id: &str| g.nodes.iter().position(|n| n.id == id).unwrap();
        let calls: Vec<(usize, usize)> = calls
            .iter()
            .map(|&(from, to)| (node_at(from), node_at(to)))
            .collect();
        for (from, to) in calls {
            g.edges.push(Edge {
                from,
                to,
                kind: EdgeKind::Calls,
                count: 1,
                confidence: Confidence::Exact,
                line: 3,
                lines: Vec::new(),
            });
        }
        g.build_indexes();
        g
    }

    /// The impact of changing line 3 (the function) of each of `changed`.
    fn impact(g: &Graph, changed: &[&str], path: Option<&str>) -> DiffImpact {
        let diff: BTreeMap<String, FileDiff> = changed
            .iter()
            .map(|f| {
                let fd = FileDiff {
                    ranges: vec![Range::Lines(3, 3)],
                    ..FileDiff::default()
                };
                (f.to_string(), fd)
            })
            .collect();
        let opts = Options {
            depth: 3,
            limit: 200,
            min: Confidence::Ambiguous,
            path,
        };
        let sources = Sources {
            old: &|_| None,
            new: &|_| None,
        };
        impact_of(g, &DiffSource::WorkingTree, &diff, &sources, &opts)
    }

    fn sample() -> Graph {
        graph(
            &[
                "a/x.rs",
                "a/z.rs",
                "b/w.rs",
                "b/y.rs",
                "tests/t.rs",
                "tests/u.rs",
                "tests/v.rs",
            ],
            &[
                ("a/z.rs::f", "a/x.rs::f"),
                ("b/y.rs::f", "a/x.rs::f"),
                ("tests/u.rs::f", "a/x.rs::f"),
                ("tests/t.rs::f", "b/y.rs::f"),
                // `v` calls the function and, from its top-level code, one of its callers.
                ("tests/v.rs::f", "a/x.rs::f"),
                ("tests/v.rs", "a/z.rs::f"),
            ],
        )
    }

    #[test]
    fn summary_puts_directories_and_tests_before_the_per_file_lists() {
        let g = sample();
        let v = impact(&g, &["a/x.rs", "b/w.rs"], None).summary(&g);
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "diff",
                "changed_files",
                "changed_symbols",
                "affected_symbols",
                "affected_files",
                "truncated",
                "note",
                "changed_by_directory",
                "test_files",
                "affected_by_directory",
                "communities",
                "by_file",
                "changed",
            ]
        );
        assert_eq!(
            v["changed_by_directory"],
            json!({ "a": "1 file, 1 symbol", "b": "1 file, 1 symbol" })
        );
        // `u` calls the changed function, `t` calls one of its callers, `v` both: it is
        // direct only.
        assert_eq!(
            v["test_files"],
            json!({ "direct": { "tests": "u.rs, v.rs" }, "indirect": { "tests": "t.rs" } })
        );
        assert_eq!(
            v["affected_by_directory"],
            json!({ "tests": "3 files, 3 symbols", "a":"1 file, 1 symbol", "b": "1 file, 1 symbol" })
        );
        // The full view keeps today's shape.
        let full = impact(&g, &["a/x.rs", "b/w.rs"], None).full(&g);
        assert!(full.get("changed_by_directory").is_none(), "{full:#}");
        assert_eq!(full["changed"]["a/x.rs"], json!(["f (function) L2-4"]));
    }

    #[test]
    fn a_changed_test_is_a_direct_test() {
        let g = sample();
        let v = impact(&g, &["tests/t.rs"], None).summary(&g);
        assert_eq!(
            v["test_files"],
            json!({ "direct": { "tests": "t.rs" }, "indirect": {} })
        );
    }

    #[test]
    fn path_limits_the_changed_and_the_affected_side() {
        let g = sample();
        let v = impact(&g, &["a/x.rs", "b/w.rs"], Some("./a/")).full(&g);
        assert_eq!(v["path"], "a");
        assert_eq!(v["changed_files"], 1);
        assert_eq!(v["changed"], json!({ "a/x.rs": ["f (function) L2-4"] }));
        assert!(v.get("warning").is_none(), "{v:#}");
        // Callers outside `a` are left out, the tests are not.
        let files: Vec<&str> = v["by_file"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(files, ["a/z.rs", "tests/t.rs", "tests/u.rs", "tests/v.rs"]);
        let summary = impact(&g, &["a/x.rs", "b/w.rs"], Some("a")).summary(&g);
        assert_eq!(
            summary["test_files"],
            json!({ "direct": { "tests": "u.rs, v.rs" }, "indirect": { "tests": "t.rs" } })
        );
        // The whole repository.
        let all = impact(&g, &["a/x.rs", "b/w.rs"], Some(".")).full(&g);
        assert!(all.get("path").is_none());
        assert_eq!(all["changed_files"], 2);
    }

    #[test]
    fn a_path_with_no_indexed_file_says_so() {
        let g = sample();
        for path in ["/repo/a", "a\\x.rs", "c"] {
            let v = impact(&g, &["a/x.rs"], Some(path)).full(&g);
            assert_eq!(v["changed_files"], 0);
            let warning = v["warning"].as_str().unwrap();
            assert!(warning.starts_with("no indexed file under "), "{warning}");
        }
        let v = impact(&g, &["a/x.rs"], Some("a/x.rs")).full(&g);
        assert!(v.get("warning").is_none(), "{v:#}");
    }

    #[test]
    fn within_matches_whole_directory_names() {
        assert!(within("a/b.rs", None));
        assert!(within("a/b.rs", Some("a")));
        assert!(within("a/b.rs", Some("./a/")));
        assert!(within("a/b.rs", Some(".")));
        assert!(within("a/b.rs", Some("a/b.rs")));
        assert!(within("a/c/b.rs", Some("a/c")));
        assert!(!within("ab/c.rs", Some("a")));
        assert!(!within("b/a.rs", Some("a")));
    }

    #[test]
    fn parses_hunks_new_deleted_and_renamed_files() {
        let text = "diff --git a/src/a.py b/src/a.py\n\
index 1..2 100644\n\
--- a/src/a.py\n\
+++ b/src/a.py\n\
@@ -3,0 +4,2 @@ def f():\n\
+x\n\
+++ looks like a header\n\
@@ -10 +12 @@\n\
-a\n\
+b\n\
@@ -20,3 +21,0 @@\n\
-p\n\
--- also not a header\n\
-r\n\
diff --git a/new.py b/new.py\n\
new file mode 100644\n\
--- /dev/null\n\
+++ b/new.py\n\
@@ -0,0 +1,3 @@\n\
+1\n\
+2\n\
+3\n\
diff --git a/old.py b/old.py\n\
deleted file mode 100644\n\
--- a/old.py\n\
+++ /dev/null\n\
@@ -1,2 +0,0 @@\n\
-a\n\
-b\n\
diff --git a/x.py b/y.py\n\
similarity index 90%\n\
rename from x.py\n\
rename to y.py\n\
--- a/x.py\n\
+++ b/y.py\n\
@@ -1 +1 @@\n\
-a\n\
+b\n\
diff --git a/m.py b/n.py\n\
similarity index 100%\n\
rename from m.py\n\
rename to n.py\n";
        let d = parse_diff(text);
        let a = &d["src/a.py"];
        assert_eq!(
            a.ranges,
            vec![Range::Lines(4, 5), Range::Lines(12, 12), Range::After(21)]
        );
        assert_eq!(a.old_ranges, vec![(10, 10), (20, 22)]);
        assert!(!a.added && !a.deleted);
        assert!(!d.contains_key("looks like a header") && !d.contains_key("also not a header"));
        assert_eq!(d["new.py"].ranges, vec![Range::Lines(1, 3)]);
        assert!(d["new.py"].added);
        assert!(d["old.py"].deleted && d["old.py"].ranges.is_empty());
        assert_eq!(d["old.py"].old_ranges, vec![(1, 2)]);
        assert_eq!(d["y.py"].renamed_from.as_deref(), Some("x.py"));
        assert_eq!(d["n.py"].renamed_from.as_deref(), Some("m.py"));
        assert!(!d.contains_key("x.py"));
    }
}
