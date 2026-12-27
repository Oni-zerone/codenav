//! `find_usages`: where a name is used as a member or key, grouped by the symbol around
//! each use.
//!
//! The answer is lexical: the files containing the name are parsed
//! (`extract::member_uses`), with no type resolution, each use (field accesses, object,
//! dict and struct literal keys, destructuring, keyword arguments, string literals equal to
//! the name) is attached to the graph's symbols by line, and the `reads` and `writes` edges
//! tell whose field it is, when they do.
//!
//! When the owner of a field is given, its uses come from those edges alone, and the files
//! referencing it are searched for the uses with no edge at all, which may be its own.
//!
//! A function, class, type or constant may have the name too: its uses are its incoming
//! edges and the imports naming it (`uses_of`), listed apart.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::{fs, io};

use rayon::prelude::*;
use serde_json::{Value, json};

use crate::extract::{self, MemberUse, MemberUseKind};
use crate::graph::{Confidence, Edge, EdgeKind, Graph, SymKind};
use crate::import_uses::{self, ImportingFiles};
use crate::indexer::access_kind;
use crate::lang::Lang;
use crate::resolve;

/// The languages searched, for the answers that find nothing.
const SEARCHED: &str = "JS/TS, Python and Rust files";

/// How to keep only the uses of one declaration, suggested while `of` is not given.
const NARROW: &str = ", or pass `of` to narrow";

/// What `of` leaves unsearched (said of some files), and how to search it.
const NOT_SEARCHED: &str = "were not searched: call without `of` for the uses there";

/// Why a symbol with no uses in the graph may still have some.
pub(crate) const NOT_LINKED: &str = "the graph does not link every use (JS/TS and Swift functions passed as values, variables of a Python module, types in Rust macros): check with grep";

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

/// What a search in the files found.
struct Scan {
    /// In path order.
    found: Vec<FileUses>,
    /// How many files it could not read, of how many.
    unread: usize,
    files: usize,
}

/// The uses of `name` as a member or key in the indexed files (only `files`, file nodes,
/// when given).
fn scan(g: &Graph, root: &Path, name: &str, files: Option<&HashSet<usize>>) -> Scan {
    let files = searchable_files(g, files);
    let read: Vec<io::Result<FileUses>> = files
        .par_iter()
        .map(|&(file, lang)| {
            let uses = uses_in(root, &g.nodes[file].file, lang, name)?;
            Ok(FileUses { file, lang, uses })
        })
        .collect();
    let mut found: Vec<FileUses> = read.into_iter().flatten().collect();
    let unread = files.len() - found.len();
    found.retain(|f| !f.uses.is_empty());
    found.sort_by(|a, b| g.nodes[a.file].file.cmp(&g.nodes[b.file].file));
    Scan {
        found,
        unread,
        files: files.len(),
    }
}

/// Whether `name` is used as a member, key or string literal anywhere in the repository.
pub fn occurs(g: &Graph, root: &Path, name: &str) -> bool {
    searchable_files(g, None).par_iter().any(|&(f, lang)| {
        uses_in(root, &g.nodes[f].file, lang, name).is_ok_and(|uses| !uses.is_empty())
    })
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

/// The uses of `name` in one file, if it can be read.
fn uses_in(root: &Path, path: &str, lang: Lang, name: &str) -> io::Result<Vec<MemberUse>> {
    let source = fs::read(root.join(path))?;
    // Most files do not contain the name at all: skip them before parsing.
    if !String::from_utf8_lossy(&source).contains(name) {
        return Ok(Vec::new());
    }
    let uses = extract::parse(path, lang, &source)
        .and_then(|tree| extract::member_uses(&tree, lang, &source, Some(name)));
    Ok(uses.unwrap_or_default())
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

    /// The edges of a use found by the scan in the symbol `node` of a file. They start from
    /// the symbol around the byte of the use, `node` is the one around its line: when the
    /// two differ, any edge of that line will do.
    fn edges_of(&self, g: &Graph, f: &FileUses, node: usize, u: &MemberUse) -> Vec<&'g Edge> {
        let edges = access_kind(u.kind, f.lang)
            .and_then(|kind| self.at.get(&(g.nodes[f.file].file.as_str(), u.line, kind)));
        let Some(edges) = edges else {
            return Vec::new();
        };
        let own: Vec<&Edge> = edges.iter().copied().filter(|e| e.from == node).collect();
        if own.is_empty() { edges.clone() } else { own }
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
        EdgeKind::Calls => "call",
        EdgeKind::References => "reference",
        EdgeKind::Inherits => "inheritance",
        EdgeKind::Imports => "import",
        _ => "read",
    }
}

/// The uses of one kind in one symbol (or in a file's top-level code), of the same owner.
pub(crate) struct Group {
    pub node: usize,
    kind: &'static str,
    /// `None`: no edge tells whose field it is.
    link: Option<Link>,
    /// Empty when the edge has none (a reference attributed to a type declared elsewhere).
    pub lines: Vec<u32>,
    /// How many there are, several on a line included.
    pub count: u32,
}

impl Group {
    pub fn confidence(&self) -> Confidence {
        self.link
            .as_ref()
            .map_or(Confidence::Exact, |l| l.confidence)
    }

    /// Whether the uses are calls, whose lines are those the calls start at.
    pub fn is_call(&self) -> bool {
        self.kind == edge_label(EdgeKind::Calls)
    }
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
                count: 0,
            });
            self.list.len() - 1
        });
        self.list[k].count += 1;
        let lines = &mut self.list[k].lines;
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
}

/// The uses of the node `target` in file and line order: its incoming edges and, for a
/// symbol, the imports naming it. Fields included, but only the uses linked to them.
pub(crate) fn uses_of(g: &Graph, files: &ImportingFiles, target: usize) -> Vec<Group> {
    let link = |confidence| {
        Some(Link {
            owners: Vec::new(),
            confidence,
        })
    };
    let mut uses: Vec<Group> = g.in_edges[target]
        .iter()
        .map(|&e| &g.edges[e])
        .filter(|e| e.kind != EdgeKind::Contains)
        .map(|e| Group {
            node: e.from,
            kind: edge_label(e.kind),
            link: link(e.confidence),
            lines: e.lines.clone(),
            count: e.count,
        })
        .collect();
    let mut imports = import_uses::imports_of(g, files, target);
    imports.sort_by_key(|i| (i.file, i.line));
    let mut import_groups = Groups::default();
    for i in imports {
        let node = symbol_at(g, i.file, i.line);
        import_groups.add(node, "import", link(i.confidence), i.line);
    }
    uses.extend(import_groups.list);
    let place = |u: &Group| (&g.nodes[u.node].file, u.lines.first().copied(), u.node);
    uses.sort_by(|a, b| place(a).cmp(&place(b)));
    uses
}

/// The innermost symbol around a line of the file node `file`, or the file.
fn symbol_at(g: &Graph, file: usize, line: u32) -> usize {
    let mut at = file;
    loop {
        let inside: Vec<usize> = g.out_edges[at]
            .iter()
            .map(|&e| &g.edges[e])
            .filter(|e| e.kind == EdgeKind::Contains && !g.is_field(e.to))
            .map(|e| e.to)
            .filter(|&s| g.nodes[s].file == g.nodes[file].file)
            .collect();
        match innermost(g, &inside, line) {
            Some(symbol) => at = symbol,
            None => return at,
        }
    }
}

/// A symbol called as the name searched, with its uses.
struct Namesake {
    node: usize,
    uses: Vec<Group>,
}

/// The symbols called `name` that are not fields, only those in `of` when given.
fn namesakes(g: &Graph, root: &Path, name: &str, of: Option<usize>) -> Vec<Namesake> {
    let same_name = g.by_name.get(&name.to_lowercase());
    let mut symbols: Vec<usize> = same_name
        .into_iter()
        .flatten()
        .copied()
        .filter(|&i| {
            let n = &g.nodes[i];
            n.name == name && !matches!(n.kind, SymKind::File | SymKind::External | SymKind::Field)
        })
        .collect();
    if let Some(of) = of.filter(|_| !symbols.is_empty()) {
        let inside = subtree(g, of);
        symbols.retain(|i| inside.contains(i));
    }
    let files = ImportingFiles::new(root);
    symbols
        .into_iter()
        .map(|node| Namesake {
            node,
            uses: uses_of(g, &files, node),
        })
        // The graph links the users of a module to its file or its symbols, not to it: an
        // empty list would read as if nobody used it.
        .filter(|s| g.nodes[s.node].kind != SymKind::Module || !s.uses.is_empty())
        .collect()
}

/// The `symbols` section: `limit` symbols at most, and as many groups of uses in all.
fn namesakes_shown(g: &Graph, namesakes: &[Namesake], limit: usize) -> Vec<Value> {
    let mut left = limit;
    namesakes
        .iter()
        .take(limit)
        .map(|s| {
            let n = &g.nodes[s.node];
            let shown = s.uses.len().min(left);
            left -= shown;
            let uses: Vec<Value> = s.uses[..shown].iter().map(|u| usage(g, u)).collect();
            let mut v = json!({ "id": n.id, "kind": n.kind.as_str(), "uses": uses });
            if shown < s.uses.len() {
                v["more_uses"] = json!(s.uses.len() - shown);
            }
            v
        })
        .collect()
}

/// What an answer lists, and what it says about where that comes from.
struct Found {
    usages: Vec<Group>,
    declared: Vec<Group>,
    /// With `of`: the uses in the files that reference it with no known owner.
    unattributed: Vec<Group>,
    /// The symbols with the name, filled last.
    symbols: Vec<Namesake>,
    note: Option<String>,
}

/// The uses and declarations of `fields`, the ones of `of` called `name`, from the graph;
/// then, from the files, the uses that the graph does not link to any field.
fn linked(g: &Graph, root: &Path, name: &str, of: usize, fields: &[usize]) -> Found {
    let (usages, declared) = from_edges(g, fields);
    // What references the owner may use the field, whichever of its fields is asked for.
    let owner = if g.is_field(of) {
        g.field_owner(of)
    } else {
        of
    };
    let files = files_referencing(g, &subtree(g, owner));
    let scan = scan(g, root, name, Some(&files));
    let (mut unattributed, mut others) = (Groups::default(), Groups::default());
    for u in place(g, name, &scan.found).uses {
        if u.edges.is_empty() {
            unattributed.add(u.node, u.kind, None, u.line);
        } else if !u.edges.iter().any(|e| fields.contains(&e.to)) {
            others.add(u.node, u.kind, None, u.line);
        }
    }
    let others = others.list.iter().map(|u| u.lines.len()).sum();
    Found {
        usages,
        declared,
        note: Some(linked_note(
            &g.nodes[owner].id,
            !unattributed.list.is_empty(),
            others,
            &scan,
        )),
        unattributed: unattributed.list,
        symbols: Vec::new(),
    }
}

/// What the uses linked to a field of `owner` leave out, the files not searched first:
/// `unattributed` is whether some uses have no known owner, `others` how many belong to
/// other owners.
fn linked_note(owner: &str, unattributed: bool, others: usize, scan: &Scan) -> String {
    let mut notes = vec![format!(
        "files that do not reference {owner} {NOT_SEARCHED}"
    )];
    if scan.unread > 0 {
        notes.push(format!(
            "{} of the {} files that reference it could not be read: their unattributed uses are missing",
            scan.unread, scan.files
        ));
    }
    if unattributed {
        notes
            .push("`unattributed` uses have no known owner, some may be of this field".to_string());
    }
    if others > 0 {
        let uses = if others == 1 { "use" } else { "uses" };
        notes.push(format!("{others} {uses} of other owners left out"));
    }
    notes.join("; ")
}

/// How many uses of the name of `field` have no known owner, in the files that reference
/// its own (the `unattributed` ones of `find_usages`).
pub(crate) fn unattributed(g: &Graph, root: &Path, field: usize) -> usize {
    let found = linked(g, root, &g.nodes[field].name, field, &[field]);
    found.unattributed.iter().map(|u| u.lines.len()).sum()
}

/// The uses and declarations of `fields`, from the graph alone.
fn from_edges(g: &Graph, fields: &[usize]) -> (Vec<Group>, Vec<Group>) {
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
    (usages.list, declared.list)
}

/// The uses and declarations of `name` read from the files: with `of`, only those that
/// reference that node, and the declarations only inside it.
fn search(g: &Graph, root: &Path, name: &str, of: Option<usize>) -> Found {
    let owner = of.map(|o| subtree(g, o));
    let files = owner.as_ref().map(|o| files_referencing(g, o));
    let scan = scan(g, root, name, files.as_ref());
    let Placed {
        uses,
        mut declared,
        accesses,
    } = place(g, name, &scan.found);
    let mut usages = Groups::default();
    for u in uses {
        let links = accesses.links(&u.edges);
        if links.is_empty() {
            usages.add(u.node, u.kind, None, u.line);
        }
        for link in links {
            usages.add(u.node, u.kind, Some(link), u.line);
        }
    }
    let usages = usages.list;
    declared.retain(|d| owner.as_ref().is_none_or(|o| o.contains(&d.node)));
    let nothing = usages.is_empty() && declared.is_empty();
    Found {
        note: search_note(g, name, of, nothing),
        usages,
        declared,
        unattributed: Vec::new(),
        symbols: Vec::new(),
    }
}

/// A use found in a file.
struct PlacedUse<'g> {
    /// The innermost symbol around it, or the file.
    node: usize,
    kind: &'static str,
    line: u32,
    /// Those telling whose field it is.
    edges: Vec<&'g Edge>,
}

/// What a scan found, put in the graph.
struct Placed<'g> {
    /// In file and line order.
    uses: Vec<PlacedUse<'g>>,
    declared: Vec<Group>,
    /// Those to every field with the name searched.
    accesses: Accesses<'g>,
}

/// Puts the uses and declarations of `name` in the symbols around them.
fn place<'g>(g: &'g Graph, name: &str, found: &[FileUses]) -> Placed<'g> {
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
    let mut uses = Vec::new();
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
            uses.push(PlacedUse {
                node,
                kind,
                line: u.line,
                edges: accesses.edges_of(g, f, node, u),
            });
        }
    }
    Placed {
        uses,
        declared: declared.list,
        accesses,
    }
}

/// `find_usages`: where `name` is used as a member or key, grouped by symbol. With `of`,
/// the uses the graph links to that field, or to the field called `name` of that node,
/// and apart those that may be of it; when there is no such field, those found in the files
/// that reference the node. The symbols with that name, if any, are apart with their uses.
/// The sections go from the most to the least useful, as a cut answer drops the last ones
/// first: the declarations of a common name (`id`) would leave no room for its uses.
pub fn find_usages(g: &Graph, root: &Path, name: &str, of: Option<usize>, limit: usize) -> Value {
    let field = of
        .map(|o| (o, fields_of(g, o, name)))
        .filter(|(_, fields)| !fields.is_empty());
    let mut found = match field {
        Some((of, fields)) => linked(g, root, name, of, &fields),
        None => search(g, root, name, of),
    };
    found.symbols = namesakes(g, root, name, of);

    let mut out = json!({ "name": name });
    if let Some(o) = of {
        out["of"] = json!(g.nodes[o].id);
    }
    let cut = limit_note(&found, of, limit);
    let (used, unused): (Vec<&Namesake>, Vec<&Namesake>) =
        found.symbols.iter().partition(|s| !s.uses.is_empty());
    let what = match found.symbols[..] {
        [_] => "symbol",
        _ => "symbols",
    };
    // Neither the note about the members nor an empty list must read as if nothing used
    // the symbol.
    let elsewhere = (found.usages.is_empty() && !used.is_empty())
        .then(|| format!("the uses of the {what} called \"{name}\" are in `symbols`"));
    let not_linked = (!unused.is_empty()).then(|| {
        let which = match found.symbols.len() {
            1 => format!("the {what}"),
            n => format!("{} of the {n} {what}", unused.len()),
        };
        format!("no uses found of {which} called \"{name}\", but {NOT_LINKED}")
    });
    let notes: Vec<String> = [found.note, elsewhere, not_linked, cut]
        .into_iter()
        .flatten()
        .collect();
    if !notes.is_empty() {
        out["note"] = json!(notes.join("; "));
    }
    let shown = |groups: &[Group], show: fn(&Graph, &Group) -> Value| -> Vec<Value> {
        groups.iter().take(limit).map(|u| show(g, u)).collect()
    };
    out["usages"] = json!(shown(&found.usages, usage));
    if !found.symbols.is_empty() {
        out["symbols"] = json!(namesakes_shown(g, &found.symbols, limit));
    }
    if !found.declared.is_empty() {
        out["declared_in"] = json!(shown(&found.declared, declaration));
    }
    if !found.unattributed.is_empty() {
        out["unattributed"] = json!(shown(&found.unattributed, usage));
    }
    out
}

fn usage(g: &Graph, u: &Group) -> Value {
    let mut v = json!({ "in": g.nodes[u.node].id, "kind": u.kind });
    if !u.lines.is_empty() {
        v["lines"] = json!(lines_text(&u.lines));
    }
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
            "\"{name}\" is not used as a member, key or string in {id} or the files that reference it; the other files {NOT_SEARCHED}"
        ),
        _ => format!(
            "\"{name}\" is not a field of {id} in the graph: these are uses of the name in the files that reference it; the other files {NOT_SEARCHED}"
        ),
    })
}

/// What `limit` leaves out, if anything.
fn limit_note(found: &Found, of: Option<usize>, limit: usize) -> Option<String> {
    let symbol_uses = found.symbols.iter().map(|s| s.uses.len()).sum();
    let sections = [
        (found.usages.len(), "usage groups"),
        (found.symbols.len(), "symbols"),
        (symbol_uses, "groups of symbol uses"),
        (found.declared.len(), "declaring symbols"),
        (found.unattributed.len(), "unattributed groups"),
    ];
    let shown: Vec<String> = sections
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
