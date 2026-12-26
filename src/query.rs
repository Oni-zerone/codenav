//! Read-only graph analyses used by the MCP tools and the CLI. Every function returns a
//! JSON value meant to be read by an LLM: compact, with stable ids it can pass back.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::{fs, io};

use serde_json::{Value, json};

use crate::communities;
use crate::graph::{Confidence, EdgeKind, Graph, SymKind};
use crate::lang::Lang;
use crate::output::{ALL_TESTS, NOTICE_RESERVE, listed_name};

const MAX_CODE_LINES: usize = 150;
const MAX_LINE_BYTES: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Out,
    In,
    Both,
}

impl Direction {
    pub fn parse(s: &str) -> Option<Direction> {
        Some(match s {
            "out" | "outgoing" => Direction::Out,
            "in" | "incoming" => Direction::In,
            "both" | "any" => Direction::Both,
            _ => return None,
        })
    }
}

pub fn summary(g: &Graph, i: usize) -> Value {
    // The id already carries the file and the name.
    let n = &g.nodes[i];
    let mut v = json!({ "id": n.id, "kind": n.kind.as_str() });
    if !n.file.is_empty() {
        v["lines"] = json!(format!("{}-{}", n.line, n.end_line));
    }
    if !n.signature.is_empty() {
        v["signature"] = json!(n.signature);
    }
    v
}

/// How a search result matched the query, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    /// The name is the query, or the query is the node's full or qualified id or path
    /// (`Graph::load`, `src/query.rs`).
    Exact,
    /// The name starts with it.
    Prefix,
    /// Part of the name.
    Fragment,
    /// Only the qualified id or the file path contains it.
    Id,
    /// Only the doc comment mentions it.
    Doc,
}

impl Match {
    fn as_str(self) -> &'static str {
        match self {
            Match::Exact => "exact",
            Match::Prefix => "prefix",
            Match::Fragment => "fragment",
            Match::Id => "id",
            Match::Doc => "doc",
        }
    }
}

pub fn search(
    g: &Graph,
    query: &str,
    kinds: &[SymKind],
    path_filter: Option<&str>,
    limit: usize,
) -> Value {
    let q = query.trim().to_lowercase();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let qualified_suffix = format!("::{q}");
    let mut scored: Vec<(i64, usize, Option<Match>)> = Vec::new();
    for (i, n) in g.nodes.iter().enumerate() {
        if !kinds.is_empty() && !kinds.contains(&n.kind) {
            continue;
        }
        if let Some(p) = path_filter
            && !n.file.contains(p)
        {
            continue;
        }
        let name = n.name.to_lowercase();
        let id = n.id.to_lowercase();
        let (score, how) = if terms.is_empty() {
            (1, None)
        } else if name == q || id == q || id.ends_with(&qualified_suffix) {
            (100, Some(Match::Exact))
        } else if name.starts_with(&q) {
            (60, Some(Match::Prefix))
        } else if name.contains(&q) {
            (40, Some(Match::Fragment))
        } else if id.contains(&q) {
            (25, Some(Match::Id))
        } else if terms.len() > 1 && terms.iter().all(|t| id.contains(t)) {
            (15, Some(Match::Id))
        } else if n.doc.as_ref().is_some_and(|d| {
            let d = d.to_lowercase();
            terms.iter().all(|t| d.contains(t))
        }) {
            (10, Some(Match::Doc))
        } else {
            continue;
        };
        // Prefer well-connected symbols over files and externals on ties; fields come last.
        let mut score = score * 1000 + (g.degree(i).min(999) as i64);
        match n.kind {
            SymKind::File | SymKind::External => score -= 500,
            SymKind::Field => score -= 2000,
            _ => {}
        }
        scored.push((score, i, how));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = scored.len();
    // Many types declare a `name` or an `id`: unless fields are asked for, they leave half
    // of the results to the other matches.
    let mut fields_left = if kinds.contains(&SymKind::Field) {
        limit
    } else {
        let others = scored.iter().filter(|s| !g.is_field(s.1)).count();
        limit - others.min(limit / 2)
    };
    let results: Vec<Value> = scored
        .iter()
        .filter(|s| {
            let shown = !g.is_field(s.1) || fields_left > 0;
            fields_left -= usize::from(shown && g.is_field(s.1));
            shown
        })
        .take(limit)
        .map(|&(_, i, how)| {
            let mut v = summary(g, i);
            if let Some(how) = how {
                v["match"] = json!(how.as_str());
            }
            v
        })
        .collect();
    let mut out = json!({ "total_matches": total });
    // A bare name with no symbol of that name: say what the results are instead (and
    // whether such a symbol exists but the filters left it out).
    let bare_name = terms.len() == 1 && !q.contains(['/', ':', '.']);
    let best = scored.iter().filter_map(|s| s.2).min();
    if bare_name && best != Some(Match::Exact) {
        let filtered = (!kinds.is_empty() || path_filter.is_some())
            && g.by_name.get(&q).is_some_and(|v| !v.is_empty());
        let named = if filtered {
            format!(
                "no symbol named \"{}\" matches the kinds/path filters",
                query.trim()
            )
        } else {
            format!("no symbol named \"{}\"", query.trim())
        };
        let shown = match best {
            None => "no matches",
            Some(Match::Doc) => "showing doc/text matches",
            Some(Match::Id) => "showing id/path matches",
            Some(_) => "showing partial name matches",
        };
        out["note"] = json!(format!("{named}; {shown}"));
    }
    out["results"] = json!(results);
    out
}

pub fn symbol_details(g: &Graph, root: &Path, i: usize, include_code: bool) -> Value {
    let n = &g.nodes[i];
    let mut v = summary(g, i);
    if let Some(doc) = &n.doc {
        v["doc"] = json!(doc);
    }
    if let Some(p) = n.parent {
        v["parent"] = json!(g.nodes[p].id);
    }
    if let Some(c) = n.community {
        v["community"] = community_ref(g, c);
    }

    let mut outgoing: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let mut incoming: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for &e in &g.out_edges[i] {
        let e = &g.edges[e];
        if e.kind == EdgeKind::Contains && g.is_field(e.to) {
            continue; // reported as `fields`
        }
        outgoing
            .entry(e.kind.as_str())
            .or_default()
            .push(edge_ref(g, e.to, e));
    }
    add_field_names(&mut v, g, i);
    for &e in &g.in_edges[i] {
        let e = &g.edges[e];
        if e.kind == EdgeKind::Contains {
            continue; // already reported as `parent`
        }
        incoming
            .entry(e.kind.inverse_str())
            .or_default()
            .push(edge_ref(g, e.from, e));
    }
    v["outgoing"] = cap_lists(outgoing, 40);
    v["incoming"] = cap_lists(incoming, 40);

    if include_code
        && !n.file.is_empty()
        && let Some(code) = read_lines(root, &n.file, n.line, n.end_line)
    {
        v["code"] = json!(code);
    }
    v
}

/// Fields listed by name in one `fields` line, and the length of that line: past either,
/// the rest is counted.
const FIELDS_SHOWN: usize = 12;
const FIELDS_WIDTH: usize = 160;

/// The fields of `i` in source order, then those nested in them.
fn fields_of(g: &Graph, i: usize) -> Vec<usize> {
    let mut fields = Vec::new();
    let mut owner = Some(i);
    let mut visited = 0;
    while let Some(o) = owner {
        fields.extend(
            g.out_edges[o]
                .iter()
                .map(|&e| &g.edges[e])
                .filter(|e| e.kind == EdgeKind::Contains && g.is_field(e.to))
                .map(|e| e.to),
        );
        owner = fields.get(visited).copied();
        visited += 1;
    }
    fields
}

/// The name of `field` relative to the node `i` it is somewhere under: its id is
/// `<id of i>::<name>`, plus the `#2` of a name declared twice (in a union of types).
pub fn field_name(g: &Graph, i: usize, field: usize) -> String {
    let mut names = Vec::new();
    let mut at = field;
    while at != i {
        names.push(g.nodes[at].name.as_str());
        match g.nodes[at].parent {
            Some(parent) => at = parent,
            None => break,
        }
    }
    if g.nodes[i].kind == SymKind::File {
        // The constant holding the key has no node: only the id names it.
        let in_file = g.nodes[field].id.strip_prefix(g.nodes[i].id.as_str());
        names.extend(in_file.and_then(|rest| rest.split("::").nth(1)));
    }
    names.reverse();
    names.join("::")
}

/// Adds the names of the fields of `i`, if any, short enough for one line:
/// `fields: [name, still, …(+5)]`.
fn add_field_names(v: &mut Value, g: &Graph, i: usize) {
    let mut names: Vec<String> = Vec::new();
    for name in fields_of(g, i).into_iter().map(|f| field_name(g, i, f)) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return;
    }
    let mut width = 0;
    let shown = names
        .iter()
        .take(FIELDS_SHOWN)
        .take_while(|name| {
            width += listed_name(name).len() + 2;
            width <= FIELDS_WIDTH
        })
        .count();
    if shown < names.len() {
        let rest = format!("…(+{})", names.len() - shown);
        names.truncate(shown);
        names.push(rest);
    }
    v["fields"] = json!(names);
}

/// Adds every field of `i`, if any, with its whole signature.
fn add_field_signatures(v: &mut Value, g: &Graph, i: usize) {
    let fields: Vec<Value> = fields_of(g, i)
        .into_iter()
        .map(|f| json!({ "name": field_name(g, i, f), "signature": g.nodes[f].signature }))
        .collect();
    if !fields.is_empty() {
        v["fields"] = json!(fields);
    }
}

/// One end of an edge: the bare id, or an object when there is more to say (calls always
/// carry their call sites, other edges their lines when repeated or not exact).
fn edge_ref(g: &Graph, other: usize, e: &crate::graph::Edge) -> Value {
    let detailed = e.kind == EdgeKind::Calls || e.count > 1 || !e.confidence.is_exact();
    if !detailed {
        return json!(g.nodes[other].id);
    }
    let mut o = json!({ "id": g.nodes[other].id });
    if e.count > 1 {
        o["count"] = json!(e.count);
    }
    if let Some(l) = e.confidence.label() {
        o["confidence"] = json!(l);
    }
    e.add_sites(&mut o);
    o
}

fn cap_lists(map: BTreeMap<&str, Vec<Value>>, max: usize) -> Value {
    let mut out = serde_json::Map::new();
    for (k, mut list) in map {
        let total = list.len();
        if total > max {
            list.truncate(max);
            list.push(json!(format!("… and {} more", total - max)));
        }
        out.insert(k.to_string(), json!(list));
    }
    Value::Object(out)
}

/// Minified or generated code can have huge lines: keep the start and say how much is cut.
fn clip_line(line: &str) -> std::borrow::Cow<'_, str> {
    if line.len() <= MAX_LINE_BYTES {
        return line.into();
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} …[+{} bytes]", &line[..end], line.len() - end).into()
}

/// The text of a file of the repository; an error when its path leads out of `root`.
pub(crate) fn read_source(root: &Path, file: &str) -> io::Result<String> {
    let path = root.join(file).canonicalize()?;
    if !path.starts_with(root.canonicalize()?) {
        return Err(io::Error::other("path outside repository"));
    }
    Ok(String::from_utf8_lossy(&fs::read(path)?).into_owned())
}

pub fn read_lines(root: &Path, file: &str, start: u32, end: u32) -> Option<String> {
    let text = fs::read_to_string(root.join(file)).ok()?;
    let start = start.max(1) as usize;
    let end = (end as usize).max(start);
    let mut out = String::new();
    for (shown, (n, line)) in text
        .lines()
        .enumerate()
        .skip(start - 1)
        .take(end - start + 1)
        .enumerate()
    {
        if shown == MAX_CODE_LINES {
            out.push_str(&format!("… ({} more lines)\n", end - n));
            break;
        }
        out.push_str(&format!("{:>5} | {}\n", n + 1, clip_line(line)));
    }
    Some(out)
}

/// One traversal step: (neighbor, edge index, edge followed forward?).
pub type Step = (usize, usize, bool);

fn edge_allowed(kinds: &[EdgeKind], k: EdgeKind) -> bool {
    kinds.is_empty() || kinds.contains(&k)
}

/// Which edges a traversal may follow.
#[derive(Debug, Clone, Copy)]
pub struct EdgeFilter<'a> {
    /// Allowed kinds (empty: all).
    pub kinds: &'a [EdgeKind],
    /// Least confidence followed.
    pub min: Confidence,
}

impl EdgeFilter<'_> {
    pub fn allows(&self, e: &crate::graph::Edge) -> bool {
        edge_allowed(self.kinds, e.kind) && e.confidence >= self.min
    }
}

/// Steps from `i` along edges allowed by `filter` in the given direction:
/// (neighbor, edge, outgoing?).
pub fn steps<'a>(
    g: &'a Graph,
    i: usize,
    dir: Direction,
    filter: EdgeFilter<'a>,
) -> impl Iterator<Item = Step> + 'a {
    let out = matches!(dir, Direction::Out | Direction::Both)
        .then(|| {
            g.out_edges[i]
                .iter()
                .map(move |&e| (g.edges[e].to, e, true))
        })
        .into_iter()
        .flatten();
    let inc = matches!(dir, Direction::In | Direction::Both)
        .then(|| {
            g.in_edges[i]
                .iter()
                .map(move |&e| (g.edges[e].from, e, false))
        })
        .into_iter()
        .flatten();
    out.chain(inc)
        .filter(move |&(_, e, _)| filter.allows(&g.edges[e]))
}

pub fn neighbors(
    g: &Graph,
    start: usize,
    dir: Direction,
    filter: EdgeFilter,
    depth: u32,
    limit: usize,
) -> Value {
    let mut seen = HashSet::from([start]);
    let mut queue = VecDeque::from([(start, 0u32)]);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut truncated = false;
    while let Some((cur, d)) = queue.pop_front() {
        if d >= depth {
            continue;
        }
        // Fields last: they are what the limit cuts first.
        let mut steps: Vec<Step> = steps(g, cur, dir, filter).collect();
        steps.sort_by_key(|s| g.is_field(s.0));
        for (next, e, _) in steps {
            let edge = &g.edges[e];
            if edges.len() >= limit * 2 {
                truncated = true;
                break;
            }
            let mut ev = json!({
                "from": g.nodes[edge.from].id,
                "kind": edge.kind.as_str(),
                "to": g.nodes[edge.to].id,
            });
            if edge.count > 1 {
                ev["count"] = json!(edge.count);
            }
            if let Some(l) = edge.confidence.label() {
                ev["confidence"] = json!(l);
            }
            edge.add_sites(&mut ev);
            edges.push(ev);
            if seen.insert(next) {
                if nodes.len() >= limit {
                    truncated = true;
                    continue;
                }
                let mut s = summary(g, next);
                s["depth"] = json!(d + 1);
                nodes.push(s);
                queue.push_back((next, d + 1));
            }
        }
    }
    json!({
        "start": summary(g, start),
        "nodes": nodes,
        "edges": edges,
        "truncated": truncated,
    })
}

/// The shortest paths between two nodes: their length, and up to `max_paths` of them.
/// `None` if there is none within `max_depth`. `through`: the nodes a path may go through
/// on its way.
#[allow(clippy::too_many_arguments)]
fn shortest_paths(
    g: &Graph,
    from: usize,
    to: usize,
    filter: EdgeFilter,
    dir: Direction,
    max_depth: u32,
    max_paths: usize,
    through: impl Fn(usize) -> bool,
) -> Option<(u32, Vec<Vec<Step>>)> {
    let mut dist: HashMap<usize, u32> = HashMap::from([(from, 0)]);
    let mut preds: HashMap<usize, Vec<Step>> = HashMap::new();
    let mut queue = VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        let d = dist[&cur];
        if cur == to || d >= max_depth {
            continue;
        }
        for (next, e, fwd) in steps(g, cur, dir, filter) {
            if next != to && !through(next) {
                continue;
            }
            match dist.get(&next) {
                None => {
                    dist.insert(next, d + 1);
                    preds.entry(next).or_default().push((cur, e, fwd));
                    queue.push_back(next);
                }
                Some(&nd) if nd == d + 1 => preds.entry(next).or_default().push((cur, e, fwd)),
                _ => {}
            }
        }
    }
    let length = *dist.get(&to)?;

    // Enumerate shortest paths backwards from `to`.
    let mut paths: Vec<Vec<Step>> = Vec::new();
    let mut stack: Vec<(usize, Vec<Step>)> = vec![(to, Vec::new())];
    while let Some((cur, acc)) = stack.pop() {
        if paths.len() >= max_paths {
            break;
        }
        if cur == from {
            let mut p = acc.clone();
            p.reverse();
            paths.push(p);
            continue;
        }
        for &(prev, e, fwd) in preds.get(&cur).into_iter().flatten() {
            let mut next = acc.clone();
            next.push((prev, e, fwd));
            stack.push((prev, next));
        }
    }
    Some((length, paths))
}

/// Up to `max_paths` shortest paths between two nodes, those through a field last: what two
/// nodes share a field for is often a guess, and must not hide how they depend on each
/// other.
pub fn find_paths(
    g: &Graph,
    from: usize,
    to: usize,
    filter: EdgeFilter,
    directed: bool,
    max_depth: u32,
    max_paths: usize,
) -> Value {
    let dir = if directed {
        Direction::Out
    } else {
        Direction::Both
    };
    let Some((length, with_fields)) =
        shortest_paths(g, from, to, filter, dir, max_depth, max_paths, |_| true)
    else {
        return json!({
            "found": false,
            "message": format!("no path within {max_depth} hops; try directed=false, more edge kinds or a larger max_depth"),
        });
    };
    let no_field = |n: usize| !g.is_field(n);
    let mut paths = shortest_paths(g, from, to, filter, dir, length, max_paths, no_field)
        .map_or_else(Vec::new, |(_, paths)| paths);
    for path in with_fields {
        if paths.len() < max_paths && !paths.contains(&path) {
            paths.push(path);
        }
    }

    let rendered: Vec<Value> = paths
        .iter()
        .map(|p| {
            let mut text = g.nodes[from].id.clone();
            for &(_, e, fwd) in p {
                let edge = &g.edges[e];
                let kind = match edge.confidence.label() {
                    Some(l) => format!("{} ({l})", edge.kind.as_str()),
                    None => edge.kind.as_str().to_string(),
                };
                let (arrow, other) = if fwd {
                    (format!(" --{kind}--> "), edge.to)
                } else {
                    (format!(" <--{kind}-- "), edge.from)
                };
                text.push_str(&arrow);
                text.push_str(&g.nodes[other].id);
            }
            json!(text)
        })
        .collect();
    json!({ "found": true, "length": length, "paths": rendered })
}

/// How much `file_outline` shows of each symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// Name, kind and lines.
    Names,
    /// Also the signature, without the body a one-line definition carries, and the names
    /// of the fields.
    Signatures,
    /// Also the whole signature, the doc comment and the signatures of the fields.
    Full,
}

impl Detail {
    pub fn parse(s: &str) -> Option<Detail> {
        Some(match s {
            "names" => Detail::Names,
            "signatures" => Detail::Signatures,
            "full" => Detail::Full,
            _ => return None,
        })
    }
}

/// Signatures in an outline are clipped to this many bytes (`Detail::Signatures`).
const OUTLINE_SIGNATURE_MAX: usize = 100;

/// Nesting levels of members shown under a symbol.
const OUTLINE_DEPTH: u32 = 4;

/// How many files an outline lists as interacting most with its file.
const RELATED_FILES: usize = 25;

/// The outline of `file`, `file_bytes` long on disk (`None` if unknown), at `detail`
/// (`None`: the default, signatures).
///
/// An outline larger than the file costs more than reading it: a `note` says so. With an
/// explicit `detail` the outline is returned anyway; with the default one the answer is
/// only what fits within the file's size: the header, the note and, if they fit, the
/// importers (which `read_code` cannot tell) and the names of the symbols.
pub fn file_outline(
    g: &Graph,
    file: usize,
    detail: Option<Detail>,
    file_bytes: Option<usize>,
) -> Value {
    let outline = |note: Option<&str>, detail: Detail| {
        let mut v = outline_header(g, file);
        if let Some(note) = note {
            v["note"] = json!(note);
        }
        add_outline(&mut v, g, file, detail);
        v
    };
    let v = outline(None, detail.unwrap_or(Detail::Signatures));
    let Some(bytes) = file_bytes.filter(|&b| rendered_len(&v) > b) else {
        return v;
    };
    let note = format!(
        "file is {} lines: read_code is cheaper",
        g.nodes[file].end_line
    );
    match detail {
        Some(detail) => outline(Some(&note), detail),
        None => short_outline(g, file, &note, bytes),
    }
}

/// The outline of a file larger than its `bytes`: the header, the `note` and, if they fit
/// within `bytes`, its importers and the names of its symbols. When only one of the two
/// fits, the importers: the names are in the file `read_code` shows, the importers are not.
fn short_outline(g: &Graph, file: usize, note: &str, bytes: usize) -> Value {
    let symbols = outline_symbols(g, file, file, Detail::Names, 0);
    let imported_by = importers(g, file);
    let short = |with_names: bool, with_importers: bool| {
        let mut v = outline_header(g, file);
        v["note"] = json!(format!("{note}; detail=signatures shows the whole outline"));
        if with_names {
            add_symbols(&mut v, g, file, symbols.clone());
        }
        if with_importers {
            v["imported_by"] = json!(imported_by);
        }
        v
    };
    let (names, importers) = (!symbols.is_empty(), !imported_by.is_empty());
    [(names, importers), (false, importers), (names, false)]
        .into_iter()
        .filter(|&(n, i)| n || i)
        .map(|(n, i)| short(n, i))
        .find(|v| rendered_len(v) <= bytes)
        .unwrap_or_else(|| short(false, false))
}

/// The `outline` of `file` (from `file_outline`, asked with `detail`) for a text too long
/// for its budget of `budget` bytes, and what it leaves out: the importers come first,
/// which reading the file does not tell, and the symbols, which it does, are where the cut
/// falls. With the default detail the symbols are only named; a detail asked for is kept.
pub(crate) fn outline_over_budget(
    g: &Graph,
    file: usize,
    detail: Option<Detail>,
    outline: &Value,
    budget: usize,
) -> (Value, Vec<&'static str>) {
    let mut rest = outline.as_object().cloned().unwrap_or_default();
    let mut left_out = Vec::new();
    let mut out = serde_json::Map::new();
    for key in ["file", "lines", "language", "note"] {
        out.extend(rest.shift_remove(key).map(|v| (key.to_string(), v)));
    }
    if let Some(list) = rest.shift_remove("imported_by") {
        let files: BTreeSet<&str> = importers(g, file).into_iter().collect();
        let names = json!({ "imported_by": list });
        let counts = json!({
            "imported_by_count": files.len(),
            "imported_by_directory": directories(&files, None),
        });
        // The names in at most a third of the room, or the symbols would have none.
        let room = budget.saturating_sub(NOTICE_RESERVE);
        let few = rendered_len(&names) <= (room / 3).max(rendered_len(&counts));
        if !few {
            left_out.push("importer names");
        }
        let importers = if few { names } else { counts };
        out.extend(importers.as_object().cloned().unwrap_or_default());
    }
    if detail.is_none()
        && let Some(symbols) = rest.get_mut("symbols")
    {
        let names = json!(outline_symbols(g, file, file, Detail::Names, 0));
        let detailed = std::mem::replace(symbols, names) != rest["symbols"];
        if rest.shift_remove("fields").is_some() || detailed {
            left_out.push("symbol details");
        }
    }
    out.extend(rest);
    (Value::Object(out), left_out)
}

/// The files that import `file`, sorted.
fn importers(g: &Graph, file: usize) -> Vec<&str> {
    let mut imported_by: Vec<&str> = g.in_edges[file]
        .iter()
        .map(|&e| &g.edges[e])
        .filter(|e| e.kind == EdgeKind::Imports)
        .map(|e| g.nodes[e.from].id.as_str())
        .collect();
    imported_by.sort();
    imported_by
}

/// Adds to `v` the symbols defined in `file` (nested), its imports, importers and the
/// files it interacts with most. Symbols are named relative to the file: the id of `name`
/// is `<file>::<name>`, as the `symbol_ids` field says.
fn add_outline(v: &mut Value, g: &Graph, file: usize, detail: Detail) {
    add_symbols(v, g, file, outline_symbols(g, file, file, detail, 0));
    // The keys of constants without a node: `SHEETS::bench`.
    add_fields(v, g, file, detail);
    let imports: Vec<&str> = g.out_edges[file]
        .iter()
        .map(|&e| &g.edges[e])
        .filter(|e| e.kind == EdgeKind::Imports)
        .map(|e| g.nodes[e.to].id.as_str())
        .collect();
    let imported_by = importers(g, file);
    let related = related_files(g, file, detail, |f| {
        imports.contains(&f) || imported_by.contains(&f)
    });
    v["imports"] = json!(imports);
    v["imported_by"] = json!(imported_by);
    v["related_files"] = json!(related);
}

/// The files whose symbols interact most with those of `file` (calls, inheritance,
/// types), with the count each way. By default those `listed` already (imports and
/// importers) are left out.
fn related_files(
    g: &Graph,
    file: usize,
    detail: Detail,
    listed: impl Fn(&str) -> bool,
) -> Vec<Value> {
    let mut related: HashMap<&str, (u32, u32)> = HashMap::new();
    for (i, n) in g.nodes.iter().enumerate() {
        if n.file != g.nodes[file].file || n.kind == SymKind::File {
            continue;
        }
        for &e in &g.out_edges[i] {
            let e = &g.edges[e];
            let other = &g.nodes[e.to].file;
            if communities::links_symbols(e) && !other.is_empty() && other != &n.file {
                related.entry(other).or_default().0 += e.count;
            }
        }
        for &e in &g.in_edges[i] {
            let e = &g.edges[e];
            let other = &g.nodes[e.from].file;
            if communities::links_symbols(e) && !other.is_empty() && other != &n.file {
                related.entry(other).or_default().1 += e.count;
            }
        }
    }
    let mut related: Vec<(&str, (u32, u32))> = related.into_iter().collect();
    related.sort_by_key(|(f, (o, i))| (std::cmp::Reverse(o + i), *f));
    related
        .iter()
        .filter(|(f, _)| detail == Detail::Full || !listed(f))
        .take(RELATED_FILES)
        .map(|(f, (o, i))| json!({ "file": f, "uses": o, "used_by": i }))
        .collect()
}

fn outline_header(g: &Graph, file: usize) -> Value {
    let f = &g.nodes[file];
    json!({ "file": f.id, "lines": f.end_line, "language": f.lang })
}

/// Adds the `symbols` of an outline, with the `symbol_ids` line that names them.
fn add_symbols(v: &mut Value, g: &Graph, file: usize, symbols: Vec<Value>) {
    if !symbols.is_empty() {
        v["symbol_ids"] = json!(format!("{}::<name>", g.nodes[file].id));
    }
    v["symbols"] = json!(symbols);
}

/// The members of `i` defined in `file`, in source order, nested `OUTLINE_DEPTH` levels.
fn outline_symbols(g: &Graph, file: usize, i: usize, detail: Detail, depth: u32) -> Vec<Value> {
    let mut children: Vec<usize> = g.out_edges[i]
        .iter()
        .map(|&e| &g.edges[e])
        .filter(|e| e.kind == EdgeKind::Contains && g.nodes[e.to].file == g.nodes[i].file)
        .map(|e| e.to)
        .filter(|&c| !g.is_field(c)) // in the entry of their owner
        .collect();
    children.sort_by_key(|&c| g.nodes[c].line);
    children
        .into_iter()
        .map(|c| {
            let mut v = outline_entry(g, file, c, detail);
            add_fields(&mut v, g, c, detail);
            if depth < OUTLINE_DEPTH {
                let sub = outline_symbols(g, file, c, detail, depth + 1);
                if !sub.is_empty() {
                    v["members"] = json!(sub);
                }
            }
            v
        })
        .collect()
}

/// Adds the fields of `i` to its entry in an outline, as much of them as `detail` shows.
fn add_fields(v: &mut Value, g: &Graph, i: usize, detail: Detail) {
    match detail {
        Detail::Names => {}
        Detail::Signatures => add_field_names(v, g, i),
        Detail::Full => add_field_signatures(v, g, i),
    }
}

/// One symbol of an outline: its name relative to `file`, kind, lines and, depending on
/// `detail`, its signature and doc.
fn outline_entry(g: &Graph, file: usize, i: usize, detail: Detail) -> Value {
    let n = &g.nodes[i];
    let file_id = &g.nodes[file].id;
    let name =
        n.id.strip_prefix(file_id.as_str())
            .and_then(|rest| rest.strip_prefix("::"))
            .unwrap_or(&n.id);
    let mut v = json!({
        "name": name,
        "kind": n.kind.as_str(),
        "lines": format!("{}-{}", n.line, n.end_line),
    });
    if n.signature.is_empty() || detail == Detail::Names {
        return v;
    }
    if detail == Detail::Full {
        v["signature"] = json!(n.signature);
        if let Some(doc) = &n.doc {
            v["doc"] = json!(doc);
        }
    } else {
        v["signature"] = json!(short_signature(&n.signature, n.kind, g.nodes[file].lang));
    }
    v
}

/// `sig` without the body a one-line definition carries, clipped to
/// `OUTLINE_SIGNATURE_MAX`: a function's ends with its parameters and return type. A
/// final `;` goes too: it says nothing, and it keeps the entry from fitting on one line.
fn short_signature(sig: &str, kind: SymKind, lang: Option<Lang>) -> String {
    let sig = if matches!(kind, SymKind::Function | SymKind::Method) {
        without_body(sig, lang)
    } else {
        sig
    };
    let sig = sig.trim_end().trim_end_matches(';').trim_end();
    crate::output::clip(sig, OUTLINE_SIGNATURE_MAX)
}

/// A function signature cut where its body starts: after the parameter list, at the
/// first `{` that does not open a type, `=>`, ` = ` (or Python's `:`) outside brackets
/// and generics. Without a parameter list (`x => x + 1`) only at `=>`. String literals
/// are skipped. In JS/TS the signature already ends there, and only its `=>` goes.
fn without_body(sig: &str, lang: Option<Lang>) -> &str {
    if lang.is_some_and(|l| l.family() == Lang::JavaScript.family()) {
        return sig.trim_end_matches("=>").trim_end();
    }
    let lifetimes = lang == Some(Lang::Rust);
    let params_end = params_start(sig, lifetimes).and_then(|p| closing_paren(sig, p, lifetimes));
    let (from, markers): (usize, &[&str]) = match params_end {
        Some(end) if lang == Some(Lang::Python) => (end, &["{", "=>", " = ", ":"]),
        Some(end) => (end, &["{", "=>", " = "]),
        None => (0, &["=>"]),
    };
    let mut nesting = Nesting::default();
    for (i, c) in code_chars(&sig[from..], lifetimes) {
        let (before, rest) = sig.split_at(from + i);
        let body = markers.iter().any(|m| rest.starts_with(m)) && !(c == '{' && opens_type(before));
        if nesting.is_top() && body {
            return before.trim_end();
        }
        nesting.step(before, c);
    }
    sig
}

/// Where the parameter list of `sig` opens: its first `(` outside generics
/// (`<T extends (a: number) => R>(fn: T)`), unless an `=>` comes first (`x => (x)`).
fn params_start(sig: &str, lifetimes: bool) -> Option<usize> {
    let mut nesting = Nesting::default();
    for (i, c) in code_chars(sig, lifetimes) {
        if nesting.is_top() {
            if c == '(' {
                return Some(i);
            }
            if sig[i..].starts_with("=>") {
                return None;
            }
        }
        nesting.step(&sig[..i], c);
    }
    None
}

/// The index just past the parenthesis that closes the one at `open`.
fn closing_paren(s: &str, open: usize, lifetimes: bool) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in code_chars(&s[open..], lifetimes) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The nesting of brackets while scanning a signature: `(…)`, `[…]`, the `{…}` of types
/// and the `<…>` of generics, whose `>` is not the one of `=>` or `->`.
#[derive(Default)]
struct Nesting {
    brackets: usize,
    angles: usize,
}

impl Nesting {
    fn is_top(&self) -> bool {
        self.brackets == 0 && self.angles == 0
    }

    /// Steps past `c`, which comes after `before`. Every `{` nests: a scan that looks
    /// for the body stops before the one that opens it.
    fn step(&mut self, before: &str, c: char) {
        match c {
            '(' | '[' | '{' => self.brackets += 1,
            ')' | ']' | '}' => self.brackets = self.brackets.saturating_sub(1),
            '<' => self.angles += 1,
            '>' if !before.ends_with(['=', '-']) => self.angles = self.angles.saturating_sub(1),
            _ => {}
        }
    }
}

/// Whether a `{` after `before` opens a type rather than a body: it follows `:`, `<`, `|`,
/// `&` or `,` (`): { id: string } {`), or Go's `struct` or `interface`.
fn opens_type(before: &str) -> bool {
    let before = before.trim_end();
    let word = before
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(before, |i| &before[i + 1..]);
    before.ends_with([':', '<', '|', '&', ',']) || matches!(word, "struct" | "interface")
}

/// The characters of `s` outside string literals, with their index. With `lifetimes`
/// (Rust), a `'` followed by a name that no `'` closes is a lifetime (`&'a str`), not a
/// string; elsewhere `'` always opens one (`'utf-8'`).
fn code_chars(s: &str, lifetimes: bool) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut chars = s.char_indices();
    std::iter::from_fn(move || {
        loop {
            let (i, c) = chars.next()?;
            let quote = match c {
                '"' | '`' => c,
                '\'' if !(lifetimes && is_lifetime(&s[i + 1..])) => c,
                _ => return Some((i, c)),
            };
            while let Some((_, c)) = chars.next() {
                if c == '\\' {
                    chars.next();
                } else if c == quote {
                    break;
                }
            }
        }
    })
}

/// Whether `rest`, after a `'`, is the name of a lifetime: a name not closed by `'`.
fn is_lifetime(rest: &str) -> bool {
    let name = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    name > 0 && !rest[name..].starts_with('\'')
}

/// The length of `v` rendered as text, as tools answer by default.
fn rendered_len(v: &Value) -> usize {
    crate::output::to_lines(v).join("\n").len()
}

/// What could break if `start` changes: everything that transitively depends on it
/// (or on its members) through calls, inheritance, type references and imports.
///
/// A method also stands in for the members it overrides: a call through the interface
/// or base class (`repo.load()` resolved to `Repository::load`) reaches it at runtime.
///
/// Only edges at least as sure as `min` are followed; each hit reports the confidence of
/// the weakest edge on the path that reached it.
/// Edge kinds through which code depends on other code (everything but containment).
pub const DEPENDENCY_KINDS: [EdgeKind; 6] = [
    EdgeKind::Calls,
    EdgeKind::Inherits,
    EdgeKind::References,
    EdgeKind::Imports,
    EdgeKind::Reads,
    EdgeKind::Writes,
];

/// Which dependency edges an impact analysis follows back.
#[derive(Debug, Clone, Copy)]
pub struct Follow {
    /// Only edges at least this sure.
    pub min: Confidence,
    /// Also the ambiguous uses of a field.
    pub guessed_uses: bool,
}

impl Follow {
    /// For a change to `start`. Who may use a field matters when asking about the field;
    /// seen from its type (or file), every type with a field of that name would share the
    /// same users.
    pub fn from_start(g: &Graph, start: usize, min: Confidence) -> Follow {
        Follow {
            min,
            guessed_uses: g.is_field(start),
        }
    }

    pub fn follows(&self, e: &crate::graph::Edge) -> bool {
        let guessed_use = e.kind.is_field_access() && e.confidence == Confidence::Ambiguous;
        DEPENDENCY_KINDS.contains(&e.kind)
            && e.confidence >= self.min
            && (self.guessed_uses || !guessed_use)
    }
}

/// Nodes with the confidence of how they were reached.
pub type Seeds = Vec<(usize, Confidence)>;

/// `nodes` (sure) and the interface/base methods they override, each override with the
/// best confidence any of them reaches it with.
pub fn seeds_with_overrides(g: &Graph, nodes: &[usize], min: Confidence) -> Seeds {
    let mut best: BTreeMap<usize, Confidence> =
        nodes.iter().map(|&n| (n, Confidence::Exact)).collect();
    for &n in nodes {
        for (m, conf) in overridden_members(g, n, min) {
            let e = best.entry(m).or_insert(conf);
            *e = (*e).max(conf);
        }
    }
    best.into_iter().collect()
}

/// What a change to `start` touches: `start`, its members (through containment at least
/// `min` sure), and the members they override, each with the confidence of how it was
/// reached. Shared by impact_analysis and tests_for.
pub fn change_seeds(g: &Graph, start: usize, min: Confidence) -> (Seeds, Seeds) {
    let mut seeds: Seeds = vec![(start, Confidence::Exact)];
    let mut i = 0;
    while i < seeds.len() {
        let (s, conf) = seeds[i];
        for &e in &g.out_edges[s] {
            let edge = &g.edges[e];
            if edge.kind == EdgeKind::Contains && edge.confidence >= min {
                seeds.push((edge.to, conf.min(edge.confidence)));
            }
        }
        i += 1;
    }
    let mut overridden: Vec<(usize, Confidence)> = Vec::new();
    for &(s, conf) in &seeds {
        for (m, via) in overridden_members(g, s, min) {
            let known = seeds.iter().chain(&overridden).any(|&(x, _)| x == m);
            if !known {
                overridden.push((m, conf.min(via)));
            }
        }
    }
    (seeds, overridden)
}

/// A dependent found by `dependents`: node, depth, edge kind reaching it, confidence.
pub type Dependent = (usize, u32, EdgeKind, Confidence);

/// Everything that depends on `seeds` within `depth` through the edges `follow` allows,
/// closest first. One BFS per confidence level, surest first, following only
/// edges (and seeds) at least that sure: a node gets the best confidence any path gives it,
/// and the shortest depth at that level, so the result does not depend on edge order.
pub fn dependents(
    g: &Graph,
    seeds: &[(usize, Confidence)],
    depth: u32,
    follow: Follow,
) -> Vec<Dependent> {
    let seed_set: HashSet<usize> = seeds.iter().map(|&(s, _)| s).collect();
    let mut best: HashMap<usize, (u32, EdgeKind, Confidence)> = HashMap::new();
    for level in Confidence::ALL.into_iter().filter(|&l| l >= follow.min) {
        let mut seen = seed_set.clone();
        let mut queue: VecDeque<(usize, u32)> = seeds
            .iter()
            .filter(|&&(_, c)| c >= level)
            .map(|&(s, _)| (s, 0))
            .collect();
        while let Some((cur, d)) = queue.pop_front() {
            if d >= depth {
                continue;
            }
            for &e in &g.in_edges[cur] {
                let edge = &g.edges[e];
                if !follow.follows(edge) || edge.confidence < level || !seen.insert(edge.from) {
                    continue;
                }
                best.entry(edge.from).or_insert((d + 1, edge.kind, level));
                queue.push_back((edge.from, d + 1));
            }
        }
    }
    let mut hits: Vec<Dependent> = best
        .into_iter()
        .map(|(n, (d, k, c))| (n, d, k, c))
        .collect();
    hits.sort_by(|a, b| a.1.cmp(&b.1).then(b.3.cmp(&a.3)).then(a.0.cmp(&b.0)));
    hits
}

/// The first `limit` dependents as `Name (kind) via called_by [depth 2, inferred]`, by file.
pub fn dependents_by_file(
    g: &Graph,
    hits: &[Dependent],
    limit: usize,
) -> BTreeMap<String, Vec<Value>> {
    let mut by_file: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for hit in hits.iter().take(limit) {
        by_file
            .entry(g.nodes[hit.0].file.clone())
            .or_default()
            .push(json!(dependent_label(g, hit)));
    }
    by_file
}

/// `name (kind) via called_by [depth 2, inferred]`, or `(file) via …` for a file.
fn dependent_label(g: &Graph, &(n, d, k, conf): &Dependent) -> String {
    let node = &g.nodes[n];
    let guess = conf.label().map(|l| format!(", {l}")).unwrap_or_default();
    if node.kind == SymKind::File {
        format!("(file) via {} [depth {d}{guess}]", k.inverse_str())
    } else {
        format!(
            "{} ({}) via {} [depth {d}{guess}]",
            g.qualified_name(n),
            node.kind.as_str(),
            k.inverse_str()
        )
    }
}

/// Directories listed at most in an impact summary: deeper ones are merged into their
/// parents (`src/app/**`) until they fit, then the smallest go into `others`.
const MAX_SUMMARY_DIRS: usize = 20;

/// What depends on a target: the seeds considered and every dependent, closest first.
pub struct Impact {
    start: usize,
    members: usize,
    overridden: Vec<(usize, Confidence)>,
    hits: Vec<Dependent>,
}

pub fn impact_of(g: &Graph, start: usize, depth: u32, min: Confidence) -> Impact {
    let (mut seeds, overridden) = change_seeds(g, start, min);
    seeds.extend(&overridden);
    let members = seeds.iter().map(|&(s, _)| s).collect::<HashSet<_>>().len();
    Impact {
        start,
        members,
        overridden,
        hits: dependents(g, &seeds, depth, Follow::from_start(g, start, min)),
    }
}

impl Impact {
    /// The fields both views share; files are those of the first `limit` dependents.
    fn head(&self, g: &Graph, limit: usize) -> Value {
        let mut out = json!({
            "target": summary(g, self.start),
            "members_considered": self.members,
        });
        if !self.overridden.is_empty() {
            out["overridden_members"] = json!(
                self.overridden
                    .iter()
                    .map(|&(m, conf)| match conf.label() {
                        Some(l) => format!("{} ({l})", g.nodes[m].id),
                        None => g.nodes[m].id.clone(),
                    })
                    .collect::<Vec<_>>()
            );
        }
        out["affected_symbols"] = json!(
            self.hits
                .iter()
                .filter(|h| g.nodes[h.0].kind != SymKind::File)
                .count()
        );
        out["affected_files"] = json!(files_of(g, self.listed(limit)));
        out["truncated"] = json!(self.hits.len() > limit);
        out
    }

    /// The first `limit` dependents.
    fn listed(&self, limit: usize) -> &[Dependent] {
        &self.hits[..self.hits.len().min(limit)]
    }

    /// What the limit leaves out and how to get it, or nothing when it leaves out nothing.
    fn beyond_limit(&self, g: &Graph, limit: usize) -> Option<String> {
        let (total, listed) = (self.hits.len(), self.listed(limit));
        (total > limit).then(|| {
            format!(
                "{} of {total} dependents not listed ({} more files); limit={total} lists all",
                total - listed.len(),
                files_of(g, &self.hits) - files_of(g, listed),
            )
        })
    }

    /// The test files among all the dependents, also beyond the limit: the tests to run
    /// are the part of the answer that must be complete.
    fn all_tests(&self, g: &Graph) -> Value {
        let within = |depth: u32| -> BTreeSet<&str> {
            self.hits
                .iter()
                .filter(|h| h.1 <= depth && crate::tests_for::is_test_node(g, h.0))
                .map(|h| g.nodes[h.0].file.as_str())
                .collect()
        };
        let (direct, all) = (within(1), within(u32::MAX));
        tests_by_directory(&direct, &all.difference(&direct).copied().collect())
    }

    /// Every dependent (up to `limit`), grouped by file, after all the test files when the
    /// limit leaves something out.
    pub fn full(&self, g: &Graph, limit: usize) -> Value {
        let mut out = self.head(g, limit);
        if let Some(beyond) = self.beyond_limit(g, limit) {
            out[BEYOND_LIMIT] = json!(beyond);
            out[ALL_TESTS] = self.all_tests(g);
        }
        out["by_file"] = json!(dependents_by_file(g, &self.hits, limit));
        out
    }

    /// For a text answer too long for its budget: the whole picture first (counts per
    /// directory, the tests involved, the direct dependents), then the indirect ones
    /// file by file, closest first, which is what gets cut. Over the same first `limit`
    /// dependents as `full`.
    ///
    /// When the limit leaves something out, all the test files are named too. They never
    /// take room from the direct dependents: they come after them, unless they take less
    /// than the list of the tests within the limit, which then goes last.
    pub fn summary(&self, g: &Graph, limit: usize) -> Value {
        let hits = self.listed(limit);
        let mut out = self.head(g, limit);
        out["note"] = json!(
            "summary first (too long for the budget): directories, tests, then direct and \
             indirect dependents; what is cut is at the end"
        );
        out["by_directory"] = nodes_by_directory(g, hits.iter().map(|h| h.0));
        let listed_tests: BTreeSet<&str> = hits
            .iter()
            .map(|h| g.nodes[h.0].file.as_str())
            .filter(|f| crate::tests_for::is_test_file(f))
            .collect();
        let listed_tests = json!({ "test_files": listed_tests });
        let beyond = self.beyond_limit(g, limit);
        let all_tests = json!({ ALL_TESTS: self.all_tests(g) });
        let tests_first = rendered_len(&all_tests) <= rendered_len(&listed_tests);
        match beyond {
            None => append(&mut out, &listed_tests),
            Some(_) if tests_first => append(&mut out, &all_tests),
            Some(_) => {
                out["note"] = json!(
                    "summary first (too long for the budget): directories, direct dependents, \
                     tests, then indirect ones; what is cut is at the end"
                );
            }
        }

        // Direct dependents one line per file, by relation: `called_by: f, g; imported_by:
        // (file)`, grouped by directory so its path is not repeated.
        let (direct, indirect): (Vec<&Dependent>, Vec<&Dependent>) =
            hits.iter().partition(|h| h.1 == 1);
        // An import of the file says nothing more when symbols of that file are listed.
        let with_symbols: HashSet<&str> = direct
            .iter()
            .filter(|h| g.nodes[h.0].kind != SymKind::File)
            .map(|h| g.nodes[h.0].file.as_str())
            .collect();
        let mut by_how: BTreeMap<&str, BTreeMap<String, Vec<String>>> = BTreeMap::new();
        for &&(n, _, kind, conf) in &direct {
            let node = &g.nodes[n];
            if node.kind == SymKind::File && with_symbols.contains(node.file.as_str()) {
                continue;
            }
            let name = if node.kind == SymKind::File {
                "(file)".to_string()
            } else {
                g.qualified_name(n)
            };
            let how = match conf.label() {
                Some(l) => format!("{} ({l})", kind.inverse_str()),
                None => kind.inverse_str().to_string(),
            };
            by_how
                .entry(node.file.as_str())
                .or_default()
                .entry(how)
                .or_default()
                .push(name);
        }
        let mut direct_by_dir: BTreeMap<&str, BTreeMap<&str, String>> = BTreeMap::new();
        for (file, hows) in by_how {
            let line: Vec<String> = hows
                .into_iter()
                .map(|(how, names)| format!("{how}: {}", names.join(", ")))
                .collect();
            let (dir, name) = file.rsplit_once('/').unwrap_or((".", file));
            direct_by_dir
                .entry(dir)
                .or_default()
                .insert(name, line.join("; "));
        }
        out[DIRECT] = json!(direct_by_dir);
        if let Some(beyond) = &beyond {
            out[BEYOND_LIMIT] = json!(beyond);
            if !tests_first {
                append(&mut out, &all_tests);
            }
        }
        let mut indirect_by_file = serde_json::Map::new();
        for h in indirect {
            if let Some(list) = indirect_by_file
                .entry(g.nodes[h.0].file.clone())
                .or_insert_with(|| json!([]))
                .as_array_mut()
            {
                list.push(json!(dependent_label(g, h)));
            }
        }
        out["indirect_by_file"] = Value::Object(indirect_by_file);
        if beyond.is_some() {
            append(&mut out, &listed_tests);
        }
        out
    }

    /// The same answers, most complete first, without what tells of the dependents beyond
    /// the limit: for a budget that shows one of them whole but has no room for both that
    /// and every direct dependent.
    pub(crate) fn within_limit(&self, g: &Graph, limit: usize) -> Vec<Value> {
        if self.hits.len() <= limit {
            return Vec::new();
        }
        let without = |mut view: Value, field: &str| {
            view.as_object_mut().map(|m| m.shift_remove(field));
            view
        };
        [self.full(g, limit), self.summary(g, limit)]
            .into_iter()
            .flat_map(|view| {
                let named = without(view, ALL_TESTS);
                [named.clone(), without(named, BEYOND_LIMIT)]
            })
            .collect()
    }
}

/// The field of an impact that, with `ALL_TESTS`, tells of the dependents beyond the limit.
const BEYOND_LIMIT: &str = "beyond_limit";
/// The field of an impact summary that no new one may push out.
pub(crate) const DIRECT: &str = "direct_dependents";

fn files_of(g: &Graph, hits: &[Dependent]) -> usize {
    let files: HashSet<&str> = hits.iter().map(|h| g.nodes[h.0].file.as_str()).collect();
    files.len()
}

/// Adds the fields of `more` at the end of `out`.
fn append(out: &mut Value, more: &Value) {
    for (k, v) in more.as_object().into_iter().flatten() {
        out[k] = v.clone();
    }
}

/// Test files to run, one line per directory, those depending on the change directly
/// apart from those reaching it through other code.
pub(crate) fn tests_by_directory(direct: &BTreeSet<&str>, indirect: &BTreeSet<&str>) -> Value {
    json!({ "direct": names_by_dir(direct), "indirect": names_by_dir(indirect) })
}

/// File names joined per directory (`.` for top-level files): `dir: a.ts, b.ts`, so a
/// long list of files takes a line per directory.
fn names_by_dir<'a>(files: &BTreeSet<&'a str>) -> BTreeMap<&'a str, String> {
    let mut by_dir: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for f in files {
        let (dir, name) = f.rsplit_once('/').unwrap_or((".", f));
        by_dir.entry(dir).or_default().push(name);
    }
    by_dir
        .into_iter()
        .map(|(dir, names)| (dir, names.join(", ")))
        .collect()
}

/// The files of `nodes` and their symbols per directory: see `files_by_directory`.
pub fn nodes_by_directory(g: &Graph, nodes: impl Iterator<Item = usize> + Clone) -> Value {
    let files: BTreeSet<&str> = nodes.clone().map(|n| g.nodes[n].file.as_str()).collect();
    let symbols: Vec<&str> = nodes
        .filter(|&n| g.nodes[n].kind != SymKind::File)
        .map(|n| g.nodes[n].file.as_str())
        .collect();
    files_by_directory(&files, &symbols)
}

/// `files` and symbols (the file of each) per directory, at the deepest level that keeps
/// the directories at most `MAX_SUMMARY_DIRS` (`dir/**` when a group holds deeper files
/// too), largest first: `dir: 3 files, 7 symbols`.
pub fn files_by_directory(files: &BTreeSet<&str>, symbols: &[&str]) -> Value {
    directories(files, Some(symbols))
}

/// `files_by_directory`, or only the count of files (`dir: 3 files`) without `symbols`.
fn directories(files: &BTreeSet<&str>, symbols: Option<&[&str]>) -> Value {
    let max_depth = files
        .iter()
        .map(|f| f.matches('/').count())
        .max()
        .unwrap_or(0);
    let groups_at = |level: usize| {
        files
            .iter()
            .map(|f| component(f, level))
            .collect::<HashSet<_>>()
            .len()
    };
    let mut level = max_depth.max(1);
    while level > 1 && groups_at(level) > MAX_SUMMARY_DIRS {
        level -= 1;
    }
    // Per group: files, symbols, whether it holds files deeper than the group.
    let mut groups: BTreeMap<String, (usize, usize, bool)> = BTreeMap::new();
    for f in files {
        let group = groups.entry(component(f, level)).or_default();
        group.0 += 1;
        group.2 |= f.matches('/').count() > level;
    }
    for f in symbols.unwrap_or_default() {
        groups.entry(component(f, level)).or_default().1 += 1;
    }
    let mut groups: Vec<(String, (usize, usize, bool))> = groups.into_iter().collect();
    groups.sort_by(|a, b| (b.1).0.cmp(&(a.1).0).then(a.0.cmp(&b.0)));
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let symbol_count = |n: usize| match symbols {
        Some(_) => format!(", {}", plural(n, "symbol")),
        None => String::new(),
    };
    let mut out = serde_json::Map::new();
    let shown = if groups.len() > MAX_SUMMARY_DIRS {
        MAX_SUMMARY_DIRS - 1
    } else {
        groups.len()
    };
    for (dir, (nf, ns, deeper)) in &groups[..shown] {
        let label = if *deeper {
            format!("{dir}/**")
        } else {
            dir.clone()
        };
        out.insert(
            label,
            json!(format!("{}{}", plural(*nf, "file"), symbol_count(*ns))),
        );
    }
    if groups.len() > shown {
        let rest = &groups[shown..];
        let nf: usize = rest.iter().map(|(_, (f, _, _))| f).sum();
        let ns: usize = rest.iter().map(|(_, (_, s, _))| s).sum();
        out.insert(
            "others".into(),
            json!(format!(
                "{} in {} directories{}",
                plural(nf, "file"),
                rest.len(),
                symbol_count(ns)
            )),
        );
    }
    Value::Object(out)
}

#[cfg(test)]
fn impact(g: &Graph, start: usize, depth: u32, limit: usize, min: Confidence) -> Value {
    impact_of(g, start, depth, min).full(g, limit)
}

/// Methods with the same name as method `m` in the supertypes of its type, nearest
/// first, following `inherits` edges at least `min` sure transitively. Each comes with
/// the confidence of the weakest link that reached it.
pub fn overridden_members(g: &Graph, m: usize, min: Confidence) -> Vec<(usize, Confidence)> {
    let node = &g.nodes[m];
    if node.kind != SymKind::Method {
        return vec![];
    }
    let Some(owner) = node.parent.filter(|&p| g.nodes[p].kind.is_type()) else {
        return vec![];
    };
    let mut found = Vec::new();
    let mut seen = HashSet::from([owner]);
    let mut queue = VecDeque::from([(owner, Confidence::Exact)]);
    while let Some((t, conf)) = queue.pop_front() {
        for &e in &g.out_edges[t] {
            let edge = &g.edges[e];
            if edge.kind != EdgeKind::Inherits || edge.confidence < min || !seen.insert(edge.to) {
                continue;
            }
            let base = edge.to;
            let conf = conf.min(edge.confidence);
            found.extend(
                g.out_edges[base]
                    .iter()
                    .filter(|&&c| g.edges[c].kind == EdgeKind::Contains)
                    .map(|&c| g.edges[c].to)
                    .filter(|&c| g.nodes[c].kind == SymKind::Method && g.nodes[c].name == node.name)
                    .map(|c| (c, conf)),
            );
            queue.push_back((base, conf));
        }
    }
    found
}

/// The component of `file` at directory `depth` (`.` for top-level files), as used by
/// module_graph and find_cycles.
pub fn component(file: &str, depth: usize) -> String {
    let parts: Vec<&str> = file.split('/').collect();
    if parts.len() <= 1 {
        return ".".to_string();
    }
    parts[..(parts.len() - 1).min(depth)].join("/")
}

/// Component-level view: edges aggregated between directories truncated at `depth`.
/// Fields and their uses are left out: the owner's edges already tell the dependency.
pub fn module_graph(g: &Graph, depth: usize, min_weight: u32) -> Value {
    let component = |file: &str| component(file, depth);
    let mut sizes: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    for n in &g.nodes {
        if n.file.is_empty() || n.kind == SymKind::Field {
            continue;
        }
        let c = sizes.entry(component(&n.file)).or_default();
        if n.kind == SymKind::File {
            c.0 += 1;
        } else {
            c.1 += 1;
        }
    }
    let mut deps: HashMap<(String, String), BTreeMap<&str, u32>> = HashMap::new();
    let mut ext: HashMap<String, HashSet<String>> = HashMap::new();
    for e in &g.edges {
        if !communities::links_symbols(e) {
            continue;
        }
        let (a, b) = (&g.nodes[e.from], &g.nodes[e.to]);
        if b.kind == SymKind::External {
            // A runtime global by its id (`global:fetch`), not to pass for a package.
            let name = if b.id.starts_with("global:") {
                &b.id
            } else {
                &b.name
            };
            ext.entry(component(&a.file))
                .or_default()
                .insert(name.clone());
            continue;
        }
        let (ca, cb) = (component(&a.file), component(&b.file));
        if ca != cb {
            *deps
                .entry((ca, cb))
                .or_default()
                .entry(e.kind.as_str())
                .or_default() += e.count;
        }
    }
    #[allow(clippy::type_complexity)]
    let mut deps: Vec<((String, String), BTreeMap<&str, u32>)> = deps
        .into_iter()
        .filter(|(_, k)| k.values().sum::<u32>() >= min_weight)
        .collect();
    deps.sort_by_key(|(k, v)| (std::cmp::Reverse(v.values().sum::<u32>()), k.clone()));

    let components: Vec<Value> = sizes
        .iter()
        .map(|(c, (files, symbols))| {
            let mut v = json!({ "component": c, "files": files, "symbols": symbols });
            if let Some(e) = ext.get(c) {
                let mut e: Vec<&String> = e.iter().collect();
                e.sort();
                v["external_deps"] = json!(e);
            }
            v
        })
        .collect();
    let dependencies: Vec<Value> = deps
        .iter()
        .map(|((a, b), k)| json!({ "from": a, "to": b, "weight": k.values().sum::<u32>(), "by_kind": k }))
        .collect();
    json!({ "depth": depth, "components": components, "dependencies": dependencies })
}

pub fn overview(g: &Graph, top: usize) -> Value {
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    let mut langs: BTreeMap<String, usize> = BTreeMap::new();
    for n in &g.nodes {
        *kinds.entry(n.kind.as_str()).or_default() += 1;
        if n.kind == SymKind::File
            && let Some(l) = n.lang
        {
            *langs.entry(format!("{l:?}").to_lowercase()).or_default() += 1;
        }
    }
    let mut edge_kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for e in &g.edges {
        *edge_kinds.entry(e.kind.as_str()).or_default() += 1;
    }

    let fan_in = |i: usize, kinds: &[EdgeKind]| -> u32 {
        g.in_edges[i]
            .iter()
            .map(|&e| &g.edges[e])
            .filter(|e| kinds.contains(&e.kind))
            .map(|e| e.count)
            .sum()
    };
    let ranked = |filter: &dyn Fn(usize) -> bool, kinds: &[EdgeKind]| -> Vec<Value> {
        let mut v: Vec<(u32, usize)> = (0..g.nodes.len())
            .filter(|&i| filter(i))
            .map(|i| (fan_in(i, kinds), i))
            .filter(|(s, _)| *s > 0)
            .collect();
        v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        v.into_iter()
            .take(top)
            .map(|(s, i)| json!({ "id": g.nodes[i].id, "kind": g.nodes[i].kind.as_str(), "score": s }))
            .collect()
    };
    let sym_kinds = [EdgeKind::Calls, EdgeKind::Inherits, EdgeKind::References];
    let central = ranked(
        &|i| !matches!(g.nodes[i].kind, SymKind::File | SymKind::External),
        &sym_kinds,
    );
    let central_files = ranked(&|i| g.nodes[i].kind == SymKind::File, &[EdgeKind::Imports]);
    let externals = ranked(
        &|i| g.nodes[i].kind == SymKind::External,
        &[EdgeKind::Imports],
    );

    let members = community_members(g);
    let communities: Vec<Value> = members
        .iter()
        .enumerate()
        .take(top)
        .map(|(c, m)| {
            let mut v = community_ref(g, c as u32);
            v["size"] = json!(m.len());
            v["top_members"] = json!(
                top_members(g, m, 3)
                    .iter()
                    .map(|&i| &g.nodes[i].id)
                    .collect::<Vec<_>>()
            );
            v
        })
        .collect();

    json!({
        "root": g.root,
        // Filled by vcs::index_state (it needs the repository); keeps its place here.
        "index": Value::Null,
        "languages": langs,
        "node_kinds": kinds,
        "edge_kinds": edge_kinds,
        "edge_confidence": confidence_shares(g),
        "most_depended_on_symbols": central,
        "most_imported_files": central_files,
        "top_external_dependencies": externals,
        "community_count": g.communities.len(),
        "largest_communities": communities,
        "hint": "Use module_graph for component-level dependencies, get_community for structural clusters, search_symbols to find ids, then get_symbol / get_neighbors / find_paths / impact_analysis.",
    })
}

/// Share of each confidence level among dependency edges (`contains` is always exact).
fn confidence_shares(g: &Graph) -> Value {
    let mut counts = [0usize; 3];
    for e in g.edges.iter().filter(|e| e.kind != EdgeKind::Contains) {
        counts[e.confidence as usize] += 1;
    }
    let total: usize = counts.iter().sum();
    let mut out = serde_json::Map::new();
    for c in Confidence::ALL {
        let n = counts[c as usize];
        let pct = (n * 1000)
            .checked_div(total)
            .map_or(0.0, |x| x as f64 / 10.0);
        out.insert(c.as_str().into(), json!({ "edges": n, "percent": pct }));
    }
    Value::Object(out)
}

/// Edges at one confidence level, to check what the name-based resolver guessed: totals
/// per edge kind and level, then the matching edges grouped by source file, with lines.
pub fn audit_edges(
    g: &Graph,
    level: Confidence,
    path: Option<&str>,
    kinds: &[EdgeKind],
    limit: usize,
) -> Value {
    let in_scope = |e: &crate::graph::Edge| {
        e.kind != EdgeKind::Contains
            && edge_allowed(kinds, e.kind)
            && path.is_none_or(|p| in_path(&g.nodes[e.from].file, p))
    };
    let mut totals: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    let mut matching: Vec<&crate::graph::Edge> = Vec::new();
    for e in g.edges.iter().filter(|e| in_scope(e)) {
        *totals
            .entry(e.kind.as_str())
            .or_default()
            .entry(e.confidence.as_str())
            .or_default() += 1;
        if e.confidence == level {
            matching.push(e);
        }
    }
    matching.sort_by(|a, b| {
        let (fa, fb) = (&g.nodes[a.from].file, &g.nodes[b.from].file);
        fa.cmp(fb).then(a.line.cmp(&b.line)).then(a.to.cmp(&b.to))
    });
    let mut by_file: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for e in matching.iter().take(limit) {
        let count = if e.count > 1 {
            format!(" (×{})", e.count)
        } else {
            String::new()
        };
        by_file
            .entry(g.nodes[e.from].file.as_str())
            .or_default()
            .push(json!(format!(
                "{} {} {} → {}{count}",
                e.sites_text().unwrap_or_else(|| format!("L{}", e.line)),
                g.qualified_name(e.from),
                e.kind.as_str(),
                g.nodes[e.to].id
            )));
    }
    json!({
        "confidence": level.as_str(),
        "totals_by_kind": totals,
        "matching_edges": matching.len(),
        "truncated": matching.len() > limit,
        "by_file": by_file,
    })
}

/// `file` is `path` or inside directory `path` (component-wise, so `src` excludes `src2/`).
fn in_path(file: &str, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    path.is_empty() || file == path || file.strip_prefix(path).is_some_and(|r| r.starts_with('/'))
}

fn community_ref(g: &Graph, c: u32) -> Value {
    let label = g
        .communities
        .get(c as usize)
        .map_or("", |info| info.label.as_str());
    json!({ "id": c, "label": label })
}

/// Members of each community (fields are not), indexed by community id.
fn community_members(g: &Graph) -> Vec<Vec<usize>> {
    let mut members = vec![Vec::new(); g.communities.len()];
    for (i, n) in g.nodes.iter().enumerate() {
        if communities::is_member(g, i)
            && let Some(list) = n.community.and_then(|c| members.get_mut(c as usize))
        {
            list.push(i);
        }
    }
    members
}

/// The `n` most connected members, ties by id.
fn top_members(g: &Graph, members: &[usize], n: usize) -> Vec<usize> {
    let mut ranked: Vec<(usize, usize)> = members
        .iter()
        .map(|&i| (communities::dependency_degree(g, i), i))
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| g.nodes[a.1].id.cmp(&g.nodes[b.1].id))
    });
    ranked.into_iter().take(n).map(|(_, i)| i).collect()
}

/// A structural community: the files it spans, its most connected members and the
/// communities it depends on or is used by.
pub fn community(g: &Graph, c: u32, from: Option<usize>, limit: usize) -> Value {
    let members: Vec<usize> = (0..g.nodes.len())
        .filter(|&i| g.nodes[i].community == Some(c) && communities::is_member(g, i))
        .collect();

    let mut files: BTreeMap<&str, usize> = BTreeMap::new();
    for &i in &members {
        *files.entry(g.nodes[i].file.as_str()).or_default() += 1;
    }
    let mut files: Vec<(&str, usize)> = files.into_iter().collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let file_count = files.len();

    // Edge occurrences to and from other communities. Name-guessed (`ambiguous`) edges
    // are counted apart: clustering uses them at half weight, but they may be wrong.
    #[derive(Default)]
    struct Count {
        edges: u32,
        ambiguous: u32,
    }
    impl Count {
        fn add(&mut self, e: &crate::graph::Edge) {
            if e.is_ambiguous() {
                self.ambiguous += e.count;
            } else {
                self.edges += e.count;
            }
        }
    }
    let mut depends_on: BTreeMap<u32, Count> = BTreeMap::new();
    let mut used_by: BTreeMap<u32, Count> = BTreeMap::new();
    let mut internal = Count::default();
    for e in &g.edges {
        if e.kind == EdgeKind::Contains {
            continue;
        }
        let (a, b) = (g.nodes[e.from].community, g.nodes[e.to].community);
        match (a == Some(c), b == Some(c)) {
            (true, true) => internal.add(e),
            (true, false) => {
                if let Some(b) = b {
                    depends_on.entry(b).or_default().add(e);
                }
            }
            (false, true) => {
                if let Some(a) = a {
                    used_by.entry(a).or_default().add(e);
                }
            }
            _ => {}
        }
    }
    let links = |map: BTreeMap<u32, Count>| -> Vec<Value> {
        let mut v: Vec<(u32, Count)> = map.into_iter().collect();
        v.sort_by(|a, b| {
            (b.1.edges, b.1.ambiguous)
                .cmp(&(a.1.edges, a.1.ambiguous))
                .then(a.0.cmp(&b.0))
        });
        v.into_iter()
            .take(10)
            .map(|(other, n)| {
                let mut r = community_ref(g, other);
                r["edges"] = json!(n.edges);
                if n.ambiguous > 0 {
                    r["ambiguous_edges"] = json!(n.ambiguous);
                }
                r
            })
            .collect()
    };

    let mut v = community_ref(g, c);
    if let Some(i) = from {
        v["node"] = json!(g.nodes[i].id);
    }
    v["size"] = json!(members.len());
    v["internal_edges"] = json!(internal.edges);
    if internal.ambiguous > 0 {
        v["internal_ambiguous_edges"] = json!(internal.ambiguous);
    }
    v["file_count"] = json!(file_count);
    v["files"] = json!(
        files
            .iter()
            .take(20)
            .map(|(f, n)| format!("{f} ({n})"))
            .collect::<Vec<_>>()
    );
    v["members"] = json!(
        top_members(g, &members, limit)
            .into_iter()
            .map(|i| json!({ "id": g.nodes[i].id, "kind": g.nodes[i].kind.as_str() }))
            .collect::<Vec<_>>()
    );
    v["truncated"] = json!(members.len() > limit || file_count > 20);
    v["depends_on"] = json!(links(depends_on));
    v["used_by"] = json!(links(used_by));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Edge, Node};

    /// A graph from (name, kind, parent) nodes and (from, kind, to, confidence) edges;
    /// every node lives in `m.rs` and its id is its name.
    fn graph(
        nodes: &[(&str, SymKind, Option<usize>)],
        edges: &[(usize, EdgeKind, usize, Confidence)],
    ) -> Graph {
        let mut g = Graph::new(Path::new("/repo"));
        for &(name, kind, parent) in nodes {
            g.nodes.push(Node {
                id: name.into(),
                kind,
                name: name.rsplit("::").next().unwrap().into(),
                file: "m.rs".into(),
                lang: None,
                line: 1,
                end_line: 1,
                signature: String::new(),
                doc: None,
                parent,
                community: None,
            });
        }
        for &(from, kind, to, confidence) in edges {
            g.edges.push(Edge {
                from,
                to,
                kind,
                count: 1,
                confidence,
                line: 1,
                lines: Vec::new(),
            });
        }
        g.build_indexes();
        g
    }

    fn labels(v: &Value) -> String {
        v["by_file"]["m.rs"].to_string()
    }

    #[test]
    fn files_by_directory_counts_files_and_symbols_largest_first() {
        let files: BTreeSet<&str> = ["lib/pose/a.ts", "lib/pose/b.ts", "app/c.ts", "main.ts"]
            .into_iter()
            .collect();
        let symbols = ["lib/pose/a.ts", "lib/pose/a.ts", "lib/pose/b.ts", "main.ts"];
        let v = files_by_directory(&files, &symbols);
        assert_eq!(
            v,
            json!({ "lib/pose": "2 files, 3 symbols", ".": "1 file, 1 symbol", "app": "1 file, 0 symbols" })
        );
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys[0], "lib/pose");
        assert_eq!(
            directories(&files, None),
            json!({ "lib/pose": "2 files", ".": "1 file", "app": "1 file" })
        );

        // Past MAX_SUMMARY_DIRS directories, deeper ones merge into their parents.
        let many: Vec<String> = (0..MAX_SUMMARY_DIRS + 1)
            .map(|i| format!("src/area{i}/f.ts"))
            .collect();
        let files: BTreeSet<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            files_by_directory(&files, &[]),
            json!({ "src/**": format!("{} files, 0 symbols", MAX_SUMMARY_DIRS + 1) })
        );
    }

    #[test]
    fn impact_reports_the_surest_path_whatever_the_edge_order() {
        use Confidence::*;
        use EdgeKind::Calls;
        // caller -> target is a guess, but caller -> helper -> target is sure. The guessed
        // edge comes first in target's incoming edges.
        let g = graph(
            &[
                ("target", SymKind::Function, None),
                ("caller", SymKind::Function, None),
                ("helper", SymKind::Function, None),
            ],
            &[
                (1, Calls, 0, Ambiguous),
                (2, Calls, 0, Exact),
                (1, Calls, 2, Exact),
            ],
        );
        let v = impact(&g, 0, 3, 100, Ambiguous);
        let l = labels(&v);
        assert!(
            l.contains("caller (function) via called_by [depth 2]"),
            "{v:#}"
        );
        assert!(
            l.contains("helper (function) via called_by [depth 1]"),
            "{v:#}"
        );
        // Without the sure path, the guess is reported as such.
        let g = graph(
            &[
                ("target", SymKind::Function, None),
                ("caller", SymKind::Function, None),
            ],
            &[(1, Calls, 0, Ambiguous)],
        );
        let l = labels(&impact(&g, 0, 3, 100, Ambiguous));
        assert!(
            l.contains("caller (function) via called_by [depth 1, ambiguous]"),
            "{l}"
        );
    }

    /// A type with a field and a method, a sure and a guessed reader of the field.
    fn type_with_readers() -> Graph {
        use Confidence::*;
        graph(
            &[
                ("Machine", SymKind::Interface, None),
                ("Machine::still", SymKind::Field, Some(0)),
                ("Machine::stop", SymKind::Method, Some(0)),
                ("sure", SymKind::Function, None),
                ("guess", SymKind::Function, None),
            ],
            &[
                (0, EdgeKind::Contains, 1, Exact),
                (0, EdgeKind::Contains, 2, Exact),
                (3, EdgeKind::Reads, 1, Inferred),
                (4, EdgeKind::Reads, 1, Ambiguous),
            ],
        )
    }

    #[test]
    fn guessed_uses_of_a_field_count_only_from_the_field() {
        let g = type_with_readers();
        let from = |start: usize| labels(&impact(&g, start, 3, 100, Confidence::Ambiguous));
        let (of_type, of_field) = (from(0), from(1));
        assert!(
            of_type.contains("sure (function)") && !of_type.contains("guess"),
            "{of_type}"
        );
        assert!(
            of_field.contains("sure (function)") && of_field.contains("guess (function)"),
            "{of_field}"
        );
    }

    #[test]
    fn fields_and_their_uses_stay_out_of_the_structure() {
        let g = type_with_readers();
        assert_eq!(g.degree(0), 1); // the method
        assert_eq!(g.degree(1), 3);
        assert_eq!(g.degree(3), 0);
        assert_eq!(communities::dependency_degree(&g, 3), 0);
        let modules = module_graph(&g, 1, 1);
        assert_eq!(modules["components"][0]["symbols"], 4, "{modules:#}");
        // The limit cuts the fields first.
        let filter = EdgeFilter {
            kinds: &[],
            min: Confidence::Ambiguous,
        };
        let v = neighbors(&g, 0, Direction::Out, filter, 1, 1);
        assert_eq!(v["nodes"][0]["id"], "Machine::stop");
        assert_eq!(v["truncated"], true);
        // Readers in another directory: no dependency between the two, nor between the
        // files.
        let mut g = g;
        for (i, n) in g.nodes.iter_mut().enumerate() {
            n.file = if i < 3 { "lib/m.rs" } else { "app/r.rs" }.into();
        }
        let modules = module_graph(&g, 1, 1);
        assert_eq!(modules["dependencies"], json!([]), "{modules:#}");
        for i in [0, 3] {
            let related = related_files(&g, i, Detail::Full, |_| false);
            assert!(related.is_empty(), "{related:?}");
        }
    }

    #[test]
    fn a_field_takes_the_community_of_its_owner_without_counting() {
        let mut g = type_with_readers();
        communities::detect(&mut g, 99.0);
        assert!(g.nodes[0].community.is_some());
        assert_eq!(g.nodes[1].community, g.nodes[0].community);
        let sizes: usize = g.communities.iter().map(|c| c.size).sum();
        assert_eq!(sizes, 4, "{:?}", g.communities);
        let c = g.nodes[0].community.unwrap();
        assert_eq!(community_members(&g)[c as usize], [0, 2]);
        let v = community(&g, c, None, 10);
        assert_eq!(v["size"], 2, "{v:#}");
        assert!(!v["members"].to_string().contains("still"), "{v:#}");
    }

    #[test]
    fn impact_of_a_field_reaches_who_reads_and_writes_it() {
        let g = graph(
            &[
                ("still", SymKind::Field, None),
                ("reader", SymKind::Function, None),
                ("writer", SymKind::Function, None),
            ],
            &[
                (1, EdgeKind::Reads, 0, Confidence::Exact),
                (2, EdgeKind::Writes, 0, Confidence::Exact),
            ],
        );
        let l = labels(&impact(&g, 0, 3, 100, Confidence::Ambiguous));
        assert!(l.contains("reader (function) via read_by [depth 1]"), "{l}");
        assert!(
            l.contains("writer (function) via written_by [depth 1]"),
            "{l}"
        );
    }

    #[test]
    fn min_confidence_also_limits_override_seeds() {
        use Confidence::*;
        use EdgeKind::*;
        // Impl::run overrides Base::run through an inferred `inherits`; user calls Base::run.
        let g = graph(
            &[
                ("Base", SymKind::Interface, None),
                ("Base::run", SymKind::Method, Some(0)),
                ("Impl", SymKind::Class, None),
                ("Impl::run", SymKind::Method, Some(2)),
                ("user", SymKind::Function, None),
            ],
            &[
                (0, Contains, 1, Exact),
                (2, Contains, 3, Exact),
                (2, Inherits, 0, Inferred),
                (4, Calls, 1, Exact),
            ],
        );
        let v = impact(&g, 3, 3, 100, Ambiguous);
        assert_eq!(
            v["overridden_members"],
            json!(["Base::run (inferred)"]),
            "{v:#}"
        );
        assert!(
            labels(&v).contains("user (function) via called_by [depth 1, inferred]"),
            "{v:#}"
        );

        let v = impact(&g, 3, 3, 100, Exact);
        assert!(v.get("overridden_members").is_none(), "{v:#}");
        assert_eq!(v["affected_symbols"], 0, "{v:#}");
    }

    #[test]
    fn find_paths_labels_guessed_edges() {
        use Confidence::*;
        let g = graph(
            &[
                ("a", SymKind::Function, None),
                ("b", SymKind::Function, None),
            ],
            &[(0, EdgeKind::Calls, 1, Inferred)],
        );
        let filter = EdgeFilter {
            kinds: &[],
            min: Ambiguous,
        };
        let v = find_paths(&g, 0, 1, filter, true, 3, 1);
        assert_eq!(v["paths"], json!(["a --calls (inferred)--> b"]));
    }

    #[test]
    fn find_paths_puts_the_paths_without_fields_first() {
        use Confidence::*;
        use EdgeKind::*;
        // `a` and `b` share a type and three fields; each field adds a path of the same
        // length.
        let g = graph(
            &[
                ("a", SymKind::Function, None),
                ("b", SymKind::Function, None),
                ("T", SymKind::Interface, None),
                ("T::x", SymKind::Field, Some(2)),
                ("T::y", SymKind::Field, Some(2)),
                ("T::z", SymKind::Field, Some(2)),
            ],
            &[
                (0, References, 2, Exact),
                (1, References, 2, Exact),
                (0, Reads, 3, Ambiguous),
                (1, Reads, 3, Ambiguous),
                (0, Reads, 4, Ambiguous),
                (1, Reads, 4, Ambiguous),
                (0, Reads, 5, Ambiguous),
                (1, Reads, 5, Ambiguous),
            ],
        );
        let filter = EdgeFilter {
            kinds: &[],
            min: Ambiguous,
        };
        let find = |from, to, max_paths| {
            let v = find_paths(&g, from, to, filter, false, 3, max_paths);
            assert_eq!(v["found"], true, "{v}");
            let paths: Vec<String> = v["paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().to_string())
                .collect();
            paths
        };
        let sure = "a --references--> T <--references-- b";
        assert_eq!(find(0, 1, 1), [sure]);
        let all = find(0, 1, 10);
        assert_eq!((all.len(), all[0].as_str()), (4, sure), "{all:?}");
        assert_eq!(find(0, 1, 3), all[..3].to_vec());
        // The ends may be fields, and fields are all there is here.
        assert_eq!(find(0, 3, 5), ["a --reads (ambiguous)--> T::x"]);
        assert_eq!(find(3, 4, 5).len(), 2);
    }

    #[test]
    fn in_path_matches_whole_components() {
        assert!(in_path("src/a.rs", "src"));
        assert!(in_path("src/a.rs", "src/"));
        assert!(in_path("src/a.rs", "src/a.rs"));
        assert!(in_path("src/a.rs", ""));
        assert!(!in_path("src2/a.rs", "src"));
        assert!(!in_path("src/abc.rs", "src/a"));
    }

    #[test]
    fn outline_signatures_stop_where_the_body_starts() {
        let function = |sig: &str| short_signature(sig, SymKind::Function, None);
        let cases = [
            // Arrow functions, also with function types in the parameters and the result.
            (
                "leg = (x: number, y: number): Shape => ({ t: \"line\", a: { x, y } })",
                "leg = (x: number, y: number): Shape",
            ),
            (
                "wrap = (cb: () => void): (() => void) => () => cb()",
                "wrap = (cb: () => void): (() => void)",
            ),
            ("double = x => x * 2", "double = x"),
            (
                "const run = async (job) => { await job(); }",
                "const run = async (job)",
            ),
            // One-line bodies in braces or after `=`.
            ("fn one() -> u32 { 1 }", "fn one() -> u32"),
            ("fun twice(x: Int): Int = x * 2", "fun twice(x: Int): Int"),
            (
                "func (r *Repo) Get(k string) string { return r.m[k] }",
                "func (r *Repo) Get(k string) string",
            ),
            // Braces inside the parameters are kept; so are lone first lines.
            (
                "function figure({ s, view }: Ctx): Shape[]",
                "function figure({ s, view }: Ctx): Shape[]",
            ),
            ("pub fn new(", "pub fn new("),
            (
                "function f(x: string): string;",
                "function f(x: string): string",
            ),
            // Braces that open a return type are not the body.
            (
                "function objectReturn(id: string): { id: string; ok: boolean } { return { id }; }",
                "function objectReturn(id: string): { id: string; ok: boolean }",
            ),
            (
                "function load(id: string): Promise<{ id: string }> { return get(id); }",
                "function load(id: string): Promise<{ id: string }>",
            ),
            (
                "function pick(): A | { b: number } & { c: string } { return x; }",
                "function pick(): A | { b: number } & { c: string }",
            ),
            (
                "func Anon() struct{ X int } { return struct{ X int }{1} }",
                "func Anon() struct{ X int }",
            ),
            (
                "func Any() interface{} { return nil }",
                "func Any() interface{}",
            ),
            ("func Ret() mystruct { return x }", "func Ret() mystruct"),
            // Generics: their `=>`, `->`, `=` and parentheses are not the body.
            (
                "genericArrow = <T extends (a: number) => string>(fn: T, x: number): string => fn(x)",
                "genericArrow = <T extends (a: number) => string>(fn: T, x: number): string",
            ),
            (
                "on = (m: Map<string, () => void>): void => m.clear()",
                "on = (m: Map<string, () => void>): void",
            ),
            // Brackets, `=>` and quotes inside string literals do not count.
            (
                "parenInString = (s = \")\", t = \"=>\"): string => s + t",
                "parenInString = (s = \")\", t = \"=>\"): string",
            ),
            (
                "quoted = (s = ')', t = `{`): string => s + t",
                "quoted = (s = ')', t = `{`): string",
            ),
        ];
        for (sig, short) in cases {
            assert_eq!(function(sig), short, "{sig}");
        }
        // Lifetimes are not strings in Rust; elsewhere `'` always opens a string, even
        // before a word and a non-word character (`'utf-8'`).
        let rust = |sig: &str| short_signature(sig, SymKind::Function, Some(Lang::Rust));
        assert_eq!(
            rust("fn iter(&self) -> impl Iterator<Item = u8> + '_ { self.0.iter() }"),
            "fn iter(&self) -> impl Iterator<Item = u8> + '_"
        );
        assert_eq!(
            rust("fn get<'a, F: Fn(u8) -> u8>(x: &'a str, f: F) -> &'a str { x }"),
            "fn get<'a, F: Fn(u8) -> u8>(x: &'a str, f: F) -> &'a str"
        );
        let typescript =
            |sig: &str| short_signature(sig, SymKind::Function, Some(Lang::TypeScript));
        assert_eq!(
            typescript("function pick(x: unknown): x is { a: string }"),
            "function pick(x: unknown): x is { a: string }"
        );
        assert_eq!(
            typescript("sum = ({ a, b = {} }: { a: string }): ((n: number) => void) =>"),
            "sum = ({ a, b = {} }: { a: string }): ((n: number) => void)"
        );
        assert_eq!(
            typescript("contentType(type = 'text/plain'): string;"),
            "contentType(type = 'text/plain'): string"
        );
        let python = |sig: &str| short_signature(sig, SymKind::Method, Some(Lang::Python));
        assert_eq!(
            python("def f(x: int) -> int: return x"),
            "def f(x: int) -> int"
        );
        assert_eq!(python("def g(a=(1, 2)):"), "def g(a=(1, 2))");
        assert_eq!(
            python("def load(path, encoding='utf-8'): return open(path, encoding=encoding)"),
            "def load(path, encoding='utf-8')"
        );
        // Not a function: only the final `;` and the width go.
        let constant = |sig: &str| short_signature(sig, SymKind::Constant, None);
        assert_eq!(constant("const X: &str = \"a\";"), "const X: &str = \"a\"");
        let long = format!("TABLE = [{}]", "1, ".repeat(60));
        let clipped = constant(&long);
        assert!(clipped.len() <= OUTLINE_SIGNATURE_MAX && clipped.ends_with('…'));
        assert!(function(&format!("fn f({})", "a: u8, ".repeat(30))).ends_with('…'));
    }

    #[test]
    fn outline_detail_names() {
        assert_eq!(Detail::parse("names"), Some(Detail::Names));
        assert_eq!(Detail::parse("signatures"), Some(Detail::Signatures));
        assert_eq!(Detail::parse("full"), Some(Detail::Full));
        assert_eq!(Detail::parse("all"), None);
    }
}
