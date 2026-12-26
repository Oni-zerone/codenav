//! `codenav uses`: where some symbols or fields are used, one line per use with its code,
//! for the shell. The uses are those of the graph and the imports (`usages::uses_of`), so
//! comments, re-exports and other symbols with the same name are not among them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use tree_sitter::Tree;

use crate::extract::{self, NamePlace, Named};
use crate::graph::{Confidence, EdgeKind, Graph, Node, SymKind};
use crate::import_uses::{ImportingFiles, imports_of, is_top_level};
use crate::lang::Lang;
use crate::query;
use crate::resolve;
use crate::tests_for;
use crate::usages::{self, Group};

/// Uses listed for each name when no limit is given.
pub const DEFAULT_LIMIT: usize = 50;

/// Characters of code shown on a line.
const CODE_WIDTH: usize = 160;
/// Characters kept before the name in a line cut at the start.
const CODE_BEFORE_NAME: usize = 60;

pub struct Options {
    /// Also list the uses in tests.
    pub tests: bool,
    /// Uses listed for each name.
    pub limit: usize,
}

pub struct Answer {
    pub text: String,
    /// At least one name stands for a node of the graph.
    pub resolved: bool,
}

/// The uses of each of `names` (names, ids or fields, as `get_symbol` takes them), in the
/// order given: a block of lines per name, separated by an empty one. A name that is
/// unknown or ambiguous has its error as the block.
pub fn uses(g: &Graph, root: &Path, names: &[String], options: &Options) -> Answer {
    let mut sources = Sources::new(root);
    let mut resolved = false;
    let mut blocks = Vec::new();
    for name in names {
        blocks.push(match resolve::resolve(g, name) {
            Ok(found) => {
                resolved = true;
                let note = found.note.map(|n| format!("note: {n}\n"));
                note.unwrap_or_default() + &block(g, &mut sources, found.node, options)
            }
            Err(e) => format!("{}\n", unresolved(g, root, name.trim(), &e)),
        });
    }
    Answer {
        text: blocks.join("\n"),
        resolved,
    }
}

/// Why `name` stands for no node, and where else it is used, if it is.
fn unresolved(g: &Graph, root: &Path, name: &str, error: &anyhow::Error) -> String {
    let known = !resolve::by_name(g, name).is_empty();
    match (!known)
        .then(|| usages::pointer(g, root, &[name]))
        .flatten()
    {
        Some(pointer) => format!("{error}; {pointer}"),
        None => error.to_string(),
    }
}

/// The lines using a node, by file and line, with how sure each one is.
type UseLines<'g> = BTreeMap<(&'g str, u32), Confidence>;

/// The uses of a node, split into what is shown and what is not.
struct Uses<'g> {
    lines: UseLines<'g>,
    /// Nodes using it from a line the graph does not know.
    unplaced: BTreeSet<usize>,
    /// Lines left out because they are in tests.
    in_tests: usize,
}

impl Uses<'_> {
    /// No use at all, not even one left out.
    fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.unplaced.is_empty() && self.in_tests == 0
    }
}

fn block(g: &Graph, sources: &mut Sources, node: usize, options: &Options) -> String {
    let n = &g.nodes[node];
    // A file or a package has no line of definition.
    let definition =
        (!matches!(n.kind, SymKind::File | SymKind::External)).then(|| sources.definition(n));
    let uses = find(g, sources, node, definition, options.tests);
    let mut out = format!("{}: {}\n", n.id, summary(&uses));
    if let Some(line) = definition {
        out += &format!("{}  [definition]\n", sources.show(&n.file, line, &n.name));
    }
    let shown = options.limit.min(uses.lines.len());
    for (&(file, line), confidence) in uses.lines.iter().take(shown) {
        out += &sources.show_use(g, node, file, line);
        if let Some(label) = confidence.label() {
            out += &format!("  [{label}]");
        }
        out.push('\n');
    }
    for &user in &uses.unplaced {
        out += &format!("{}: line not known\n", g.nodes[user].id);
    }
    if shown < uses.lines.len() {
        let files: BTreeSet<&str> = uses.lines.keys().skip(shown).map(|k| k.0).collect();
        out += &format!(
            "… {} in {}: --limit {} shows all\n",
            count(uses.lines.len() - shown, "more use"),
            count(files.len(), "file"),
            uses.lines.len()
        );
    }
    if g.is_field(node) {
        let unattributed = usages::unattributed(g, sources.root, node);
        if unattributed > 0 {
            out += &format!(
                "note: {} of \"{}\" with no known owner, maybe of this field: codenav tool find_usages '{}'\n",
                count(unattributed, "use"),
                n.name,
                serde_json::json!({ "of": n.id })
            );
        }
    } else if definition.is_some() && uses.is_empty() {
        out += &format!("note: {}\n", usages::NOT_LINKED);
    }
    out
}

/// `3 uses in 2 files (1 in tests left out)`.
fn summary(uses: &Uses) -> String {
    let files: BTreeSet<&str> = uses.lines.keys().map(|k| k.0).collect();
    let mut text = match uses.lines.len() + uses.unplaced.len() {
        0 => "no uses found".to_string(),
        n => format!("{} in {}", count(n, "use"), count(files.len(), "file")),
    };
    if uses.in_tests > 0 {
        text += &format!(" ({} in tests left out)", uses.in_tests);
    }
    text
}

/// `1 use`, `2 uses`.
fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The lines using `node`, one per line of code however many uses it has, without the one
/// of its `definition`, if it has one.
fn find<'g>(
    g: &'g Graph,
    sources: &mut Sources,
    node: usize,
    definition: Option<u32>,
    tests: bool,
) -> Uses<'g> {
    let n = &g.nodes[node];
    let mut found = Uses {
        lines: BTreeMap::new(),
        unplaced: BTreeSet::new(),
        in_tests: 0,
    };
    let mut in_tests = BTreeSet::new();
    for group in usages::uses_of(g, &sources.importing, node) {
        let user = &g.nodes[group.node];
        let is_test = !tests && tests_for::is_test_node(g, group.node);
        if group.lines.is_empty() && !is_test {
            found.unplaced.insert(group.node);
        }
        let lines = if group.is_call() {
            sources.calls(g, node, &group)
        } else {
            group.lines.clone()
        };
        for line in lines {
            let place = (user.file.as_str(), line);
            if definition.is_some_and(|l| place == (n.file.as_str(), l)) {
                continue;
            }
            if is_test {
                in_tests.insert(place);
            } else {
                let known = found.lines.entry(place).or_insert(group.confidence());
                *known = (*known).max(group.confidence());
            }
        }
    }
    found.in_tests = in_tests.len();
    found
}

/// The calls that may be of a node in the expressions starting at a line.
struct CallsFrom {
    start: u32,
    /// How many are by its name alone, or an alias: those have it on that line.
    bare: usize,
    /// The lines of those of a member with its name.
    members: Vec<u32>,
}

impl CallsFrom {
    /// At least one: the graph has a call there. `are_bare` when all of the graph's are.
    fn lines(&self, are_bare: bool) -> Vec<u32> {
        let bare = (self.bare > 0).then_some(self.start);
        let members = self.members.iter().copied();
        let mut lines: Vec<u32> = members.filter(|_| !(are_bare && bare.is_some())).collect();
        lines.extend(bare);
        if lines.is_empty() {
            lines.push(self.start);
        }
        lines
    }
}

/// Whether `node` is called by its name alone, or as a member of its module only.
fn is_free(g: &Graph, node: usize) -> bool {
    g.nodes[node].kind != SymKind::Method && is_top_level(g, node)
}

/// Whether `user` also calls another node with the name of `node`.
fn calls_namesake(g: &Graph, user: usize, node: usize) -> bool {
    let mut calls = g.out_edges[user].iter().map(|&e| &g.edges[e]);
    calls.any(|e| {
        e.kind == EdgeKind::Calls && e.to != node && g.nodes[e.to].name == g.nodes[node].name
    })
}

/// The files of the repository read so far, by line; empty when unreadable.
struct Sources<'a> {
    root: &'a Path,
    files: HashMap<String, Vec<String>>,
    /// Those parsed; `None` when they cannot be.
    parsed: HashMap<String, Option<Parsed>>,
    importing: ImportingFiles<'a>,
    /// The other names of a node, by the file importing it so.
    aliases: HashMap<usize, HashMap<String, Vec<String>>>,
}

struct Parsed {
    source: String,
    lang: Lang,
    tree: Tree,
}

impl<'a> Sources<'a> {
    fn new(root: &'a Path) -> Self {
        Sources {
            root,
            files: HashMap::new(),
            parsed: HashMap::new(),
            importing: ImportingFiles::new(root),
            aliases: HashMap::new(),
        }
    }

    fn lines(&mut self, file: &str) -> &[String] {
        if !self.files.contains_key(file) {
            let text = query::read_source(self.root, file).unwrap_or_default();
            let lines = text.lines().map(str::to_string).collect();
            self.files.insert(file.to_string(), lines);
        }
        &self.files[file]
    }

    /// The line of the name in the definition of `node`.
    fn definition(&mut self, node: &Node) -> u32 {
        if !self.is_below(node, &node.name, node.line) {
            return node.line;
        }
        let places = self.places(&node.file, &node.name, node.line, Named::Definition);
        places.first().map_or(node.line, |place| place.line)
    }

    /// The lines of the `calls` of `node`. The graph has those their expressions start at: a
    /// chain may have several calls, some lines below, not always of the same owner.
    fn calls(&mut self, g: &Graph, node: usize, calls: &Group) -> Vec<u32> {
        let user = &g.nodes[calls.node];
        let starts = calls.lines.iter();
        let found: Vec<CallsFrom> = starts
            .map(|&start| self.calls_from(g, node, user, start))
            .collect();
        // `run()⏎.then()⏎.run()`: with one call in the graph, the other is of something else.
        let bare: usize = found.iter().map(|calls| calls.bare).sum();
        let are_bare = is_free(g, node)
            && !calls_namesake(g, calls.node, node)
            && bare >= calls.count as usize;
        found
            .iter()
            .flat_map(|calls| calls.lines(are_bare))
            .collect()
    }

    /// The calls that may be of `node` in the expressions of `user` starting at `start`.
    fn calls_from(&mut self, g: &Graph, node: usize, user: &Node, start: u32) -> CallsFrom {
        let name = &g.nodes[node].name;
        let mut calls = CallsFrom {
            start,
            bare: 0,
            members: Vec::new(),
        };
        if !self.is_below(user, name, start) {
            // The one the graph has.
            calls.bare = 1;
            return calls;
        }
        let is_free = is_free(g, node);
        for place in self.places(&user.file, name, start, Named::Call) {
            match place.qualifier {
                None => calls.bare += 1,
                // A function is a member of its module, not of a value: `far().far()`.
                Some(on) if is_free && on.contains(['(', '[']) => {}
                Some(_) => calls.members.push(place.line),
            }
        }
        for alias in self.aliases(g, node, &user.file) {
            let places = self.places(&user.file, &alias, start, Named::Call);
            calls.bare += places.iter().filter(|p| p.qualifier.is_none()).count();
        }
        calls
    }

    /// The other names `file` imports `node` with: its own aliases, those of the re-exports
    /// it imports from, the one it gives to a default export.
    fn aliases(&mut self, g: &Graph, node: usize, file: &str) -> Vec<String> {
        let importing = &self.importing;
        let aliases = self.aliases.entry(node).or_insert_with(|| {
            let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
            for import in imports_of(g, importing, node) {
                if let Some(local) = import.local.filter(|l| *l != g.nodes[node].name) {
                    let file = g.nodes[import.file].file.clone();
                    aliases.entry(file).or_default().push(local);
                }
            }
            aliases
        });
        aliases.get(file).cloned().unwrap_or_default()
    }

    /// Whether `name` is in the lines of the node `inside` after `start`: files are only
    /// parsed when what starts there may have it on another line.
    fn is_below(&mut self, inside: &Node, name: &str, start: u32) -> bool {
        let below = start as usize..inside.end_line as usize;
        let lines = self.lines(&inside.file).get(below);
        lines.is_some_and(|l| l.iter().any(|l| l.contains(name)))
    }

    /// `extract::name_places` in `file`; none when it cannot be parsed.
    fn places(&mut self, file: &str, name: &str, start: u32, what: Named) -> Vec<NamePlace> {
        let found = self.parsed(file).and_then(|p| {
            extract::name_places(&p.tree, p.lang, p.source.as_bytes(), name, start, what).ok()
        });
        found.unwrap_or_default()
    }

    fn parsed(&mut self, file: &str) -> Option<&Parsed> {
        if !self.parsed.contains_key(file) {
            let source = self.lines(file).join("\n");
            let parsed = Lang::from_path(Path::new(file)).and_then(|lang| {
                let tree = extract::parse(file, lang, source.as_bytes()).ok()?;
                Some(Parsed { source, lang, tree })
            });
            self.parsed.insert(file.to_string(), parsed);
        }
        self.parsed[file].as_ref()
    }

    /// A line using `node`, as `show` gives it.
    fn show_use(&mut self, g: &Graph, node: usize, file: &str, line: u32) -> String {
        let name = &g.nodes[node].name;
        let code = self.line(file, line);
        // A line to cut that uses the name under an alias is cut around that.
        let alias = if code.len() > CODE_WIDTH && position_of(&code, name).is_none() {
            let mut aliases = self.aliases(g, node, file).into_iter();
            aliases.find(|a| position_of(&code, a).is_some())
        } else {
            None
        };
        self.show(file, line, alias.as_ref().unwrap_or(name))
    }

    /// `file:line: code`, with the code cut around `name`.
    fn show(&mut self, file: &str, line: u32, name: &str) -> String {
        let code = excerpt(&self.line(file, line), name);
        format!("{file}:{line}: {code}").trim_end().to_string()
    }

    fn line(&mut self, file: &str, line: u32) -> String {
        let code = self.lines(file).get(line as usize - 1).cloned();
        code.unwrap_or_default()
    }
}

/// Where `name` is in `text` as a whole word.
fn position_of(text: &str, name: &str) -> Option<usize> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(name)
        .find(|&(at, _)| {
            !text[..at].ends_with(is_word) && !text[at + name.len()..].starts_with(is_word)
        })
        .map(|(at, _)| at)
}

/// A line of code without its indentation, cut to `CODE_WIDTH` characters around `name`.
fn excerpt(line: &str, name: &str) -> String {
    let line = line.trim();
    let length = line.chars().count();
    if length <= CODE_WIDTH {
        return line.to_string();
    }
    let name_at = position_of(line, name).map_or(0, |at| line[..at].chars().count());
    let start = if name_at + name.chars().count() <= CODE_WIDTH {
        0
    } else {
        name_at.saturating_sub(CODE_BEFORE_NAME)
    };
    let shown: String = line.chars().skip(start).take(CODE_WIDTH).collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if start + CODE_WIDTH < length {
        "…"
    } else {
        ""
    };
    format!("{before}{shown}{after}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found_as_whole_words() {
        assert_eq!(position_of("farther(far)", "far"), Some(8));
        assert_eq!(position_of("$far + far_ + afar", "far"), None);
        assert_eq!(position_of("è.far", "far"), Some(3));
    }

    #[test]
    fn long_lines_are_cut_around_the_name() {
        assert_eq!(excerpt("  far(1); ", "far"), "far(1);");
        let start = excerpt(&format!("far({})", "x".repeat(500)), "far");
        assert!(start.starts_with("far(x") && start.ends_with("x…"));
        assert_eq!(start.chars().count(), CODE_WIDTH + 1);
        let middle = excerpt(
            &format!("{} far({})", "é".repeat(500), "x".repeat(500)),
            "far",
        );
        assert!(middle.starts_with("…é") && middle.ends_with("x…"));
        assert!(middle.contains(" far(x"), "{middle}");
    }

    #[test]
    fn files_outside_the_repository_are_not_read() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources = Sources::new(&root);
        assert_eq!(
            sources.show("../Cargo.toml", 1, "package"),
            "../Cargo.toml:1:"
        );
        assert!(sources.show("lib.rs", 1, "codenav").contains("codenav"));
    }
}
