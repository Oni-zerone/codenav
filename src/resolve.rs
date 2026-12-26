//! Node references: what a caller passes as an id, turned into a node. A `<file>::<name>`
//! whose name is defined somewhere else is resolved to that symbol, with a note, or
//! answered with the candidates: the caller does not need a search and a second call.

use anyhow::{Result, bail};

use crate::graph::{EdgeKind, Graph, SymKind};

/// Candidate ids listed by an error.
const MAX_CANDIDATES: usize = 15;
/// Names of a file listed when it lacks the one asked for.
const MAX_CLOSE_NAMES: usize = 5;

/// The node a reference stands for.
#[derive(Debug)]
pub struct Resolved {
    pub node: usize,
    /// Set when the node is not the one the reference spelled out: to show with the answer.
    pub note: Option<String>,
}

/// Accepts an exact id, a file path, a qualified suffix (`Graph::load`) or a bare name.
/// A `<file>::<name>` that matches nothing resolves to the only symbol with that name, or to
/// the only one of them the file uses, with a note; with several, or none, or when the first
/// segment is not a file, the error lists what to pass.
pub fn resolve(g: &Graph, query: &str) -> Result<Resolved> {
    let query = query.trim();
    if query.is_empty() {
        bail!("empty node reference");
    }
    if let Some(&node) = g.by_id.get(query).or(g.by_file.get(query)) {
        return Ok(Resolved { node, note: None });
    }
    let mut cands = named(g, query);
    match cands.len() {
        0 => relocated(g, query),
        1 => Ok(Resolved {
            node: cands[0],
            note: None,
        }),
        _ => {
            cands.sort_by_key(|&i| std::cmp::Reverse(g.degree(i)));
            bail!(
                "`{query}` is ambiguous ({} matches), pass one of these ids:\n{}",
                cands.len(),
                id_list(g, &cands)
            )
        }
    }
}

/// Like `resolve`, for callers with nowhere to show a note: a symbol found under another
/// file is an error that names it.
pub fn strict(g: &Graph, query: &str) -> Result<usize> {
    let found = resolve(g, query)?;
    if found.note.is_some() {
        bail!("{}", did_you_mean(g, query.trim(), &[found.node]));
    }
    Ok(found.node)
}

/// Nodes called `name`: a field only when no symbol is, another case only when none has
/// the case given.
pub fn by_name(g: &Graph, name: &str) -> Vec<usize> {
    let nodes = g
        .by_name
        .get(&name.to_lowercase())
        .cloned()
        .unwrap_or_default();
    likeliest(g, name, nodes)
}

/// Those of `nodes`, all called `name` ignoring the case, a caller most likely means: the
/// symbols rather than the fields (however many types have a field called the same), then
/// the case given rather than another one.
fn likeliest(g: &Graph, name: &str, mut nodes: Vec<usize>) -> Vec<usize> {
    symbols_over_fields(g, &mut nodes);
    if nodes.iter().any(|&i| g.nodes[i].name == name) {
        nodes.retain(|&i| g.nodes[i].name == name);
    }
    nodes
}

/// Drops the fields from `nodes` when there is something else.
fn symbols_over_fields(g: &Graph, nodes: &mut Vec<usize>) {
    if nodes.iter().any(|&i| !g.is_field(i)) {
        nodes.retain(|&i| !g.is_field(i));
    }
}

/// Nodes a bare name, a qualified suffix or the end of a file path stands for.
fn named(g: &Graph, query: &str) -> Vec<usize> {
    let cands = by_name(g, query);
    if !cands.is_empty() {
        return cands;
    }
    let suffix = format!("::{query}");
    (0..g.nodes.len())
        .filter(|&i| {
            let n = &g.nodes[i];
            n.id.ends_with(&suffix) || (n.kind == SymKind::File && n.file.ends_with(query))
        })
        .collect()
}

/// `<place>::<name>` with no such node: the symbol called `name`, wherever it is, when
/// `place` is a file (or empty). Any other `place` is an owner (`Client::run`): the
/// same name under another owner is another symbol, so it is only suggested.
fn relocated(g: &Graph, query: &str) -> Result<Resolved> {
    let Some((place, name)) = query.split_once("::") else {
        bail!("no node matches `{query}`; use search_symbols to find valid ids");
    };
    if query.ends_with("::") {
        bail!("malformed id `{query}`: no name after `::`; pass `<file>::<name>` or a file path");
    }
    let mut cands = candidates(g, place, name);
    match cands[..] {
        [] => bail!("{}", missing(g, query, place, name)),
        [node] if place.is_empty() || is_path(g, place) => Ok(Resolved {
            node,
            note: Some(relocation_note(g, node, place, name)),
        }),
        _ => {
            cands.sort_by_key(|&i| (path_distance(place, &g.nodes[i].file), &g.nodes[i].id));
            bail!("{}", did_you_mean(g, query, &cands))
        }
    }
}

/// The symbols `<place>::<name>` may mean: one when it is clear which. `place` defines
/// some (`inside`) when it is the end of the file's path, or the member is given without its
/// owner: `<file>::run` for `<file>::Server::run`. From the likeliest:
///
/// 1. what `place` defines, when some of it has that very name (`likeliest`);
/// 2. the one node with that very name that `place` uses;
/// 3. the symbols of `place` in another case;
/// 4. the symbols elsewhere (`likeliest`), or the only one of them that `place` uses.
///
/// A field of `place` in another case may have the name by chance: it comes after a symbol
/// that `place` uses and after that very name anywhere.
fn candidates(g: &Graph, place: &str, name: &str) -> Vec<usize> {
    let last = last_segment(name);
    let same_case = |i: usize| g.nodes[i].name == last;
    let (inside, outside): (Vec<usize>, Vec<usize>) = symbols_named(g, name)
        .into_iter()
        .partition(|&i| is_file(place, &g.nodes[i].file));
    let own_name = inside.iter().any(|&i| same_case(i));
    let inside = likeliest(g, last, inside);
    if own_name {
        return inside;
    }
    let used = used_by(g, place, outside.iter().copied().filter(|&i| same_case(i)));
    if used.len() == 1 {
        return used;
    }
    if inside.iter().any(|&i| !g.is_field(i)) {
        return inside;
    }
    let outside = likeliest(g, last, outside);
    let used = used_by(g, place, outside.iter().copied());
    if let [node] = used[..]
        && (inside.is_empty() || !g.is_field(node))
    {
        return used;
    }
    if inside.is_empty() || outside.iter().any(|&i| same_case(i)) {
        return outside;
    }
    inside
}

/// Those of `nodes` that the file `place`, or a symbol in it, calls, references, imports,
/// inherits, reads or writes; the symbols alone when there are fields too. An `ambiguous`
/// edge is no evidence: it is itself a guess among the nodes with that name.
fn used_by(g: &Graph, place: &str, nodes: impl Iterator<Item = usize>) -> Vec<usize> {
    let Some(file) = file_named(g, place) else {
        return Vec::new();
    };
    let mut used: Vec<usize> = nodes
        .filter(|&i| {
            g.in_edges[i].iter().map(|&e| &g.edges[e]).any(|e| {
                e.kind != EdgeKind::Contains && !e.is_ambiguous() && g.nodes[e.from].file == file
            })
        })
        .collect();
    symbols_over_fields(g, &mut used);
    used
}

/// The indexed file `place` names: by its path, or by an end of it no other file has.
fn file_named<'a>(g: &'a Graph, place: &str) -> Option<&'a str> {
    if let Some(&i) = g.by_file.get(place) {
        return Some(&g.nodes[i].file);
    }
    let mut files = g.by_file.keys().filter(|file| is_file(place, file));
    files
        .next()
        .filter(|_| files.next().is_none())
        .map(|file| file.as_str())
}

/// What to tell a caller answered with `node` for `<place>::<name>`: where it is, and
/// whether its name is not the one given to the letter.
fn relocation_note(g: &Graph, node: usize, place: &str, name: &str) -> String {
    let n = &g.nodes[node];
    let mut remarks = Vec::new();
    if !place.is_empty() && !is_file(place, &n.file) {
        remarks.push(format!("not in {place}"));
    }
    if n.name != last_segment(name) {
        remarks.push("its name differs in case".to_string());
    }
    if remarks.is_empty() {
        return format!("resolved to {}", n.id);
    }
    format!("resolved to {} ({})", n.id, remarks.join("; "))
}

/// The name of a symbol without its owners: `run` of `Server::run`.
fn last_segment(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// Whether `place` names `file`: its path, or the end of it from a directory boundary.
fn is_file(place: &str, file: &str) -> bool {
    file.strip_suffix(place)
        .is_some_and(|dirs| !place.is_empty() && (dirs.is_empty() || dirs.ends_with('/')))
}

/// Whether the first segment of an id is a file path rather than the owner of a member:
/// an indexed file, or something with a directory or a file extension.
fn is_path(g: &Graph, place: &str) -> bool {
    g.by_file.contains_key(place)
        || place.contains('/')
        || std::path::Path::new(place).extension().is_some()
}

/// The error that names the symbols a reference may have meant.
fn did_you_mean(g: &Graph, query: &str, cands: &[usize]) -> String {
    let sep = if cands.len() == 1 { " " } else { "\n" };
    format!(
        "no node matches `{query}`; did you mean:{sep}{}",
        id_list(g, cands)
    )
}

/// Symbols (not files) called `name`, which may be qualified (`Server::run`).
fn symbols_named(g: &Graph, name: &str) -> Vec<usize> {
    let last = last_segment(name);
    let suffix = format!("::{name}");
    g.by_name
        .get(&last.to_lowercase())
        .into_iter()
        .flatten()
        .copied()
        .filter(|&i| g.nodes[i].kind != SymKind::File)
        .filter(|&i| last.len() == name.len() || g.nodes[i].id.ends_with(&suffix))
        .collect()
}

/// The error for a name defined nowhere: when `place` is an indexed file, the names it
/// defines that look like the one asked for.
fn missing(g: &Graph, query: &str, place: &str, name: &str) -> String {
    if !g.by_file.contains_key(place) {
        return format!("no node matches `{query}`; use search_symbols to find valid ids");
    }
    let close = close_names(g, place, name);
    if close.is_empty() {
        return format!(
            "`{place}` has no symbol `{name}` and no similar name; file_outline lists what it defines"
        );
    }
    format!(
        "`{place}` has no symbol `{name}`; closest names there: {}",
        close.join(", ")
    )
}

/// Symbols of `file` whose name is close to `name`, closest first, without the file prefix.
fn close_names(g: &Graph, file: &str, name: &str) -> Vec<String> {
    let wanted = last_segment(name).to_lowercase();
    let mut close: Vec<(usize, u32, &str)> = g
        .nodes
        .iter()
        .filter(|n| n.file == file && n.kind != SymKind::File)
        .filter_map(|n| {
            let d = name_distance(&wanted, &n.name.to_lowercase())?;
            let shown = n.id.strip_prefix(file)?.strip_prefix("::")?;
            Some((d, n.line, shown))
        })
        .collect();
    close.sort();
    close.dedup_by_key(|c| c.2);
    close
        .iter()
        .take(MAX_CLOSE_NAMES)
        .map(|c| c.2.to_string())
        .collect()
}

/// How far two lowercase names are, when close enough to be worth suggesting: one
/// contains the other, or at most half the letters differ.
fn name_distance(a: &str, b: &str) -> Option<usize> {
    if a.contains(b) || b.contains(a) {
        return Some(1);
    }
    let d = edit_distance(a, b);
    (d * 2 <= a.chars().count().max(b.chars().count())).then_some(d)
}

/// Levenshtein distance.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let substituted = diagonal + usize::from(ca != cb);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// Steps between two files in the directory tree: 0 the same file, 2 siblings.
fn path_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<&str>, Vec<&str>) = (a.split('/').collect(), b.split('/').collect());
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    a.len() + b.len() - 2 * common
}

fn id_list(g: &Graph, nodes: &[usize]) -> String {
    let ids: Vec<&str> = nodes
        .iter()
        .take(MAX_CANDIDATES)
        .map(|&i| g.nodes[i].id.as_str())
        .collect();
    ids.join("\n")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::graph::{Confidence, Edge, Node};

    /// A graph of files and of the symbols they define, from ids (`a.ts`, `a.ts::f`).
    fn graph(ids: &[&str]) -> Graph {
        let mut g = Graph::new(Path::new("/repo"));
        for (i, id) in ids.iter().enumerate() {
            let (file, name) = id.split_once("::").unwrap_or((id, id));
            g.nodes.push(Node {
                id: (*id).into(),
                kind: if id.contains("::") {
                    SymKind::Function
                } else {
                    SymKind::File
                },
                name: name.rsplit("::").next().unwrap().into(),
                file: file.into(),
                lang: None,
                line: i as u32 + 1,
                end_line: i as u32 + 1,
                signature: String::new(),
                doc: None,
                parent: None,
                community: None,
            });
        }
        g.build_indexes();
        g
    }

    /// Adds an edge between two nodes given by id.
    fn link(g: &mut Graph, from: &str, kind: EdgeKind, to: &str, confidence: Confidence) {
        g.edges.push(Edge {
            from: g.by_id[from],
            to: g.by_id[to],
            kind,
            count: 1,
            confidence,
            line: 1,
            lines: Vec::new(),
        });
        g.build_indexes();
    }

    fn note(g: &Graph, query: &str) -> String {
        resolve(g, query).unwrap().note.unwrap()
    }

    fn error(g: &Graph, query: &str) -> String {
        resolve(g, query).unwrap_err().to_string()
    }

    #[test]
    fn known_references_resolve_without_a_note() {
        let g = graph(&["src/types.ts", "src/use.ts", "src/use.ts::Box::isFixed"]);
        for query in [
            "src/use.ts::Box::isFixed",
            "isFixed",
            "isfixed",
            "Box::isFixed",
        ] {
            let found = resolve(&g, query).unwrap();
            assert_eq!((found.node, found.note), (2, None), "{query}");
        }
        assert_eq!(resolve(&g, "src/types.ts").unwrap().node, 0);
        assert_eq!(resolve(&g, "types.ts").unwrap().node, 0);
        assert_eq!(strict(&g, " isFixed ").unwrap(), 2);
    }

    #[test]
    fn a_name_in_another_file_resolves_with_a_note() {
        let g = graph(&["src/types.ts", "src/use.ts", "src/use.ts::isFixed"]);
        let found = resolve(&g, "src/types.ts::isFixed").unwrap();
        assert_eq!(found.node, 2);
        assert_eq!(
            found.note.as_deref(),
            Some("resolved to src/use.ts::isFixed (not in src/types.ts)")
        );
        // The file does not need to exist.
        let found = resolve(&g, "src/gone.ts::isFixed").unwrap();
        assert_eq!(
            found.note.as_deref(),
            Some("resolved to src/use.ts::isFixed (not in src/gone.ts)")
        );
    }

    #[test]
    fn a_member_without_its_owner_resolves_in_the_file_given() {
        let g = graph(&[
            "a.rs",
            "a.rs::Server::run",
            "b.rs",
            "b.rs::Client::run",
            "b.rs::Proxy::run",
        ]);
        let found = resolve(&g, "a.rs::run").unwrap();
        assert_eq!(found.node, 1);
        assert_eq!(found.note.as_deref(), Some("resolved to a.rs::Server::run"));
        // Several in the file given: only those are candidates.
        assert_eq!(
            error(&g, "b.rs::run"),
            "no node matches `b.rs::run`; did you mean:\nb.rs::Client::run\nb.rs::Proxy::run"
        );
        // A qualified name keeps its owner.
        let found = resolve(&g, "a.rs::Client::run").unwrap();
        assert_eq!(
            found.note.as_deref(),
            Some("resolved to b.rs::Client::run (not in a.rs)")
        );
    }

    #[test]
    fn the_note_names_the_file_given_only_when_the_symbol_is_elsewhere() {
        let g = graph(&["src/types.ts", "src/use.ts", "src/use.ts::isFixed"]);
        // The end of the right file's path, or no file at all: nothing to deny.
        for query in ["use.ts::isFixed", "::isFixed"] {
            let found = resolve(&g, query).unwrap();
            assert_eq!(found.node, 2, "{query}");
            assert_eq!(
                found.note.as_deref(),
                Some("resolved to src/use.ts::isFixed"),
                "{query}"
            );
        }
        // Not a path boundary: another file.
        let found = resolve(&g, "se.ts::isFixed").unwrap();
        assert_eq!(
            found.note.as_deref(),
            Some("resolved to src/use.ts::isFixed (not in se.ts)")
        );
    }

    #[test]
    fn an_owner_that_is_not_a_file_is_only_suggested() {
        let g = graph(&[
            "src/mcp.rs",
            "src/mcp.rs::Server::run_tool",
            "src/output.rs::fit_value",
            "a.rs::Left::load",
            "b.rs::Right::load",
        ]);
        // The method of another type, or of a crate, is not this symbol moved.
        assert_eq!(
            error(&g, "Client::run_tool"),
            "no node matches `Client::run_tool`; did you mean: src/mcp.rs::Server::run_tool"
        );
        assert_eq!(
            error(&g, "serde_json::fit_value"),
            "no node matches `serde_json::fit_value`; did you mean: src/output.rs::fit_value"
        );
        assert_eq!(
            error(&g, "Middle::load"),
            "no node matches `Middle::load`; did you mean:\na.rs::Left::load\nb.rs::Right::load"
        );
        // A directory or an extension makes the first segment a path, indexed or not.
        for place in ["src/mcp.rs", "lib/gone", "gone.rs"] {
            let found = resolve(&g, &format!("{place}::fit_value")).unwrap();
            assert_eq!(found.node, 2, "{place}");
        }
    }

    #[test]
    fn an_id_without_a_name_is_malformed() {
        let g = graph(&["src/types.ts", "src/types.ts::Machine"]);
        for query in ["src/types.ts::", "src/types.ts::Machine::", "::"] {
            assert_eq!(
                error(&g, query),
                format!(
                    "malformed id `{query}`: no name after `::`; pass `<file>::<name>` or a file path"
                )
            );
        }
    }

    #[test]
    fn several_namesakes_are_listed_nearest_first() {
        let g = graph(&[
            "lib/far/deep/c.ts::load",
            "src/app/b.ts::load",
            "src/app/a.ts",
            "src/z.ts::load",
            "src/app/a.ts::other",
        ]);
        assert_eq!(
            error(&g, "src/app/a.ts::load"),
            "no node matches `src/app/a.ts::load`; did you mean:\n\
             src/app/b.ts::load\nsrc/z.ts::load\nlib/far/deep/c.ts::load"
        );
    }

    #[test]
    fn a_file_without_the_name_lists_its_closest_names() {
        let g = graph(&[
            "src/use.ts",
            "src/use.ts::render",
            "src/use.ts::isFree",
            "src/use.ts::isFixed",
            "src/use.ts::Box::fixed",
            "src/other.ts::isFixes",
        ]);
        assert_eq!(
            error(&g, "src/use.ts::isFixd"),
            "`src/use.ts` has no symbol `isFixd`; closest names there: isFixed, isFree, Box::fixed"
        );
        // A name contained in the one asked for (or containing it) is close.
        assert_eq!(
            error(&g, "src/use.ts::fixe"),
            "`src/use.ts` has no symbol `fixe`; closest names there: isFixed, Box::fixed"
        );
        assert_eq!(
            error(&g, "src/use.ts::zzzzzz"),
            "`src/use.ts` has no symbol `zzzzzz` and no similar name; file_outline lists what it defines"
        );
    }

    #[test]
    fn unknown_names_keep_the_plain_error() {
        let g = graph(&["src/use.ts", "src/use.ts::isFixed"]);
        for query in ["nothing", "src/gone.ts::nothing", "Gone::nothing"] {
            assert_eq!(
                error(&g, query),
                format!("no node matches `{query}`; use search_symbols to find valid ids")
            );
        }
        assert_eq!(error(&g, " "), "empty node reference");
    }

    #[test]
    fn several_matches_of_a_bare_name_are_ambiguous() {
        let g = graph(&["a.ts::load", "b.ts::load"]);
        assert_eq!(
            error(&g, "load"),
            "`load` is ambiguous (2 matches), pass one of these ids:\na.ts::load\nb.ts::load"
        );
    }

    #[test]
    fn a_name_in_another_file_is_the_symbol_not_the_field() {
        let mut g = graph(&["a.ts", "b.ts::total", "b.ts::One::total"]);
        g.nodes[2].kind = SymKind::Field;
        assert_eq!(resolve(&g, "a.ts::total").unwrap().node, 1);
        // With no such symbol, the field.
        let mut g = graph(&["a.ts", "b.ts::One::total"]);
        g.nodes[1].kind = SymKind::Field;
        assert_eq!(resolve(&g, "a.ts::total").unwrap().node, 1);
    }

    #[test]
    fn the_case_given_wins_over_another_one() {
        let mut g = graph(&[
            "a.ts::Which",
            "b.ts",
            "c.ts",
            "c.ts::Options",
            "c.ts::Options::which",
        ]);
        g.nodes[4].kind = SymKind::Field;
        for file in ["b.ts", "c.ts"] {
            assert_eq!(
                note(&g, &format!("{file}::Which")),
                format!("resolved to a.ts::Which (not in {file})")
            );
        }
        // The member of the file given, under its very name.
        assert_eq!(note(&g, "c.ts::which"), "resolved to c.ts::Options::which");
        // A bare name too.
        let g = graph(&["a.ts::PoseLayout", "b.ts::poseLayout"]);
        assert_eq!(resolve(&g, "poseLayout").unwrap().node, 1);
        assert_eq!(resolve(&g, "PoseLayout").unwrap().node, 0);
        assert!(error(&g, "poselayout").contains("is ambiguous (2 matches)"));
        assert_eq!(resolve(&g, "c.ts::poseLayout").unwrap().node, 1);
    }

    #[test]
    fn a_bare_name_is_a_symbol_in_another_case_before_a_field() {
        let mut g = graph(&["a.ts::Which", "b.ts::One::which", "c.ts::Two::which"]);
        g.nodes[1].kind = SymKind::Field;
        g.nodes[2].kind = SymKind::Field;
        assert_eq!(resolve(&g, "which").unwrap().node, 0);
    }

    #[test]
    fn a_name_the_file_defines_is_not_looked_for_elsewhere() {
        let mut g = graph(&[
            "b.ts::B::which",
            "c.ts",
            "c.ts::Which",
            "c.ts::Options::which",
        ]);
        g.nodes[0].kind = SymKind::Field;
        g.nodes[3].kind = SymKind::Field;
        let id = "b.ts::B::which";
        link(&mut g, "c.ts", EdgeKind::Reads, id, Confidence::Exact);
        assert_eq!(
            note(&g, "c.ts::which"),
            "resolved to c.ts::Which (its name differs in case)"
        );
    }

    #[test]
    fn a_symbol_the_file_uses_wins_over_its_field_in_another_case() {
        let mut g = graph(&[
            "a.ts::Which",
            "c.ts",
            "c.ts::Options",
            "c.ts::Options::which",
        ]);
        g.nodes[3].kind = SymKind::Field;
        let field = "resolved to c.ts::Options::which (its name differs in case)";
        assert_eq!(note(&g, "c.ts::WHICH"), field);
        link(
            &mut g,
            "c.ts::Options",
            EdgeKind::References,
            "a.ts::Which",
            Confidence::Ambiguous,
        );
        assert_eq!(note(&g, "c.ts::WHICH"), field, "a guess proves nothing");
        g.edges[0].confidence = Confidence::Inferred;
        assert_eq!(
            note(&g, "c.ts::WHICH"),
            "resolved to a.ts::Which (not in c.ts; its name differs in case)"
        );
        // A symbol of the file itself stays first.
        g.nodes[3].kind = SymKind::Method;
        assert_eq!(note(&g, "c.ts::WHICH"), field);
    }

    #[test]
    fn among_namesakes_the_one_the_file_uses_is_meant() {
        let mut g = graph(&[
            "src/a.ts::load",
            "src/b.ts::load",
            "src/c.ts",
            "src/c.ts::run",
            "src/d.ts::Box::load",
        ]);
        g.nodes[4].kind = SymKind::Field;
        let suggested = "no node matches `src/c.ts::load`; did you mean:\n\
                         src/a.ts::load\nsrc/b.ts::load";
        assert_eq!(error(&g, "src/c.ts::load"), suggested);
        let mut use_from_c = |to: &str, kind, confidence| {
            link(&mut g, "src/c.ts::run", kind, to, confidence);
            (
                resolve(&g, "src/c.ts::load").map(|found| found.note.unwrap()),
                resolve(&g, "c.ts::load").map(|found| found.node),
            )
        };
        // A guess decides nothing, alone or against a surer link.
        let (full, _) = use_from_c("src/b.ts::load", EdgeKind::Calls, Confidence::Ambiguous);
        assert_eq!(full.unwrap_err().to_string(), suggested);
        let (full, tail) = use_from_c("src/a.ts::load", EdgeKind::Calls, Confidence::Inferred);
        assert_eq!(
            full.unwrap(),
            "resolved to src/a.ts::load (not in src/c.ts)"
        );
        assert_eq!(tail.unwrap(), 0, "the file by the end of its path");
        // A field used too does not compete with the symbol.
        let (full, _) = use_from_c("src/d.ts::Box::load", EdgeKind::Reads, Confidence::Exact);
        assert!(full.unwrap().contains("src/a.ts::load"));
        // Two of them used: which one is not known.
        let (full, _) = use_from_c("src/b.ts::load", EdgeKind::References, Confidence::Exact);
        assert_eq!(full.unwrap_err().to_string(), suggested);
    }

    #[test]
    fn a_field_the_file_reads_is_meant_when_it_uses_no_symbol_called_so() {
        let mut g = graph(&["a.ts::Box::total", "b.ts::total", "c.ts"]);
        g.nodes[0].kind = SymKind::Field;
        assert_eq!(resolve(&g, "c.ts::total").unwrap().node, 1);
        link(
            &mut g,
            "c.ts",
            EdgeKind::Reads,
            "a.ts::Box::total",
            Confidence::Exact,
        );
        assert_eq!(resolve(&g, "c.ts::total").unwrap().node, 0);
    }

    #[test]
    fn a_file_using_one_of_its_own_namesakes_does_not_choose_it() {
        let mut g = graph(&["b.rs", "b.rs::Client::run", "b.rs::Proxy::run"]);
        link(
            &mut g,
            "b.rs",
            EdgeKind::Calls,
            "b.rs::Client::run",
            Confidence::Exact,
        );
        assert!(error(&g, "b.rs::run").contains("did you mean:"));
    }

    #[test]
    fn the_files_own_symbol_in_another_case_wins_over_what_it_does_not_use() {
        let own = "resolved to c.ts::Load (its name differs in case)";
        let one = &["c.ts", "c.ts::Load", "a.ts::load"][..];
        let two = &["c.ts", "c.ts::Load", "a.ts::load", "b.ts::load"][..];
        for ids in [one, two] {
            let mut g = graph(ids);
            assert_eq!(note(&g, "c.ts::load"), own);
            // Fields elsewhere under that very name change nothing.
            for i in 2..ids.len() {
                g.nodes[i].kind = SymKind::Field;
            }
            assert_eq!(note(&g, "c.ts::load"), own);
            // The one it uses is meant.
            link(
                &mut g,
                "c.ts",
                EdgeKind::Reads,
                "a.ts::load",
                Confidence::Exact,
            );
            let used = "resolved to a.ts::load (not in c.ts)";
            assert_eq!(note(&g, "c.ts::load"), used);
            g.nodes[2].kind = SymKind::Function;
            assert_eq!(note(&g, "c.ts::load"), used);
        }
        // Two of them used: which one is not known.
        let mut g = graph(two);
        for id in ["a.ts::load", "b.ts::load"] {
            link(&mut g, "c.ts", EdgeKind::Calls, id, Confidence::Exact);
        }
        assert_eq!(note(&g, "c.ts::load"), own);
        // A field in another case has the name by chance.
        let mut g = graph(two);
        g.nodes[1].kind = SymKind::Field;
        assert_eq!(
            error(&g, "c.ts::load"),
            "no node matches `c.ts::load`; did you mean:\na.ts::load\nb.ts::load"
        );
    }

    #[test]
    fn fields_elsewhere_do_not_hide_a_symbol_in_another_case() {
        // `Load` is defined in a.ts alone, one or two other files have a field `load`.
        let ids = ["c.ts", "a.ts::Load", "d.ts::Box::load", "e.ts::Bag::load"];
        for count in [3, 4] {
            let mut g = graph(&ids[..count]);
            for i in 2..count {
                g.nodes[i].kind = SymKind::Field;
            }
            let found = "resolved to a.ts::Load (not in c.ts; its name differs in case)";
            assert_eq!(note(&g, "c.ts::load"), found);
            link(
                &mut g,
                "c.ts",
                EdgeKind::Calls,
                "a.ts::Load",
                Confidence::Exact,
            );
            assert_eq!(note(&g, "c.ts::load"), found);
        }
    }

    #[test]
    fn strict_names_the_relocated_symbol_instead_of_resolving() {
        let g = graph(&["src/types.ts", "src/use.ts::isFixed"]);
        assert_eq!(
            strict(&g, "src/types.ts::isFixed").unwrap_err().to_string(),
            "no node matches `src/types.ts::isFixed`; did you mean: src/use.ts::isFixed"
        );
    }

    #[test]
    fn distances() {
        assert_eq!(edit_distance("isfixd", "isfixed"), 1);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(path_distance("src/a.ts", "src/a.ts"), 0);
        assert_eq!(path_distance("src/a.ts", "src/b.ts"), 2);
        assert_eq!(path_distance("src/app/a.ts", "lib/c.ts"), 5);
    }
}
