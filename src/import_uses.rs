//! Where a symbol is imported by name. The import edges of the graph link files: the
//! statements behind them are read from the files, for the ones that name the symbol.
//!
//! A re-export (`export … from`, `export { … }` of an imported name, `pub use`, an import in
//! `__init__.py`) is not a use, but the files importing the symbol from there are followed
//! too, by the name it has there (`export { far as g }`).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rayon::prelude::*;
use tree_sitter::{Node, Tree};

use crate::extract;
use crate::graph::{Confidence, Edge, EdgeKind, Graph, SymKind};
use crate::js_modules::{DEFAULT, ExportSource, JsModule, js_module};
use crate::lang::Lang;
use crate::query;

/// The importing files read for one answer: symbols with the same name are often imported by
/// the same files, which are read and parsed once.
pub(crate) struct ImportingFiles<'a> {
    root: &'a Path,
    files: Mutex<HashMap<String, Arc<ImportingFile>>>,
}

#[derive(Default)]
struct ImportingFile {
    source: OnceLock<Option<String>>,
    tree: OnceLock<Option<Tree>>,
}

impl<'a> ImportingFiles<'a> {
    pub fn new(root: &'a Path) -> Self {
        ImportingFiles {
            root,
            files: Mutex::default(),
        }
    }

    fn get(&self, file: &str) -> Arc<ImportingFile> {
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        files.entry(file.to_string()).or_default().clone()
    }
}

impl ImportingFile {
    fn source(&self, root: &Path, file: &str) -> Option<&str> {
        let source = self
            .source
            .get_or_init(|| query::read_source(root, file).ok());
        source.as_deref()
    }

    fn tree(&self, file: &str, lang: Lang, source: &str) -> Option<&Tree> {
        let parse = || extract::parse(file, lang, source.as_bytes()).ok();
        self.tree.get_or_init(parse).as_ref()
    }
}

/// A place where a symbol is imported.
pub(crate) struct ImportUse {
    /// The file node.
    pub file: usize,
    /// The line of the name, not of the statement.
    pub line: u32,
    /// What the file calls it, when known.
    pub local: Option<String>,
    pub confidence: Confidence,
}

/// What a statement does with the name searched.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Imported,
    /// The default import of a JS/TS module, given this name (the module may call it so
    /// too) or any when it is the default export that is searched.
    Default,
    PassedOn,
    /// `export * from`, `pub use m::*`: everything, so the name too.
    AllPassedOn,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Mention {
    role: Role,
    line: u32,
    /// The line the statement starts at, the one its import edge has.
    statement: u32,
    /// The name it has from there on, for this file or for those it is passed on to.
    /// `None`: the same.
    given: Option<String>,
}

/// The imports of `symbol`, a top-level one: only those are imported by name.
pub(crate) fn imports_of(g: &Graph, files: &ImportingFiles, symbol: usize) -> Vec<ImportUse> {
    let name = g.nodes[symbol].name.as_str();
    let Some(home) = g.file_of(symbol).filter(|_| is_top_level(g, symbol)) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // The file defining the symbol, then those passing it on, with the name it has there.
    let others = other_exported_names(g, files, home, name).unwrap_or_default();
    let names = std::iter::once(name.to_string()).chain(others);
    let mut sources: Vec<(usize, String)> = names.map(|n| (home, n)).collect();
    let mut seen: HashSet<(usize, String)> = sources.iter().cloned().collect();
    while let Some((source, name)) = sources.pop() {
        for (edge, mention) in mentions_of(g, files, source, &name) {
            let confidence = match mention.role {
                Role::Imported => Confidence::Exact,
                Role::Default
                    if name != DEFAULT
                        && !may_export_as_default(g, files, source, &name, &mut Vec::new()) =>
                {
                    continue;
                }
                Role::Default => Confidence::Inferred,
                Role::AllPassedOn if declares(g, edge.from, &name) => continue,
                Role::PassedOn | Role::AllPassedOn => {
                    let passed = (edge.from, mention.given.unwrap_or_else(|| name.clone()));
                    if seen.insert(passed.clone()) {
                        sources.push(passed);
                    }
                    continue;
                }
            };
            let namesake = imports_a_namesake(g, edge, &name, mention.statement);
            found.push(ImportUse {
                file: edge.from,
                line: mention.line,
                local: mention.given,
                confidence: if namesake {
                    Confidence::Ambiguous
                } else {
                    confidence
                },
            });
        }
    }
    found
}

/// The other names the JS/TS file node `home` exports its symbol `name` with: `export
/// default far`, `export { far as g }`.
fn other_exported_names(
    g: &Graph,
    files: &ImportingFiles,
    home: usize,
    name: &str,
) -> Option<Vec<String>> {
    let file = &g.nodes[home].file;
    let read = files.get(file);
    let source = read.source(files.root, file)?;
    // Most files have none: skip them before parsing.
    if !source.contains(&format!("{name} as ")) && !may_be_default(source, name) {
        return None;
    }
    let module = module_of(g, files, home)?;
    let others = module.exports.into_iter().filter(
        |e| matches!(&e.source, ExportSource::Own(Some(own)) if own == name && e.name != name),
    );
    Some(others.map(|e| e.name).collect())
}

/// Whether what the file node `file` calls `name` may be its default export: not when that
/// is known to be another. `seen` has the files that passed it on.
fn may_export_as_default(
    g: &Graph,
    files: &ImportingFiles,
    file: usize,
    name: &str,
    seen: &mut Vec<usize>,
) -> bool {
    if seen.contains(&file) {
        return false;
    }
    seen.push(file);
    let Some(module) = module_of(g, files, file) else {
        return true;
    };
    let exports = module.exports.iter().filter(|e| e.name == DEFAULT);
    let defaults: Vec<&ExportSource> = exports.map(|e| &e.source).collect();
    let is_default_import = |local: &str| {
        let mut imports = module.imports.iter();
        imports.any(|i| i.local == local && i.name == DEFAULT)
    };
    // CommonJS, or a default import that is an error.
    defaults.is_empty()
        || defaults.into_iter().any(|export| match export {
            ExportSource::Own(None) => true,
            ExportSource::Own(Some(own)) if own == name => true,
            ExportSource::Own(Some(own)) if !is_default_import(own) => false,
            ExportSource::From { name, .. } if name != DEFAULT => false,
            // The default export of another file.
            _ => {
                let origins = origins_of_default(g, files, file);
                origins.is_empty()
                    || origins
                        .into_iter()
                        .any(|origin| may_export_as_default(g, files, origin, name, seen))
            }
        })
}

/// The file nodes whose default export `file` passes on as its own.
fn origins_of_default(g: &Graph, files: &ImportingFiles, file: usize) -> Vec<usize> {
    let node = &g.nodes[file];
    let passes_on = |edge: &&Edge| {
        let mentions = node
            .lang
            .and_then(|lang| mentions_in(files, &node.file, lang, &edge.lines, DEFAULT));
        let mut mentions = mentions.into_iter().flatten();
        mentions.any(|m| m.role == Role::PassedOn && m.given.as_deref() == Some(DEFAULT))
    };
    g.out_edges[file]
        .iter()
        .map(|&e| &g.edges[e])
        .filter(|e| e.kind == EdgeKind::Imports)
        .filter(passes_on)
        .map(|e| e.to)
        .collect()
}

/// What the file node `file` imports and exports, if it is a JS/TS one.
fn module_of(g: &Graph, files: &ImportingFiles, file: usize) -> Option<JsModule> {
    let node = &g.nodes[file];
    let is_js = |l: &Lang| l.family() == Lang::JavaScript.family();
    let lang = node.lang.filter(is_js)?;
    let read = files.get(&node.file);
    let source = read.source(files.root, &node.file)?;
    let tree = read.tree(&node.file, lang, source)?;
    Some(js_module(tree, source.as_bytes()))
}

/// Whether the text has `name` soon after a `default`: `default far`, `default async function
/// far`.
fn may_be_default(source: &str, name: &str) -> bool {
    source.split(DEFAULT).skip(1).any(|after| {
        let mut words = after.split_whitespace().take(4);
        words.any(|w| w.trim_start_matches('*').starts_with(name))
    })
}

pub(crate) fn is_top_level(g: &Graph, i: usize) -> bool {
    let n = &g.nodes[i];
    !matches!(n.kind, SymKind::File | SymKind::External | SymKind::Field)
        && n.parent.is_none_or(|p| g.nodes[p].kind == SymKind::File)
}

/// Whether the file node `file` has a top-level symbol called `name`.
fn declares(g: &Graph, file: usize, name: &str) -> bool {
    g.by_id
        .contains_key(&format!("{}::{name}", g.nodes[file].file))
}

/// Whether the statement at `line` also imports from another file with a symbol called so:
/// `use crate::{a::X, b::name}`, where `a` has a `name` too.
fn imports_a_namesake(g: &Graph, edge: &Edge, name: &str, line: u32) -> bool {
    g.out_edges[edge.from].iter().any(|&e| {
        let other = &g.edges[e];
        other.kind == EdgeKind::Imports
            && other.to != edge.to
            && other.lines.contains(&line)
            && declares(g, other.to, name)
    })
}

/// The mentions of `name` in the statements importing the file `source`, with their edge.
fn mentions_of<'g>(
    g: &'g Graph,
    files: &ImportingFiles,
    source: usize,
    name: &str,
) -> Vec<(&'g Edge, Mention)> {
    let edges: Vec<&Edge> = g.in_edges[source]
        .iter()
        .map(|&e| &g.edges[e])
        .filter(|e| e.kind == EdgeKind::Imports)
        .collect();
    edges
        .par_iter()
        .flat_map_iter(|&edge| {
            let file = &g.nodes[edge.from];
            let mentions = file
                .lang
                .and_then(|lang| mentions_in(files, &file.file, lang, &edge.lines, name));
            mentions
                .unwrap_or_default()
                .into_iter()
                .map(move |m| (edge, m))
        })
        .collect()
}

/// The mentions of `name` in the import statements starting at `lines` of a file.
fn mentions_in(
    files: &ImportingFiles,
    file: &str,
    lang: Lang,
    lines: &[u32],
    name: &str,
) -> Option<Vec<Mention>> {
    let read = files.get(file);
    let source = read.source(files.root, file)?;
    // Most importing files do not name the symbol, nor pass everything on (`*`, on any line
    // of a statement): skip them before parsing. A default import does not say `default`.
    if name != DEFAULT && !source.contains(name) && !source.contains('*') {
        return None;
    }
    let tree = read.tree(file, lang, source)?;
    let mut reader = Reader {
        source: source.as_bytes(),
        name,
        is_package: file.rsplit('/').next() == Some("__init__.py"),
        statement: 0,
        locals: Vec::new(),
        mentions: Vec::new(),
    };
    reader.visit(tree.root_node(), lines);
    reader.js_local_exports(tree.root_node());
    Some(reader.mentions)
}

/// Reads the mentions of a name in import statements.
struct Reader<'a> {
    source: &'a [u8],
    name: &'a str,
    /// A Python `__init__.py`, whose imports are what the package exports.
    is_package: bool,
    /// The line of the statement being read.
    statement: u32,
    /// What the JS/TS imports read so far call the name in this file: itself or an alias.
    locals: Vec<&'a str>,
    mentions: Vec<Mention>,
}

impl Reader<'_> {
    /// Reads the statements starting at `lines` inside `node`.
    fn visit(&mut self, node: Node, lines: &[u32]) {
        let (start, end) = (first_line(node), node.end_position().row as u32 + 1);
        if !lines.iter().any(|&l| start <= l && l <= end) {
            return;
        }
        if lines.contains(&start) {
            self.statement = start;
            match node.kind() {
                "import_statement" => return self.js_import(node),
                "export_statement" if node.child_by_field_name("source").is_some() => {
                    return self.js_reexport(node);
                }
                "call_expression" => self.js_require(node),
                "import_from_statement" => return self.python_import(node),
                "use_declaration" => return self.rust_use(node),
                _ => {}
            }
        }
        for child in children(node) {
            self.visit(child, lines);
        }
    }

    /// Adds a mention at `node`, with the name `given` to it there.
    fn add(&mut self, role: Role, node: Node, given: Option<Node>) {
        let given = given.and_then(|n| n.utf8_text(self.source).ok());
        self.add_named(role, node, given);
    }

    fn add_named(&mut self, role: Role, node: Node, given: Option<&str>) {
        self.mentions.push(Mention {
            role,
            line: first_line(node),
            statement: self.statement,
            given: given.map(str::to_string),
        });
    }

    fn is_name(&self, node: Option<Node>) -> bool {
        node.is_some_and(|n| n.utf8_text(self.source) == Ok(self.name))
    }

    /// `import name, { name, name as n } from "m"`.
    fn js_import(&mut self, statement: Node) {
        for clause in of_kind(statement, "import_clause") {
            for part in children(clause) {
                let is_searched = self.name == DEFAULT || self.is_name(Some(part));
                if part.kind() == "identifier" && is_searched {
                    self.add(Role::Default, part, Some(part));
                    // One only called so may be anything: its exports are not followed.
                    if self.name == DEFAULT {
                        self.locals.extend(part.utf8_text(self.source).ok());
                    }
                }
                for specifier in of_kind(part, "import_specifier") {
                    if self.is_name(specifier.child_by_field_name("name")) {
                        let local = name_given(specifier);
                        self.add(Role::Imported, specifier, local);
                        self.locals
                            .extend(local.and_then(|n| n.utf8_text(self.source).ok()));
                    }
                }
            }
        }
    }

    /// `export { name, name as n }`, `export default name` of what an `import` of the file
    /// calls so.
    fn js_local_exports(&mut self, program: Node) {
        if self.locals.is_empty() {
            return;
        }
        let is_local = |reader: &Self, node: Option<Node>| {
            let name = node.and_then(|n| n.utf8_text(reader.source).ok());
            name.is_some_and(|n| reader.locals.contains(&n))
        };
        for statement in of_kind(program, "export_statement") {
            if statement.child_by_field_name("source").is_some() {
                continue;
            }
            if is_local(self, statement.child_by_field_name("value")) {
                self.add_named(Role::PassedOn, statement, Some(DEFAULT));
            }
            for specifier in export_specifiers(statement) {
                if is_local(self, specifier.child_by_field_name("name")) {
                    self.add(Role::PassedOn, specifier, name_given(specifier));
                }
            }
        }
    }

    /// `export { name, name as n } from "m"`, `export * from "m"`.
    fn js_reexport(&mut self, statement: Node) {
        for specifier in export_specifiers(statement) {
            if self.is_name(specifier.child_by_field_name("name")) {
                self.add(Role::PassedOn, specifier, name_given(specifier));
            }
        }
        for all in of_kind(statement, "*") {
            if self.star_passes_on(statement.parent()) {
                self.add(Role::AllPassedOn, all, None);
            }
        }
    }

    /// Whether an `export *` of `program` passes the name on: never the default export, nor
    /// what an `export { … }` gives the name to.
    fn star_passes_on(&self, program: Option<Node>) -> bool {
        let exports = program.map(|p| of_kind(p, "export_statement"));
        let mut named = exports.into_iter().flatten().flat_map(export_specifiers);
        self.name != DEFAULT && !named.any(|s| self.is_name(name_given(s)))
    }

    /// `const { name, name: n } = require("m")`, or `await import("m")`.
    fn js_require(&mut self, call: Node) {
        let mut value = call;
        while let Some(parent) = value.parent()
            && matches!(
                parent.kind(),
                "await_expression" | "parenthesized_expression"
            )
        {
            value = parent;
        }
        let pattern = value
            .parent()
            .filter(|p| p.kind() == "variable_declarator" && is_import_call(call, self.source))
            .and_then(|p| p.child_by_field_name("name"))
            .filter(|p| p.kind() == "object_pattern");
        for part in pattern.into_iter().flat_map(children) {
            let (bound, local) = match part.kind() {
                "pair_pattern" => (
                    part.child_by_field_name("key"),
                    part.child_by_field_name("value"),
                ),
                _ => (Some(part), Some(part)),
            };
            if self.is_name(bound) {
                self.add(Role::Imported, part, local);
            }
        }
    }

    /// `from m import name, name as n`, `from m import *`.
    fn python_import(&mut self, statement: Node) {
        let mut cursor = statement.walk();
        let names: Vec<Node> = statement
            .children_by_field_name("name", &mut cursor)
            .collect();
        for part in names {
            let imported = part.child_by_field_name("name").unwrap_or(part);
            if self.is_name(Some(imported)) {
                if self.is_package {
                    self.add(Role::PassedOn, part, part.child_by_field_name("alias"));
                } else {
                    self.add(Role::Imported, part, None);
                }
            }
        }
        for all in of_kind(statement, "wildcard_import") {
            self.add(Role::AllPassedOn, all, None);
        }
    }

    /// `use m::{name, name as n, n::name}`; with `pub`, the name is passed on.
    fn rust_use(&mut self, statement: Node) {
        let is_pub = !of_kind(statement, "visibility_modifier").is_empty();
        if let Some(tree) = statement.child_by_field_name("argument") {
            self.rust_use_tree(tree, is_pub, None);
        }
    }

    /// `alias` is the one `tree` has in a `pub use`.
    fn rust_use_tree(&mut self, tree: Node, is_pub: bool, alias: Option<Node>) {
        let role = if is_pub {
            Role::PassedOn
        } else {
            Role::Imported
        };
        match tree.kind() {
            "use_list" => {
                for part in children(tree) {
                    self.rust_use_tree(part, is_pub, None);
                }
            }
            "scoped_use_list" => {
                if let Some(list) = tree.child_by_field_name("list") {
                    self.rust_use_tree(list, is_pub, None);
                }
            }
            "use_wildcard" if is_pub => self.add(Role::AllPassedOn, tree, None),
            "use_as_clause" => {
                if let Some(path) = tree.child_by_field_name("path") {
                    let alias = tree.child_by_field_name("alias").filter(|_| is_pub);
                    self.rust_use_tree(path, is_pub, alias);
                }
            }
            "identifier" if self.is_name(Some(tree)) => self.add(role, tree, alias),
            "scoped_identifier" => {
                if let Some(last) = tree
                    .child_by_field_name("name")
                    .filter(|n| self.is_name(Some(*n)))
                {
                    self.add(role, last, alias);
                }
            }
            _ => {}
        }
    }
}

fn first_line(node: Node) -> u32 {
    node.start_position().row as u32 + 1
}

fn children(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

fn of_kind<'t>(node: Node<'t>, kind: &str) -> Vec<Node<'t>> {
    let mut children = children(node);
    children.retain(|c| c.kind() == kind);
    children
}

/// The specifiers of `export { … }`.
fn export_specifiers(statement: Node) -> Vec<Node> {
    let clauses = of_kind(statement, "export_clause").into_iter();
    clauses
        .flat_map(|clause| of_kind(clause, "export_specifier"))
        .collect()
}

/// The name a specifier gives: its alias, else the name itself.
fn name_given(specifier: Node) -> Option<Node> {
    specifier
        .child_by_field_name("alias")
        .or(specifier.child_by_field_name("name"))
}

/// `require(…)` or `import(…)`.
fn is_import_call(call: Node, source: &[u8]) -> bool {
    call.child_by_field_name("function")
        .is_some_and(|f| f.kind() == "import" || f.utf8_text(source) == Ok("require"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mentions of `far` in every statement of `source`: line and role.
    fn mentions(file: &str, source: &str) -> Vec<(u32, Role)> {
        let lang = Lang::from_path(Path::new(file)).unwrap();
        let tree = extract::parse(file, lang, source.as_bytes()).unwrap();
        let lines: Vec<u32> = (1..=source.lines().count() as u32).collect();
        let mut reader = Reader {
            source: source.as_bytes(),
            name: "far",
            is_package: file.ends_with("__init__.py"),
            statement: 0,
            locals: Vec::new(),
            mentions: Vec::new(),
        };
        reader.visit(tree.root_node(), &lines);
        reader.js_local_exports(tree.root_node());
        reader.mentions.iter().map(|m| (m.line, m.role)).collect()
    }

    #[test]
    fn typescript_imports_and_reexports() {
        let source = "import far, {\n  a,\n  far as f,\n} from \"./s\";\n\
                      import { b as far } from \"./s\";\nimport * as far from \"./s\";\n\
                      export { far, a } from \"./s\";\nexport { far as g } from \"./s\";\n\
                      export * from \"./s\";\nexport * as ns from \"./s\";\n\
                      export function f() { return far(\"./s\"); }\n";
        assert_eq!(
            mentions("a.ts", source),
            [
                (1, Role::Default),
                (3, Role::Imported),
                (7, Role::PassedOn),
                (8, Role::PassedOn),
            ]
        );
        // `export *` does not pass on what the file exports so by name.
        let star = "export * from \"./s\";\n";
        assert_eq!(mentions("a.ts", star), [(1, Role::AllPassedOn)]);
        let named = format!("{star}export {{ b as far }} from \"./t\";\n");
        assert_eq!(mentions("a.ts", &named), []);
    }

    #[test]
    fn default_exports_are_told_from_the_text() {
        for source in [
            "export default far;",
            "export default\n  far",
            "export default async function *far() {}",
            "export default class far {}",
        ] {
            assert!(may_be_default(source, "far"), "{source}");
        }
        assert!(!may_be_default(
            "far(); switch (a) { default: b(); }",
            "far"
        ));
    }

    #[test]
    fn exports_of_an_imported_name_pass_it_on() {
        let source = "export { far };\nimport { far } from \"./s\";\nexport { far as g };\n";
        assert_eq!(
            mentions("a.ts", source),
            [
                (2, Role::Imported),
                (1, Role::PassedOn),
                (3, Role::PassedOn),
            ]
        );
        let source = "import { far as f, g } from \"./s\";\nexport { g as far };\nexport {\n  f as far,\n};\n";
        assert_eq!(
            mentions("a.ts", source),
            [(1, Role::Imported), (4, Role::PassedOn)]
        );
        // Its own `far`, not the one imported.
        let source = "import { a } from \"./s\";\nfunction far() {}\nexport { far };\n";
        assert_eq!(mentions("a.ts", source), []);
    }

    #[test]
    fn everything_is_passed_on_from_any_line_of_a_statement() {
        let root = std::env::temp_dir().join(format!("codenav-import-uses-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = "// one\npub use crate::{\n    a::*,\n};\n";
        std::fs::write(root.join("prelude.rs"), source).unwrap();
        let found = mentions_in(
            &ImportingFiles::new(&root),
            "prelude.rs",
            Lang::Rust,
            &[2],
            "far",
        )
        .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let expected = Mention {
            role: Role::AllPassedOn,
            line: 3,
            statement: 2,
            given: None,
        };
        assert_eq!(found, [expected]);
    }

    #[test]
    fn required_names() {
        let source = "const { far, a } = require(\"./s\");\nconst { far: f } = await import(\"./s\");\n\
                      const { b: far } = require(\"./s\");\nconst { far } = load(\"./s\");\n";
        assert_eq!(
            mentions("a.js", source),
            [(1, Role::Imported), (2, Role::Imported)]
        );
    }

    #[test]
    fn python_imports_are_passed_on_by_a_package() {
        let source = "from .s import a, far\nfrom .s import far as f\nfrom .s import b as far\nfrom .s import *\n";
        assert_eq!(
            mentions("m.py", source),
            [
                (1, Role::Imported),
                (2, Role::Imported),
                (4, Role::AllPassedOn),
            ]
        );
        assert_eq!(
            mentions("m/__init__.py", source),
            [
                (1, Role::PassedOn),
                (2, Role::PassedOn),
                (4, Role::AllPassedOn),
            ]
        );
    }

    #[test]
    fn rust_use_trees() {
        let source = "use crate::s::far;\nuse crate::{\n    far::other,\n    s::{self, far as f},\n};\n\
                      use super::*;\npub use s::far;\npub use s::*;\npub use s::far as g;\n\
                      mod tests {\n    use super::far;\n}\n";
        assert_eq!(
            mentions("a.rs", source),
            [
                (1, Role::Imported),
                (4, Role::Imported),
                (7, Role::PassedOn),
                (8, Role::AllPassedOn),
                (9, Role::PassedOn),
                (11, Role::Imported),
            ]
        );
    }
}
