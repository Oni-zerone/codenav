//! `find_usages`: where a name is used as a member or key, grouped by the symbol around
//! each use.
//!
//! The uses of one field, when its owner is given, are the `reads` and `writes` edges to
//! it: no file is opened. Otherwise the answer is lexical: the files containing the name
//! are parsed (`extract::member_uses`), with no type resolution, each use (field accesses,
//! object, dict and struct literal keys, destructuring, keyword arguments, string literals
//! equal to the name) is attached to the graph's symbols by line, and the edges tell whose
//! field it is, when they do.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use rayon::prelude::*;
use serde_json::{Value, json};

use crate::extract::{self, MemberUse, MemberUseKind};
use crate::graph::{Confidence, Edge, EdgeKind, Graph, SymKind};
use crate::indexer::access_kind;
use crate::lang::Lang;
use crate::resolve;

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

/// Whether the members used in files of this language are known, to the graph and to the
/// scan.
fn has_members(lang: Lang) -> bool {
    lang.member_query_source().is_some()
}

/// File nodes (of `only`, if given) in a language with a member query, with the language.
fn searchable_files(g: &Graph, only: Option<&HashSet<usize>>) -> Vec<(usize, Lang)> {
    g.nodes
        .iter()
        .enumerate()
        .filter(|(i, n)| n.kind == SymKind::File && only.is_none_or(|o| o.contains(i)))
        .filter_map(|(i, n)| Some((i, n.lang.filter(|&l| has_members(l))?)))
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

/// The fields called `name` that `of` stands for: itself and those nested in it, in node
/// order.
fn fields_of(g: &Graph, of: usize, name: &str) -> Vec<usize> {
    let is_named = |&i: &usize| g.is_field(i) && g.nodes[i].name == name;
    let mut fields: Vec<usize> = subtree(g, of).into_iter().filter(is_named).collect();
    fields.sort_unstable();
    fields
}

/// The id of what the field `i` is declared in, also when that has no node (Python
/// constants, JS/TS `let`).
fn owner_id(g: &Graph, i: usize) -> &str {
    let n = &g.nodes[i];
    let end = n.id.rfind(&format!("::{}", n.name));
    &n.id[..end.unwrap_or(n.id.len())]
}

/// The owner of the field `i` as `of` accepts it: its name when that is enough, else its
/// id; the id of the field itself when the owner has no node.
fn owner_ref(g: &Graph, i: usize) -> String {
    let id = owner_id(g, i);
    let Some(&owner) = g.by_id.get(id) else {
        return g.nodes[i].id.clone();
    };
    let short = g.qualified_name(owner);
    if resolve::strict(g, &short).is_ok_and(|found| found == owner) {
        short
    } else {
        id.to_string()
    }
}

/// Whose field a use is, and how sure that is.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Link {
    /// Several when it is ambiguous (`owner_ref`).
    owners: Vec<String>,
    confidence: Confidence,
}

/// The `reads` and `writes` edges to some fields, by where the use is: file, line and kind
/// of edge.
struct Accesses<'g> {
    at: BTreeMap<(&'g str, u32, EdgeKind), Vec<&'g Edge>>,
    /// Field -> its owner.
    owners: HashMap<usize, String>,
}

impl<'g> Accesses<'g> {
    fn to(g: &'g Graph, fields: &[usize]) -> Self {
        let mut at: BTreeMap<_, Vec<&Edge>> = BTreeMap::new();
        let edges = fields.iter().flat_map(|&f| &g.in_edges[f]);
        for e in edges.map(|&e| &g.edges[e]) {
            if e.kind.is_field_access() {
                for &line in &e.lines {
                    let file = g.nodes[e.from].file.as_str();
                    at.entry((file, line, e.kind)).or_default().push(e);
                }
            }
        }
        let owners = fields.iter().map(|&f| (f, owner_ref(g, f))).collect();
        Accesses { at, owners }
    }

    /// Whose field the uses behind `edges`, those of one place, are: a link per sure owner,
    /// and one for all the ambiguous ones.
    fn links(&self, edges: &[&Edge]) -> Vec<Link> {
        let mut links: Vec<Link> = Vec::new();
        for e in edges {
            let owner = &self.owners[&e.to];
            let known = links.iter_mut().find(|l| {
                l.confidence == e.confidence && (e.is_ambiguous() || l.owners.contains(owner))
            });
            match known {
                Some(link) if link.owners.contains(owner) => {}
                Some(link) => link.owners.push(owner.clone()),
                None => links.push(Link {
                    owners: vec![owner.clone()],
                    confidence: e.confidence,
                }),
            }
        }
        links
    }

    /// The links of a use found by the scan in the symbol `node` of `file`. The edges start
    /// from the symbol around the byte of the use, `node` is the one around its line: when
    /// they differ, any edge of that line will do.
    fn links_of(&self, g: &Graph, file: usize, node: usize, u: &MemberUse) -> Vec<Link> {
        let file = &g.nodes[file];
        let edges = file
            .lang
            .and_then(|lang| access_kind(u.kind, lang))
            .and_then(|kind| self.at.get(&(file.file.as_str(), u.line, kind)));
        let Some(edges) = edges else {
            return Vec::new();
        };
        let own: Vec<&Edge> = edges.iter().copied().filter(|e| e.from == node).collect();
        self.links(if own.is_empty() { edges } else { &own })
    }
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

/// What a use is, when only its edge tells.
fn edge_label(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Writes => "write",
        _ => "read",
    }
}

/// The uses of one kind in one symbol (or in a file's top-level code), of the same owner.
struct Group {
    node: usize,
    kind: &'static str,
    /// `None`: no edge tells whose field it is.
    link: Option<Link>,
    lines: Vec<u32>,
}

/// Groups in the order of their first use.
#[derive(Default)]
struct Groups {
    list: Vec<Group>,
    index: HashMap<(usize, &'static str, Option<Link>), usize>,
}

impl Groups {
    /// Adds a use; those of a file come in line order.
    fn add(&mut self, node: usize, kind: &'static str, link: Option<Link>, line: u32) {
        let key = (node, kind, link.clone());
        let k = *self.index.entry(key).or_insert_with(|| {
            self.list.push(Group {
                node,
                kind,
                link,
                lines: Vec::new(),
            });
            self.list.len() - 1
        });
        let lines = &mut self.list[k].lines;
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
}

/// What an answer lists, and what it says about where that comes from.
struct Found {
    usages: Vec<Group>,
    declared: Vec<Group>,
    note: Option<String>,
}

/// The uses and declarations of `fields`, all called `name`, from the graph alone.
fn linked(g: &Graph, name: &str, fields: &[usize]) -> Found {
    let accesses = Accesses::to(g, fields);
    let owners: HashSet<&String> = accesses.owners.values().collect();
    let mut usages = Groups::default();
    for (&(_, line, kind), edges) in &accesses.at {
        let mut by_node: BTreeMap<usize, Vec<&Edge>> = BTreeMap::new();
        for e in edges {
            by_node.entry(e.from).or_default().push(e);
        }
        for (node, edges) in by_node {
            for mut link in accesses.links(&edges) {
                // The answer is about one owner: not repeated in each group.
                if owners.len() == 1 {
                    link.owners.clear();
                }
                usages.add(node, edge_label(kind), Some(link), line);
            }
        }
    }
    let mut declared = Groups::default();
    for &f in fields {
        let field = &g.nodes[f];
        declared.add(field.parent.unwrap_or(f), "declaration", None, field.line);
    }
    Found {
        usages: usages.list,
        declared: declared.list,
        note: Some(format!(
            "other uses of \"{name}\" may exist, not linked to this field: call without `of` to list them"
        )),
    }
}

/// The uses and declarations of `name` read from the files: with `of`, only those that
/// reference that node, and the declarations only inside it.
fn search(g: &Graph, root: &Path, name: &str, of: Option<usize>) -> Found {
    let owner = of.map(|o| subtree(g, o));
    let files = owner.as_ref().map(|o| files_referencing(g, o));
    let found = scan(g, root, name, files.as_ref());
    let (usages, mut declared) = group(g, name, &found);
    declared.retain(|d| owner.as_ref().is_none_or(|o| o.contains(&d.node)));
    let nothing = usages.is_empty() && declared.is_empty();
    Found {
        note: search_note(g, name, of, nothing),
        usages,
        declared,
    }
}

/// The uses found, grouped by the innermost symbol around them, kind and owner, in file
/// and line order; then the declarations.
fn group(g: &Graph, name: &str, found: &[FileUses]) -> (Vec<Group>, Vec<Group>) {
    let files: HashSet<&str> = found
        .iter()
        .map(|f| g.nodes[f.file].file.as_str())
        .collect();
    let mut syms: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut fields: Vec<usize> = Vec::new();
    for (i, n) in g.nodes.iter().enumerate() {
        match n.kind {
            SymKind::File => {}
            // What is searched for: its uses and declaration are in the symbol around.
            SymKind::Field => fields.extend((n.name == name).then_some(i)),
            _ if files.contains(n.file.as_str()) => {
                syms.entry(n.file.as_str()).or_default().push(i);
            }
            _ => {}
        }
    }
    let accesses = Accesses::to(g, &fields);
    let mut usages = Groups::default();
    let mut declared = Groups::default();
    for f in found {
        let file_syms = syms
            .get(g.nodes[f.file].file.as_str())
            .map_or(&[][..], Vec::as_slice);
        for u in &f.uses {
            let node = innermost(g, file_syms, u.line).unwrap_or(f.file);
            let kind = label(u.kind, f.lang);
            if u.kind == MemberUseKind::Declaration {
                declared.add(node, kind, None, u.line);
                continue;
            }
            let links = accesses.links_of(g, f.file, node, u);
            if links.is_empty() {
                usages.add(node, kind, None, u.line);
            }
            for link in links {
                usages.add(node, kind, Some(link), u.line);
            }
        }
    }
    (usages.list, declared.list)
}

/// `find_usages`: where `name` is used as a member or key, grouped by symbol. With `of`,
/// the uses the graph links to that field, or to the field called `name` of that node;
/// when there is none, those found in the files that reference it.
/// `usages` come before `declared_in`, so that a cut answer drops declarations first: a
/// name many types declare (`id`) would otherwise leave no room for its uses.
pub fn find_usages(g: &Graph, root: &Path, name: &str, of: Option<usize>, limit: usize) -> Value {
    let fields = of.map_or_else(Vec::new, |o| fields_of(g, o, name));
    let found = if fields.is_empty() {
        search(g, root, name, of)
    } else {
        linked(g, name, &fields)
    };

    let mut out = json!({ "name": name });
    if let Some(o) = of {
        out["of"] = json!(g.nodes[o].id);
    }
    let cut = limit_note(found.usages.len(), found.declared.len(), of, limit);
    let notes: Vec<String> = found.note.into_iter().chain(cut).collect();
    if !notes.is_empty() {
        out["note"] = json!(notes.join("; "));
    }
    let shown = |groups: &[Group], show: fn(&Graph, &Group) -> Value| -> Vec<Value> {
        groups.iter().take(limit).map(|u| show(g, u)).collect()
    };
    out["usages"] = json!(shown(&found.usages, usage));
    if !found.declared.is_empty() {
        out["declared_in"] = json!(shown(&found.declared, declaration));
    }
    out
}

fn usage(g: &Graph, u: &Group) -> Value {
    let mut v = json!({ "in": g.nodes[u.node].id, "kind": u.kind, "lines": lines_text(&u.lines) });
    if let Some(link) = &u.link {
        if !link.owners.is_empty() {
            v["of"] = json!(link.owners.join(", "));
        }
        if let Some(confidence) = link.confidence.label() {
            v["confidence"] = json!(confidence);
        }
    }
    v
}

fn declaration(g: &Graph, d: &Group) -> Value {
    json!({ "in": g.nodes[d.node].id, "lines": lines_text(&d.lines) })
}

/// `3, 12`: a string, so that a usage fits on one line of the text answer.
fn lines_text(lines: &[u32]) -> String {
    let lines: Vec<String> = lines.iter().map(u32::to_string).collect();
    lines.join(", ")
}

/// What the files searched could not tell, if anything.
fn search_note(g: &Graph, name: &str, of: Option<usize>, nothing: bool) -> Option<String> {
    let Some(of) = of.map(|o| &g.nodes[o]) else {
        return nothing
            .then(|| format!("\"{name}\" is not used as a member, key or string in {SEARCHED}"));
    };
    let id = &of.id;
    Some(match of.lang {
        Some(lang) if !has_members(lang) => format!(
            "the fields of {id} are not in the graph, and only {SEARCHED} are searched: use grep"
        ),
        _ if nothing => format!(
            "\"{name}\" is not used as a member, key or string in {id} or the files that reference it"
        ),
        _ => format!(
            "\"{name}\" is not a field of {id} in the graph: these are uses of the name in the files that reference it"
        ),
    })
}

/// What `limit` leaves out, if anything.
fn limit_note(used: usize, declared: usize, of: Option<usize>, limit: usize) -> Option<String> {
    let shown: Vec<String> = [(used, "usage groups"), (declared, "declaring symbols")]
        .into_iter()
        .filter(|&(n, _)| n > limit)
        .map(|(n, what)| format!("{limit} of {n} {what}"))
        .collect();
    let narrow = if of.is_some() { "" } else { NARROW };
    (!shown.is_empty()).then(|| {
        format!(
            "showing {}: raise limit for more{narrow}",
            shown.join(" and ")
        )
    })
}
