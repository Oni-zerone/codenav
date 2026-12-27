//! What a JS/TS module exports and imports by name: for an `export … from`, which name of
//! which file (or package) it passes on.

use anyhow::{Context, Result};
use tree_sitter::{Node, Parser, Range, Tree};

use crate::extract::FUNCTION_KINDS;
use crate::lang::Lang;

/// The name a module's default export has for those importing it.
pub(crate) const DEFAULT: &str = "default";

/// The name of a module as a whole: `* as ns`.
pub(crate) const NAMESPACE: &str = "*";

/// The `import` and `export` statements of a file, by name.
#[derive(Debug, Clone, Default)]
pub(crate) struct JsModule {
    pub(crate) imports: Vec<ImportedName>,
    pub(crate) exports: Vec<Export>,
    /// The paths of `export * from 'path'`.
    pub(crate) stars: Vec<String>,
    /// The names bound at the top level by a `require(…)`, as imports: that of
    /// `const a = require('./a')`, which stands for the module or what it exports as a
    /// whole, is of `DEFAULT`.
    pub(crate) required: Vec<ImportedName>,
}

/// `import { name as local } from 'path'`; the name of `import local from` is `DEFAULT`, the
/// one of `import * as local` is `NAMESPACE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportedName {
    pub local: String,
    pub name: String,
    pub path: String,
    /// `import type`: a value called so is another thing, often the module loaded later.
    pub is_type: bool,
}

/// What others can import as `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Export {
    pub name: String,
    pub source: ExportSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExportSource {
    /// Something with this name in the module: declared there or imported. `None`: an
    /// expression (`export default memo(Card)`).
    Own(Option<String>),
    /// `export { name } from 'path'`; of `export * as` it is `NAMESPACE`.
    From { name: String, path: String },
}

/// The names imported and exported by the top-level statements of `tree`.
pub(crate) fn js_module(tree: &Tree, source: &[u8]) -> JsModule {
    let mut module = JsModule::default();
    module.add_statements(tree, source);
    module
}

/// `tree`, the one of `source`, or several for its parts if a function without its closing
/// brace takes in the `export`s after it: nothing exports from inside a function, so each
/// such `export` starts a part. A file without syntax errors always has one tree.
pub(crate) fn split_at_exports(tree: Tree, lang: Lang, source: &[u8]) -> Result<Vec<Tree>> {
    let mut trees = vec![tree];
    if lang.family() != Lang::JavaScript.family() {
        return Ok(trees);
    }
    while let Some(rest) = trees.last()
        && let Some(cut) = export_in_function(rest)
        && let Some(whole) = rest.included_ranges().pop()
        && cut.start_byte() > whole.start_byte
    {
        let (before, after) = (
            Range {
                end_byte: cut.start_byte(),
                end_point: cut.start_position(),
                ..whole
            },
            Range {
                start_byte: cut.start_byte(),
                start_point: cut.start_position(),
                ..whole
            },
        );
        let parts = [
            parse_range(before, lang, source)?,
            parse_range(after, lang, source)?,
        ];
        trees.pop();
        trees.extend(parts);
    }
    Ok(trees)
}

fn parse_range(range: Range, lang: Lang, source: &[u8]) -> Result<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar())?;
    parser.set_included_ranges(&[range])?;
    parser
        .parse(source, None)
        .context("failed to parse a part of the file")
}

/// Where the first `export` inside a function starts, with the statements just before it
/// at the same indentation: they follow the function too. Only a broken file has one.
fn export_in_function(tree: &Tree) -> Option<Node<'_>> {
    if !tree.root_node().has_error() {
        return None;
    }
    let mut cursor = tree.walk();
    let export = loop {
        let node = cursor.node();
        if node.kind() == "export_statement" && is_in_function(node) {
            break node;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    };
    let column = export.start_position().column;
    std::iter::successors(Some(export), |n| n.prev_named_sibling())
        .take_while(|n| n.start_position().column == column && !n.is_error())
        .last()
}

/// Whether a function is around `node`, and no namespace, which has `export`s of its own.
fn is_in_function(node: Node) -> bool {
    let mut is_in_function = false;
    for around in std::iter::successors(node.parent(), |n| n.parent()) {
        if matches!(around.kind(), "internal_module" | "module") {
            return false;
        }
        is_in_function |= FUNCTION_KINDS.contains(&around.kind());
    }
    is_in_function
}

impl JsModule {
    pub(crate) fn add_statements(&mut self, tree: &Tree, source: &[u8]) {
        let root = tree.root_node();
        for statement in root.named_children(&mut root.walk()) {
            match statement.kind() {
                "import_statement" => self.add_import(statement, source),
                "export_statement" => self.add_export(statement, source),
                "lexical_declaration" | "variable_declaration" => {
                    for declarator in children(statement, "variable_declarator") {
                        self.add_required(declarator, source);
                    }
                }
                _ => {}
            }
        }
    }

    /// `const a = require('./a')`, `const { b, c: d } = require('./a')` or
    /// `const e = require('./a').f`.
    fn add_required(&mut self, declarator: Node, source: &[u8]) -> Option<()> {
        let pattern = declarator.child_by_field_name("name")?;
        let mut value = declarator.child_by_field_name("value")?;
        let mut member = None;
        if value.kind() == "member_expression" {
            member = value.child_by_field_name("property");
            value = value.child_by_field_name("object")?;
        }
        let function = value.child_by_field_name("function")?;
        let path = value.child_by_field_name("arguments")?.named_child(0)?;
        if path.kind() != "string" || text(function, source) != "require" {
            return None;
        }
        let mut bind = |local: Node, name: String| {
            self.required.push(ImportedName {
                local: text(local, source),
                name,
                path: text(path, source),
                is_type: false,
            });
        };
        if pattern.kind() == "identifier" {
            let name = member.map_or(DEFAULT.to_string(), |m| text(m, source));
            bind(pattern, name);
        } else if member.is_none() {
            for name in children(pattern, "shorthand_property_identifier_pattern") {
                bind(name, text(name, source));
            }
            for pair in children(pattern, "pair_pattern") {
                let local = pair.child_by_field_name("value");
                if let Some(local) = local.filter(|l| l.kind() == "identifier") {
                    bind(local, text(pair.child_by_field_name("key")?, source));
                }
            }
        }
        Some(())
    }

    fn add_import(&mut self, statement: Node, source: &[u8]) {
        let (Some(path), Some(clause)) = (
            source_path(statement, source),
            child(statement, "import_clause"),
        ) else {
            return;
        };
        let is_type = |n: Node| child(n, "type").is_some();
        let mut bind = |local: Node, name: String| {
            self.imports.push(ImportedName {
                local: text(local, source),
                name,
                path: path.clone(),
                is_type: is_type(statement) || local.parent().is_some_and(is_type),
            });
        };
        if let Some(local) = child(clause, "identifier") {
            bind(local, DEFAULT.to_string());
        }
        let namespace = child(clause, "namespace_import");
        if let Some(local) = namespace.and_then(|n| child(n, "identifier")) {
            bind(local, NAMESPACE.to_string());
        }
        let Some(names) = child(clause, "named_imports") else {
            return;
        };
        for specifier in children(names, "import_specifier") {
            if let Some((name, local)) = specifier_names(specifier) {
                bind(local, text(name, source));
            }
        }
    }

    fn add_export(&mut self, statement: Node, source: &[u8]) {
        let path = source_path(statement, source);
        if let Some(clause) = child(statement, "export_clause") {
            for specifier in children(clause, "export_specifier") {
                let Some((name, exported)) = specifier_names(specifier) else {
                    continue;
                };
                let name = text(name, source);
                let from = match &path {
                    Some(path) => ExportSource::From {
                        name,
                        path: path.clone(),
                    },
                    None => ExportSource::Own(Some(name)),
                };
                self.export(text(exported, source), from);
            }
        } else if let Some(namespace) = child(statement, "namespace_export") {
            if let (Some(name), Some(path)) = (namespace.named_child(0), path) {
                let name_there = NAMESPACE.to_string();
                let from = ExportSource::From {
                    name: name_there,
                    path,
                };
                self.export(text(name, source), from);
            }
        } else if let Some(path) = path {
            self.stars.push(path);
        } else if child(statement, "default").is_some() || child(statement, "=").is_some() {
            self.export(
                DEFAULT.to_string(),
                ExportSource::Own(default_name(statement, source)),
            );
        } else if let Some(declaration) = statement.child_by_field_name("declaration") {
            let mut names = Vec::new();
            declared_names(declaration, source, &mut names);
            names.into_iter().for_each(|name| self.export_own(name));
        }
    }

    fn export_own(&mut self, name: String) {
        self.export(name.clone(), ExportSource::Own(Some(name)));
    }

    fn export(&mut self, name: String, source: ExportSource) {
        self.exports.push(Export { name, source });
    }
}

/// The name of what `export default` (or `export =`) exports, if it is one with a name.
fn default_name(statement: Node, source: &[u8]) -> Option<String> {
    if let Some(declaration) = statement.child_by_field_name("declaration") {
        let name = declaration.child_by_field_name("name")?;
        return Some(text(name, source));
    }
    child(statement, "identifier").map(|name| text(name, source))
}

/// The names bound by the declaration of an `export`.
fn declared_names(declaration: Node, source: &[u8], out: &mut Vec<String>) {
    match declaration.kind() {
        "lexical_declaration" | "variable_declaration" => {
            for declarator in children(declaration, "variable_declarator") {
                if let Some(pattern) = declarator.child_by_field_name("name") {
                    crate::js_scopes::pattern_names(pattern, source, out);
                }
            }
        }
        "ambient_declaration" => {
            for inner in declaration.named_children(&mut declaration.walk()) {
                declared_names(inner, source, out);
            }
        }
        // `export import a = b.c`
        "import_alias" => out.extend(child(declaration, "identifier").map(|n| text(n, source))),
        _ => out.extend(
            declaration
                .child_by_field_name("name")
                .map(|n| text(n, source)),
        ),
    }
}

/// The name in the source module and the one given here, of an import or export specifier.
fn specifier_names(specifier: Node) -> Option<(Node, Node)> {
    let name = specifier.child_by_field_name("name")?;
    let alias = specifier.child_by_field_name("alias");
    Some((name, alias.unwrap_or(name)))
}

/// The `'path'` of an import or export statement.
fn source_path(statement: Node, source: &[u8]) -> Option<String> {
    let path = statement.child_by_field_name("source")?;
    Some(text(path, source))
}

fn children<'t>(node: Node<'t>, kind: &'static str) -> impl Iterator<Item = Node<'t>> {
    let count = node.child_count();
    (0..count)
        .filter_map(move |i| node.child(i as _))
        .filter(move |c| c.kind() == kind)
}

fn child<'t>(node: Node<'t>, kind: &'static str) -> Option<Node<'t>> {
    children(node, kind).next()
}

/// The text of a name, without the quotes when it is a string.
fn text(node: Node, source: &[u8]) -> String {
    let text = node.utf8_text(source).unwrap_or("");
    text.trim_matches(['"', '\'']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::parse;

    fn module(source: &str) -> JsModule {
        let tree = parse("x.ts", Lang::TypeScript, source.as_bytes()).unwrap();
        js_module(&tree, source.as_bytes())
    }

    /// `name = source` of each export.
    fn exports(source: &str) -> Vec<String> {
        let exports = module(source).exports.into_iter();
        exports
            .map(|e| match e.source {
                ExportSource::Own(own) => {
                    format!("{} = {}", e.name, own.as_deref().unwrap_or("?"))
                }
                ExportSource::From { name, path } => format!("{} = {name} of {path}", e.name),
            })
            .collect()
    }

    #[test]
    fn names_passed_on_from_other_modules() {
        let source = "export { a, b as c, default as D, x as default, type T } from './x';\n\
                      export type { U } from \"./u\";\nexport { \"a name\" as s } from './x';\n\
                      export * from './y';\nexport type * from './v';\nexport * as ns from './z';\n";
        assert_eq!(
            exports(source),
            [
                "a = a of ./x",
                "c = b of ./x",
                "D = default of ./x",
                "default = x of ./x",
                "T = T of ./x",
                "U = U of ./u",
                "s = a name of ./x",
                "ns = * of ./z",
            ]
        );
        assert_eq!(module(source).stars, ["./y", "./v"]);
    }

    #[test]
    fn names_of_the_module_itself() {
        let source = "export { l, m as n };\nexport const { p, q: r } = f(), s = 1;\nexport let t;\n\
                      export function g(): void {}\nexport async function* h() {}\n\
                      export abstract class K {}\nexport interface I {}\nexport type Y = 1;\n\
                      export enum E { A }\nexport declare function d(): void;\n\
                      export namespace N { export const z = 1; }\nexport import v = B.c;\n\
                      declare module 'm' { export const w: number; }\n";
        assert_eq!(
            exports(source),
            [
                "l = l", "n = m", "p = p", "r = r", "s = s", "t = t", "g = g", "h = h", "K = K",
                "I = I", "Y = Y", "E = E", "d = d", "N = N", "v = v",
            ]
        );
    }

    #[test]
    fn the_default_export() {
        for (source, name) in [
            ("export default foo;", "foo"),
            ("export default function bar() {}", "bar"),
            ("export default class Baz {}", "Baz"),
            ("export = foo;", "foo"),
            ("export default class {}", "?"),
            ("export default memo(foo);", "?"),
            ("export default () => {};", "?"),
        ] {
            assert_eq!(exports(source), [format!("default = {name}")], "{source}");
        }
    }

    #[test]
    fn imported_names() {
        let source = "import def, { a, b as c, type T as U } from './x';\n\
                      import * as ns from './y';\nimport './z';\n";
        let imports = module(source).imports.into_iter();
        let imports: Vec<_> = imports
            .map(|i| format!("{} = {} of {}", i.local, i.name, i.path))
            .collect();
        assert_eq!(
            imports,
            [
                "def = default of ./x",
                "a = a of ./x",
                "c = b of ./x",
                "U = T of ./x",
                "ns = * of ./y",
            ]
        );
    }
}
