//! What a Rust file calls things: its `use` declarations, the names bound by its functions
//! and patterns, and where its `mod name;` files are.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::extract::{Ref, ValueUse, is_called};
use crate::js_scopes::LocalNames;
use crate::rust_macros::{MacroUses, read_arguments};

#[derive(Debug, Clone, Default)]
pub(crate) struct RustNames {
    pub uses: Vec<RustUse>,
    /// Where each `mod name;` starts -> the file of its `#[path = "…"]`, if it has one.
    pub mod_files: HashMap<usize, Option<String>>,
    /// Where the last name of a path starts (`Item` in `m::Item`): what it means depends on
    /// the names before it, not on those in scope.
    pub path_tails: HashSet<usize>,
    /// Where each enum starts -> its variants.
    pub variants: HashMap<usize, Vec<String>>,
    /// The names and paths used as values, which may be constants, functions or variants of
    /// an enum; not those of variables.
    pub values: Vec<ValueUse>,
    /// The calls in the arguments of macros.
    pub macro_calls: Vec<Ref>,
}

/// A name brought in scope by a `use`, or every name of a module or enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustUse {
    /// `["crate", "limits", "MAX"]`
    pub path: Vec<String>,
    /// The name it has here; `None` for `path::*`.
    pub name: Option<String>,
    /// The code where it is in scope: a block, or a whole module without those inside it.
    pub scope: Range<usize>,
    pub in_block: bool,
    pub is_pub: bool,
}

impl RustUse {
    /// The name given here, if it is not the one at the end of the path.
    pub fn alias(&self) -> Option<&str> {
        let name = self.name.as_deref()?;
        (self.path.last().map(String::as_str) != Some(name)).then_some(name)
    }
}

/// The names of the file `tree`, and those that are local to a part of it.
pub(crate) fn rust_names(tree: &Tree, source: &[u8]) -> (RustNames, LocalNames) {
    let mut reader = Reader {
        source,
        around: Vec::new(),
        names: RustNames::default(),
        values: Vec::new(),
        locals: Vec::new(),
        bound: HashSet::new(),
    };
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if reader.enter(node) && cursor.goto_first_child() {
            reader.around.push(node);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return reader.finish();
            }
            reader.around.pop();
        }
    }
}

/// The parts of a path, without its generic arguments; `None` when it does not start with a
/// name (`<T as Trait>::f`, `$crate::f`).
pub(crate) fn path_of(node: Node, source: &[u8]) -> Option<Vec<String>> {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            let mut path = match node.child_by_field_name("path") {
                Some(path) => path_of(path, source)?,
                None => Vec::new(),
            };
            path.push(text(node.child_by_field_name("name")?, source));
            Some(path)
        }
        "generic_type" => path_of(node.child_by_field_name("type")?, source),
        "identifier" | "type_identifier" | "crate" | "self" | "super" => {
            Some(vec![text(node, source)])
        }
        _ => None,
    }
}

fn text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

struct Reader<'t, 's> {
    source: &'s [u8],
    /// The nodes around the one being read, outermost first.
    around: Vec<Node<'t>>,
    names: RustNames,
    /// The names and paths used as values outside macros, also those of variables, and
    /// whether each is called.
    values: Vec<(Node<'t>, bool)>,
    /// The names bound below the top level, and where.
    locals: Vec<(String, Range<usize>)>,
    /// Where the names bound by a pattern are.
    bound: HashSet<usize>,
}

impl<'t> Reader<'t, '_> {
    fn finish(mut self) -> (RustNames, LocalNames) {
        let locals = LocalNames::of_scopes(self.locals);
        for call in &mut self.names.macro_calls {
            call.local_root = locals.bound_at(call.root(&['.', '?', ':']), call.byte);
        }
        let bound = &self.bound;
        let is_bound =
            |name: &str, byte: usize| bound.contains(&byte) || locals.bound_at(name, byte);
        // Most are variables: only the others get a path.
        let source = self.source;
        self.values.retain(|&(node, _)| {
            let is_name = matches!(node.kind(), "identifier" | "type_identifier");
            !is_name || !is_bound(node.utf8_text(source).unwrap_or(""), node.start_byte())
        });
        let values = self.values.into_iter();
        let values = values.filter_map(|(n, is_called)| {
            let value = ValueUse::new(path_of(n, source)?, n);
            Some(ValueUse { is_called, ..value })
        });
        self.names.values.extend(values);
        self.names.values.retain(|v| {
            // A variable does not hide a module: `limits::MAX` is not of a `limits` around.
            let may_be_local = v.path.len() == 1 || v.path[0].starts_with(char::is_uppercase);
            !(may_be_local && is_bound(&v.path[0], v.byte)) && !bound.contains(&v.byte)
        });
        self.names.values.sort_by_key(|v| v.byte);
        (self.names, locals)
    }

    /// Reads `node`; whether to read what is inside it.
    fn enter(&mut self, node: Node<'t>) -> bool {
        if self.is_value(node) {
            self.values.push((node, is_called(node, &self.around)));
        }
        match node.kind() {
            "use_declaration" | "extern_crate_declaration" => {
                self.read_use(node);
                return false;
            }
            "attribute_item"
            | "inner_attribute_item"
            | "visibility_modifier"
            | "macro_definition"
            | "token_tree"
            | "label"
            | "lifetime" => return false,
            "mod_item" if node.child_by_field_name("body").is_none() => {
                let path = path_attribute(node, self.source);
                self.names.mod_files.insert(node.start_byte(), path);
            }
            "macro_invocation" => {
                let mut uses = MacroUses::default();
                read_arguments(node, self.source, &mut uses);
                self.names.macro_calls.extend(uses.calls);
                self.names.values.extend(uses.values);
            }
            "enum_item" => {
                if let Some(body) = node.child_by_field_name("body") {
                    let mut cursor = body.walk();
                    let variants = body.named_children(&mut cursor);
                    let names = variants.filter_map(|v| v.child_by_field_name("name"));
                    let names = names.map(|n| text(n, self.source)).collect();
                    self.names.variants.insert(node.start_byte(), names);
                }
            }
            "type_parameters" => self.bind_generics(node),
            "parameters" | "closure_parameters" => self.bind_parameters(node),
            "let_declaration" => {
                let is_refutable = node.child_by_field_name("alternative").is_some();
                let scope = node.end_byte()..self.parent().map_or(0, |p| p.end_byte());
                self.bind_field(node, "pattern", is_refutable, scope);
            }
            "let_condition" => {
                let scope = node.end_byte()..self.condition_end();
                self.bind_field(node, "pattern", true, scope);
            }
            "match_arm" => self.bind_field(node, "pattern", true, node.byte_range()),
            "for_expression" => {
                let body = node.child_by_field_name("body");
                let scope = body.map_or(0..0, |b| b.byte_range());
                self.bind_field(node, "pattern", false, scope);
            }
            "scoped_identifier" | "scoped_type_identifier" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.names.path_tails.insert(name.start_byte());
                }
            }
            _ => {}
        }
        true
    }

    /// Whether `node` is a whole name or path that may be a constant, a function or a
    /// variant.
    fn is_value(&self, node: Node) -> bool {
        let Some(parent) = self.parent() else {
            return false;
        };
        let is_field = |field| parent.child_by_field_name(field) == Some(node);
        match node.kind() {
            "identifier" | "scoped_identifier" => {
                // A part of a longer path, the name of what is declared.
                !matches!(
                    parent.kind(),
                    "scoped_identifier" | "scoped_type_identifier" | "generic_type"
                ) && !is_field("name")
                    && !is_field("macro")
            }
            // In `[u8; N]` it is an identifier, in `Buffer<N>` a type; so is the variant in
            // `Shape::Square { side }`.
            "type_identifier" | "scoped_type_identifier" => matches!(
                parent.kind(),
                "type_arguments" | "struct_expression" | "struct_pattern"
            ),
            _ => false,
        }
    }

    fn parent(&self) -> Option<Node<'t>> {
        self.around.last().copied()
    }

    /// Where the names of an `if let`, `while let` or match guard end: they are not in the
    /// `else`.
    fn condition_end(&self) -> usize {
        let around = self.around.iter().rev();
        let mut branches = around.filter_map(|n| match n.kind() {
            "if_expression" => n.child_by_field_name("consequence"),
            "while_expression" | "match_arm" | "block" => Some(*n),
            _ => None,
        });
        branches.next().map_or(0, |n| n.end_byte())
    }

    fn bind_generics(&mut self, generics: Node) {
        let Some(item) = self.parent() else { return };
        let mut cursor = generics.walk();
        for generic in generics.named_children(&mut cursor) {
            if let Some(name) = generic.child_by_field_name("name") {
                self.locals
                    .push((text(name, self.source), item.byte_range()));
            }
        }
    }

    fn bind_parameters(&mut self, parameters: Node) {
        let Some(function) = self.parent() else {
            return;
        };
        let scope = parameters.start_byte()..function.end_byte();
        let is_closure = parameters.kind() == "closure_parameters";
        let mut cursor = parameters.walk();
        for parameter in parameters.named_children(&mut cursor) {
            match parameter.kind() {
                "parameter" => self.bind_field(parameter, "pattern", false, scope.clone()),
                // In `fn(T)` it is a type.
                _ if is_closure => self.bind(parameter, false, &scope),
                _ => {}
            }
        }
    }

    fn bind_field(&mut self, node: Node, field: &str, is_refutable: bool, scope: Range<usize>) {
        if let Some(pattern) = node.child_by_field_name(field) {
            self.bind(pattern, is_refutable, &scope);
        }
    }

    /// Binds the names of `pattern` in `scope`. A capitalised one that may not match
    /// (`is_refutable`) is a constant or a variant instead: `match x { LIMIT => … }`.
    fn bind(&mut self, pattern: Node, is_refutable: bool, scope: &Range<usize>) {
        match pattern.kind() {
            "identifier" | "shorthand_field_identifier" => {
                let name = text(pattern, self.source);
                if !(is_refutable && name.starts_with(char::is_uppercase)) {
                    self.bound.insert(pattern.start_byte());
                    self.locals.push((name, scope.clone()));
                }
            }
            "scoped_identifier" | "range_pattern" | "const_block" | "macro_invocation" => {}
            "field_pattern" => {
                let bound = pattern.child_by_field_name("pattern");
                if let Some(bound) = bound.or(pattern.child_by_field_name("name")) {
                    self.bind(bound, is_refutable, scope);
                }
            }
            kind => {
                // The type of `Some(x)` and `S { x }`, the guard of a match arm.
                let other = match kind {
                    "match_pattern" => pattern.child_by_field_name("condition"),
                    _ => pattern.child_by_field_name("type"),
                };
                let mut cursor = pattern.walk();
                for part in pattern.named_children(&mut cursor) {
                    if other != Some(part) {
                        self.bind(part, is_refutable, scope);
                    }
                }
            }
        }
    }

    fn read_use(&mut self, node: Node) {
        let around = self.around.iter().rev();
        let mut scopes = around.filter(|n| matches!(n.kind(), "block" | "mod_item"));
        let scope = scopes.next();
        let mut children = node.walk();
        let is_pub = node
            .children(&mut children)
            .any(|c| c.kind() == "visibility_modifier");
        let declared = RustUse {
            path: Vec::new(),
            name: None,
            scope: scope.map_or(0..usize::MAX, |s| s.byte_range()),
            in_block: scope.is_some_and(|s| s.kind() == "block"),
            is_pub,
        };
        if let Some(argument) = node.child_by_field_name("argument") {
            self.read_use_tree(argument, &declared);
        } else if let Some(name) = node.child_by_field_name("name") {
            let alias = node.child_by_field_name("alias").unwrap_or(name);
            let path = vec![text(name, self.source)];
            self.add_use(path, Some(text(alias, self.source)), &declared);
        }
    }

    /// Adds the names of a part of a `use`; `outer` has the path before it.
    fn read_use_tree(&mut self, tree: Node, outer: &RustUse) {
        let joined = |path: Option<Node>| {
            let mut whole = outer.path.clone();
            if let Some(path) = path {
                whole.extend(path_of(path, self.source)?);
            }
            // `a::{self}` is `a`.
            if whole.len() > 1 && whole.last().is_some_and(|l| l == "self") {
                whole.pop();
            }
            Some(whole)
        };
        match tree.kind() {
            "use_as_clause" => {
                let alias = tree.child_by_field_name("alias");
                let path = joined(tree.child_by_field_name("path"));
                if let (Some(alias), Some(path)) = (alias, path) {
                    self.add_use(path, Some(text(alias, self.source)), outer);
                }
            }
            "use_wildcard" => {
                if let Some(path) = joined(tree.named_child(0)) {
                    self.add_use(path, None, outer);
                }
            }
            "use_list" => {
                let mut cursor = tree.walk();
                for part in tree.named_children(&mut cursor) {
                    self.read_use_tree(part, outer);
                }
            }
            "scoped_use_list" => {
                let path = joined(tree.child_by_field_name("path"));
                if let (Some(path), Some(list)) = (path, tree.child_by_field_name("list")) {
                    let outer = RustUse {
                        path,
                        ..outer.clone()
                    };
                    self.read_use_tree(list, &outer);
                }
            }
            _ => {
                if let Some(path) = joined(Some(tree)) {
                    let name = path.last().cloned();
                    self.add_use(path, name, outer);
                }
            }
        }
    }

    fn add_use(&mut self, path: Vec<String>, name: Option<String>, declared: &RustUse) {
        // `use Trait as _` names nothing.
        if !path.is_empty() && name.as_deref() != Some("_") {
            self.names.uses.push(RustUse {
                path,
                name,
                ..declared.clone()
            });
        }
    }
}

/// The file in the `#[path = "…"]` of `item`.
fn path_attribute(item: Node, source: &[u8]) -> Option<String> {
    let before = std::iter::successors(item.prev_sibling(), |n| n.prev_sibling());
    let mut attributes = before
        .take_while(|n| n.kind() == "attribute_item" || n.kind().contains("comment"))
        .map(|n| text(n, source));
    let attribute = attributes.find(|a| a.trim_start_matches("#[").trim().starts_with("path"))?;
    attribute.split('"').nth(1).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::parse;
    use crate::lang::Lang;

    fn read(source: &str) -> (RustNames, LocalNames) {
        rust_names(
            &parse("x.rs", Lang::Rust, source.as_bytes()).unwrap(),
            source.as_bytes(),
        )
    }

    /// `path as name` of each `use` in `source`.
    fn uses(source: &str) -> Vec<String> {
        let uses = read(source).0.uses.into_iter();
        uses.map(|u| {
            format!(
                "{} as {}",
                u.path.join("::"),
                u.name.as_deref().unwrap_or("*")
            )
        })
        .collect()
    }

    #[test]
    fn use_declarations_are_read_by_name() {
        assert_eq!(
            uses(
                "use a::{b as c, d::{self, e as f, *}, g};\nuse h;\npub use super::i as j;\n\
                 use k::T as _;\nuse a::{self as z};\nextern crate m as n;\nuse o::*;\n"
            ),
            [
                "a::b as c",
                "a::d as d",
                "a::d::e as f",
                "a::d as *",
                "a::g as g",
                "h as h",
                "super::i as j",
                "a as z",
                "m as n",
                "o as *",
            ]
        );
        let names = read("use a::b;\npub use c::d;\nfn f() { use e::g as h; }\n").0;
        let described = names.uses.iter().map(|u| (u.is_pub, u.in_block, u.alias()));
        assert_eq!(
            described.collect::<Vec<_>>(),
            [
                (false, false, None),
                (true, false, None),
                (false, true, Some("h"))
            ]
        );
    }

    #[test]
    fn the_file_of_a_module_may_be_given() {
        let names = read("mod a;\n#[cfg(test)]\n#[path = \"../b.rs\"]\nmod b;\nmod c {}\n").0;
        let mut files: Vec<_> = names.mod_files.into_iter().collect();
        files.sort();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], (0, None));
        assert_eq!(files[1].1.as_deref(), Some("../b.rs"));
    }

    /// Whether each `max!` in `source` is where `max` is local.
    fn local_uses(source: &str) -> Vec<bool> {
        let locals = read(source).1;
        let places = source.match_indices("max!");
        places.map(|(at, _)| locals.bound_at("max", at)).collect()
    }

    #[test]
    fn names_are_local_where_they_are_bound() {
        for (source, local) in [
            (
                "fn f(max: u8) { max!() }\nfn g() { max!() }",
                vec![true, false],
            ),
            (
                "fn f() { max!(); let max = max!(); max!() }",
                vec![false, false, true],
            ),
            ("fn f() { { let max = 1; } max!() }", vec![false]),
            (
                "fn f() { let (a, S { b: max, .. }) = c; max!() }",
                vec![true],
            ),
            ("fn f() { let S { max } = c; max!() }", vec![true]),
            (
                "fn f() { let g = |a, max| max!(); max!() }",
                vec![true, false],
            ),
            (
                "fn f() { let g = |max: u8| max!(); max!() }",
                vec![true, false],
            ),
            (
                "fn f() { for (i, max) in max!() { max!() } }",
                vec![false, true],
            ),
            (
                "fn f() { if let Some(max) = a { max!() } else { max!() } max!() }",
                vec![true, false, false],
            ),
            ("fn f() { while let Some(max) = a { max!() } }", vec![true]),
            (
                "fn f() { match a { Some(max) if max!() => max!(), _ => max!() } }",
                vec![true, true, false],
            ),
            ("fn f() { match a { b @ 1..=max => max!() } }", vec![false]),
            (
                "fn f() { let Some(ref mut max) = a else { max!() }; max!() }",
                vec![false, true],
            ),
            ("fn f<const max: u8>() { max!() }", vec![true]),
            ("type F = fn(max: u8) -> u8; fn f() { max!() }", vec![false]),
        ] {
            assert_eq!(local_uses(source), local, "{source}");
        }
    }

    #[test]
    fn the_variants_of_enums_are_read() {
        let source = "enum E { A, B(u8) = 1, C { x: u8 } }\nmod m { pub enum F {} }";
        let variants = read(source).0.variants;
        assert_eq!(variants[&0], ["A", "B", "C"]);
        assert_eq!(variants.len(), 2);
    }

    /// The values used in `source`.
    fn values(source: &str) -> Vec<String> {
        let values = read(source).0.values.into_iter();
        values.map(|v| v.path.join("::")).collect()
    }

    #[test]
    fn names_and_paths_of_values_are_read() {
        for (source, expected) in [
            ("fn f() -> [u8; N] { a::MAX }", vec!["N", "a::MAX"]),
            (
                "fn f(x: u8) { let y = x; g(y, S::NEW) }",
                vec!["g", "S::NEW"],
            ),
            (
                "fn f() { match a { MAX | b::C => 1, 0..=TOP => 2, x => x } }",
                vec!["a", "MAX", "b::C", "TOP"],
            ),
            (
                "fn f() { S { max: MAX, low, ..BASE } }",
                vec!["S", "MAX", "low", "BASE"],
            ),
            (
                "fn f() -> B<N, { M }> { s.max.min(MAX) }",
                vec!["N", "M", "s", "MAX"],
            ),
            (
                "fn f() { match a { K::A(x) => K::B { x }, K::C { y } => K::D(y) } }",
                vec!["a", "K::A", "K::B", "K::C", "K::D"],
            ),
            ("const A: u8 = b::B; static C: u8 = A;", vec!["b::B", "A"]),
            (
                "fn f(xs: X) { xs.map(far).map(S::far).map(far::<u8>); far::<u8>(1) }",
                vec!["far", "S::far", "far", "far"],
            ),
            // Not values: declared names, labels, macros, attributes, imports, other paths.
            (
                "#[a(MAX)]\nmod m;\nuse b::MAX;\nfn f() { 'l: loop { break 'l } m!(); }",
                vec![],
            ),
            ("fn f<const N: usize>() { N } enum E { A }", vec![]),
            // A variable named as a module is not the module.
            (
                "fn f(limits: u8) { limits::MAX; limits }",
                vec!["limits::MAX"],
            ),
            ("fn f<T: L>() { T::MAX }", vec![]),
        ] {
            assert_eq!(values(source), expected, "{source}");
        }
    }

    #[test]
    fn a_capitalised_name_is_bound_only_by_a_pattern_that_always_matches() {
        let bound = |source: &str| read(source).1.bound_at("MAX", source.find("();").unwrap());
        assert!(bound("fn f(MAX: u8) { g(); }"));
        assert!(bound("fn f() { let MAX = 1; g(); }"));
        assert!(!bound("fn f() { match a { MAX => { g(); } } }"));
        assert!(!bound("fn f() { if let Some(MAX) = a { g(); } }"));
    }
}
