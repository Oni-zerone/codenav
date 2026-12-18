//! `find_usages`: where a name is used as a member or key (field accesses, object, dict
//! and struct literal keys, destructuring, keyword arguments, string literals equal to it),
//! grouped by the innermost symbol around each use. Lexical: the files containing the name
//! are parsed when asked (`extract::member_uses`), with no type resolution, and each use
//! is attached to the graph's symbols by line.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use rayon::prelude::*;
use serde_json::{Value, json};

use crate::extract::{self, MemberUse, MemberUseKind};
use crate::graph::{EdgeKind, Graph, SymKind};
use crate::lang::Lang;

/// The languages searched, for the answers that find nothing.
const SEARCHED: &str = "JS/TS, Python and Rust files";

/// How to keep only the uses of one declaration, suggested while `of` is not given.
const NARROW: &str = ", or pass `of` to narrow";

/// How to get a shorter answer when it is cut to the token budget: fewer groups, or
/// only the uses of one declaration while `of` is not given.
pub fn shorter_hint(of_given: bool) -> &'static str {
    if of_given {
        "lower limit"
    } else {
        "lower limit, or pass `of` to narrow"
    }
}

/// The uses found in one file.
struct FileUses {
    file: usize,
    lang: Lang,
    uses: Vec<MemberUse>,
}

/// The uses of `name` as a member or key in the indexed files (only `files`, file nodes,
/// when given), in path order.
fn scan(g: &Graph, root: &Path, name: &str, files: Option<&HashSet<usize>>) -> Vec<FileUses> {
    let mut found: Vec<FileUses> = searchable_files(g, files)
        .par_iter()
        .filter_map(|&(file, lang)| {
            let uses = uses_in(root, &g.nodes[file].file, lang, name)?;
            Some(FileUses { file, lang, uses })
        })
        .collect();
    found.sort_by(|a, b| g.nodes[a.file].file.cmp(&g.nodes[b.file].file));
    found
}

/// Whether `name` is used as a member, key or string literal anywhere in the repository.
pub fn occurs(g: &Graph, root: &Path, name: &str) -> bool {
    searchable_files(g, None)
        .par_iter()
        .any(|&(f, lang)| uses_in(root, &g.nodes[f].file, lang, name).is_some())
}

/// For a tool that found no symbol: which of `names` are used as members, keys or strings,
/// pointing to `find_usages`; `None` if none is.
pub fn pointer(g: &Graph, root: &Path, names: &[&str]) -> Option<String> {
    let used: Vec<String> = names
        .iter()
        .filter(|n| !n.is_empty() && occurs(g, root, n))
        .map(|n| format!("\"{n}\""))
        .collect();
    let verb = if used.len() == 1 { "is" } else { "are" };
    (!used.is_empty()).then(|| {
        format!(
            "{} {verb} used as a member, key or string: see find_usages",
            used.join(", ")
        )
    })
}

/// File nodes (of `only`, if given) in a language with a member query, with the language.
fn searchable_files(g: &Graph, only: Option<&HashSet<usize>>) -> Vec<(usize, Lang)> {
    g.nodes
        .iter()
        .enumerate()
        .filter(|(i, n)| n.kind == SymKind::File && only.is_none_or(|o| o.contains(i)))
        .filter_map(|(i, n)| Some((i, n.lang.filter(|l| l.member_query_source().is_some())?)))
        .collect()
}

/// The uses of `name` in one file; `None` when there are none (or it cannot be read).
fn uses_in(root: &Path, path: &str, lang: Lang, name: &str) -> Option<Vec<MemberUse>> {
    let source = fs::read(root.join(path)).ok()?;
    // Most files do not contain the name at all: skip them before parsing.
    if !String::from_utf8_lossy(&source).contains(name) {
        return None;
    }
    let tree = extract::parse(path, lang, &source).ok()?;
    let uses = extract::member_uses(&tree, lang, &source, Some(name)).ok()?;
    (!uses.is_empty()).then_some(uses)
}

/// Symbols nested in `owner` (itself included); for a file, every symbol in it.
fn subtree(g: &Graph, owner: usize) -> HashSet<usize> {
    if g.nodes[owner].kind == SymKind::File {
        let file = &g.nodes[owner].file;
        return (0..g.nodes.len())
            .filter(|&i| g.nodes[i].file == *file)
            .collect();
    }
    (0..g.nodes.len())
        .filter(|&i| {
            let mut cur = Some(i);
            while let Some(n) = cur {
                if n == owner {
                    return true;
                }
                cur = g.nodes[n].parent;
            }
            false
        })
        .collect()
}

/// The files that may use the members of `owner`: its own and those of the nodes with an
/// edge (other than containment) to it or to a symbol nested in it.
fn files_referencing(g: &Graph, owner: &HashSet<usize>) -> HashSet<usize> {
    owner
        .iter()
        .flat_map(|&n| {
            let into = g.in_edges[n]
                .iter()
                .map(|&e| &g.edges[e])
                .filter(|e| e.kind != EdgeKind::Contains)
                .map(|e| e.from);
            std::iter::once(n).chain(into)
        })
        .filter_map(|n| g.file_of(n))
        .collect()
}

/// The innermost symbol of `syms` whose lines contain `line`.
fn innermost(g: &Graph, syms: &[usize], line: u32) -> Option<usize> {
    syms.iter()
        .copied()
        .filter(|&s| g.nodes[s].line <= line && line <= g.nodes[s].end_line)
        .max_by_key(|&s| (g.nodes[s].line, std::cmp::Reverse(g.nodes[s].end_line)))
}

/// What a use is, as shown.
fn label(kind: MemberUseKind, lang: Lang) -> &'static str {
    match (kind, lang) {
        (MemberUseKind::Declaration, _) => "declaration",
        (MemberUseKind::Key, Lang::Python) => "write (dict literal)",
        (MemberUseKind::Key, Lang::Rust) => "write (struct literal)",
        (MemberUseKind::Key, _) => "write (object literal)",
        (MemberUseKind::Pattern, _) => "read (destructuring)",
        (MemberUseKind::Argument, Lang::Python) => "keyword argument",
        (MemberUseKind::Argument, _) => "JSX attribute",
        (MemberUseKind::Write, _) => "write",
        (MemberUseKind::Call, _) => "call",
        (MemberUseKind::Read, _) => "read",
        (MemberUseKind::Text, _) => "string",
    }
}

/// The uses of one kind in one symbol (or in a file's top-level code).
struct Group {
    node: usize,
    kind: MemberUseKind,
    lang: Lang,
    lines: Vec<u32>,
}

/// The uses found, grouped by the innermost symbol around them and kind, in file and
/// line order.
fn group(g: &Graph, found: &[FileUses]) -> Vec<Group> {
    let files: HashSet<&str> = found
        .iter()
        .map(|f| g.nodes[f.file].file.as_str())
        .collect();
    let mut syms: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in g.nodes.iter().enumerate() {
        // A field is what is searched for: its uses and declaration are in the symbol around.
        let is_symbol = !matches!(n.kind, SymKind::File | SymKind::Field);
        if is_symbol && files.contains(n.file.as_str()) {
            syms.entry(n.file.as_str()).or_default().push(i);
        }
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<(usize, MemberUseKind), usize> = HashMap::new();
    for f in found {
        let file_syms = syms
            .get(g.nodes[f.file].file.as_str())
            .map_or(&[][..], Vec::as_slice);
        for u in &f.uses {
            let node = innermost(g, file_syms, u.line).unwrap_or(f.file);
            let k = *index.entry((node, u.kind)).or_insert_with(|| {
                groups.push(Group {
                    node,
                    kind: u.kind,
                    lang: f.lang,
                    lines: Vec::new(),
                });
                groups.len() - 1
            });
            if groups[k].lines.last() != Some(&u.line) {
                groups[k].lines.push(u.line);
            }
        }
    }
    groups
}

/// `find_usages`: where `name` is used as a member or key, grouped by symbol; with `of`,
/// only in the files that reference that node, and its declarations only inside it.
/// `usages` come before `declared_in`, so that a cut answer drops declarations first: a
/// name many types declare (`id`) would otherwise leave no room for its uses.
pub fn find_usages(g: &Graph, root: &Path, name: &str, of: Option<usize>, limit: usize) -> Value {
    let owner = of.map(|o| subtree(g, o));
    let files = owner.as_ref().map(|o| files_referencing(g, o));
    let groups = group(g, &scan(g, root, name, files.as_ref()));
    let (declared, used): (Vec<Group>, Vec<Group>) = groups
        .into_iter()
        .partition(|grp| grp.kind == MemberUseKind::Declaration);
    let declared: Vec<Group> = declared
        .into_iter()
        .filter(|d| owner.as_ref().is_none_or(|o| o.contains(&d.node)))
        .collect();

    let mut out = json!({ "name": name });
    if let Some(o) = of {
        out["of"] = json!(g.nodes[o].id);
    }
    if let Some(note) = note(g, name, of, declared.len(), used.len(), limit) {
        out["note"] = json!(note);
    }
    let usages: Vec<Value> = used
        .iter()
        .take(limit)
        .map(|u| {
            json!({ "in": g.nodes[u.node].id, "kind": label(u.kind, u.lang), "lines": lines_text(&u.lines) })
        })
        .collect();
    out["usages"] = json!(usages);
    if !declared.is_empty() {
        let declared: Vec<Value> = declared
            .iter()
            .take(limit)
            .map(|d| json!({ "in": g.nodes[d.node].id, "lines": lines_text(&d.lines) }))
            .collect();
        out["declared_in"] = json!(declared);
    }
    out
}

/// `3, 12`: a string, so that a usage fits on one line of the text answer.
fn lines_text(lines: &[u32]) -> String {
    let lines: Vec<String> = lines.iter().map(u32::to_string).collect();
    lines.join(", ")
}

/// What the answer leaves out or did not find, if anything.
fn note(
    g: &Graph,
    name: &str,
    of: Option<usize>,
    declared: usize,
    used: usize,
    limit: usize,
) -> Option<String> {
    let mut parts = Vec::new();
    let undeclared = declared == 0;
    if undeclared && used == 0 {
        parts.push(match of {
            Some(o) => format!(
                "\"{name}\" is not used as a member, key or string in {} or the files that reference it",
                g.nodes[o].id
            ),
            None => format!("\"{name}\" is not used as a member, key or string in {SEARCHED}"),
        });
    } else if let Some(o) = of.filter(|_| undeclared) {
        parts.push(format!(
            "\"{name}\" is not declared in {}: these are uses in the files that reference it",
            g.nodes[o].id
        ));
    }
    let shown: Vec<String> = [(used, "usage groups"), (declared, "declaring symbols")]
        .into_iter()
        .filter(|&(n, _)| n > limit)
        .map(|(n, what)| format!("{limit} of {n} {what}"))
        .collect();
    if !shown.is_empty() {
        let narrow = if of.is_some() { "" } else { NARROW };
        parts.push(format!(
            "showing {}: raise limit for more{narrow}",
            shown.join(" and ")
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}
