//! What a Go file calls things: its package, its imports, the names bound in its functions,
//! and the names used as values, which may be constants or variables of a package.

use std::collections::HashSet;
use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::extract::{LocalNames, ValueUse};

#[derive(Debug, Clone, Default)]
pub(crate) struct GoNames {
    /// The name in the `package` clause.
    pub package: String,
    pub imports: Vec<GoImport>,
    /// `Limit`, or `limits.Max` where `limits` may be a package; not those of variables.
    pub values: Vec<ValueUse>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoImport {
    pub path: String,
    /// The name given to it here, `.` when its names are used as those of this package.
    pub name: Option<String>,
}

impl GoNames {
    pub fn new(tree: &Tree, source: &[u8]) -> Self {
        let mut reader = Reader {
            source,
            around: Vec::new(),
            names: GoNames::default(),
            locals: LocalNames::default(),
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
}

struct Reader<'t, 's> {
    source: &'s [u8],
    /// The nodes around the one being read, outermost first.
    around: Vec<Node<'t>>,
    names: GoNames,
    locals: LocalNames,
    /// Where the names declared in functions are.
    bound: HashSet<usize>,
}

impl<'t> Reader<'t, '_> {
    fn finish(mut self) -> GoNames {
        let (bound, locals) = (&self.bound, &self.locals);
        let is_local =
            |v: &ValueUse| bound.contains(&v.byte) || locals.bound_at(&v.path[0], v.byte);
        self.names.values.retain(|v| !is_local(v));
        self.names
    }

    fn text(&self, node: Node) -> String {
        node.utf8_text(self.source).unwrap_or("").to_string()
    }

    /// Reads `node`; whether to read what is inside it.
    fn enter(&mut self, node: Node<'t>) -> bool {
        match node.kind() {
            "package_clause" => {
                self.names.package = node.named_child(0).map_or(String::new(), |n| self.text(n));
                return false;
            }
            "import_spec" => {
                if let Some(path) = node.child_by_field_name("path") {
                    let path = self.text(path).trim_matches(['"', '`']).to_string();
                    let name = node.child_by_field_name("name").map(|n| self.text(n));
                    self.names.imports.push(GoImport { path, name });
                }
                return false;
            }
            "parameter_declaration"
            | "variadic_parameter_declaration"
            | "type_parameter_declaration" => {
                if let Some(function) = self.function_around() {
                    self.bind_fields(node, "name", function);
                }
            }
            "const_spec" | "var_spec" | "type_spec" | "type_alias" => {
                if let Some(end) = self.block_end() {
                    // A type can name itself.
                    let start = match node.kind() {
                        "const_spec" | "var_spec" => node.end_byte(),
                        _ => node.start_byte(),
                    };
                    self.bind_fields(node, "name", start..end);
                }
            }
            "short_var_declaration" | "receive_statement" | "range_clause" => {
                // `for a.b = range c` and `case a.b = <-c` set a variable.
                let is_new = node.kind() == "short_var_declaration" || self.has_token(node, ":=");
                if is_new && let Some(end) = self.block_end() {
                    self.bind_fields(node, "left", node.end_byte()..end);
                }
            }
            "type_switch_statement" => {
                let value = node.child_by_field_name("value");
                let start = value.map_or(node.start_byte(), |v| v.end_byte());
                self.bind_fields(node, "alias", start..node.end_byte());
            }
            "identifier" if self.is_value(node) && self.text(node) != "_" => {
                let path = vec![self.text(node)];
                self.names.values.push(ValueUse::new(path, node));
            }
            "selector_expression" => {
                let operand = node.child_by_field_name("operand");
                let field = node.child_by_field_name("field");
                if let (Some(operand), Some(field)) = (operand, field)
                    && operand.kind() == "identifier"
                {
                    let path = vec![self.text(operand), self.text(field)];
                    self.names.values.push(ValueUse::new(path, node));
                }
            }
            _ => {}
        }
        true
    }

    fn has_token(&self, node: Node, token: &str) -> bool {
        let mut cursor = node.walk();
        node.children(&mut cursor).any(|c| c.kind() == token)
    }

    /// The code of the function whose parameters are being read; `None` in a type.
    fn function_around(&self) -> Option<Range<usize>> {
        let mut around = self.around.iter().rev();
        let owner = around.find(|n| !n.kind().ends_with("parameter_list"))?;
        let is_function = matches!(
            owner.kind(),
            "function_declaration" | "method_declaration" | "func_literal" | "type_spec"
        );
        is_function.then(|| owner.byte_range())
    }

    /// Where the names declared here end; `None` outside functions.
    fn block_end(&self) -> Option<usize> {
        let mut around = self.around.iter().rev();
        let block = around.find(|n| {
            matches!(
                n.kind(),
                "block"
                    | "if_statement"
                    | "for_statement"
                    | "expression_switch_statement"
                    | "type_switch_statement"
                    | "expression_case"
                    | "default_case"
                    | "type_case"
                    | "communication_case"
            )
        });
        block.map(Node::end_byte)
    }

    /// Binds in `scope` the names in the `field` of `node`.
    fn bind_fields(&mut self, node: Node, field: &str, scope: Range<usize>) {
        let mut cursor = node.walk();
        for name in node.children_by_field_name(field, &mut cursor) {
            if name.kind() == "expression_list" {
                let mut cursor = name.walk();
                for name in name.named_children(&mut cursor) {
                    self.bind(name, &scope);
                }
            } else if name.is_named() {
                self.bind(name, &scope);
            }
        }
    }

    fn bind(&mut self, name: Node, scope: &Range<usize>) {
        self.bound.insert(name.start_byte());
        self.locals.insert(self.text(name), scope.clone());
    }

    /// Whether the identifier `node` is used for its value, not to declare it nor to set
    /// the field of a literal.
    fn is_value(&self, node: Node) -> bool {
        let mut around = self.around.iter().rev();
        let Some(parent) = around.next() else {
            return false;
        };
        let is_name = || {
            let mut cursor = parent.walk();
            let mut names = parent.children_by_field_name("name", &mut cursor);
            names.any(|n| n == node)
        };
        match parent.kind() {
            // Read with its field.
            "selector_expression" => false,
            "literal_element" => {
                let entry = around.next();
                let is_key = entry.is_some_and(|e| {
                    e.kind() == "keyed_element" && e.child_by_field_name("key") == Some(*parent)
                });
                !is_key || self.is_key_a_value()
            }
            _ => !is_name(),
        }
    }

    /// Whether the keys of the literal being read are values: those of a map or an array.
    /// Not when we cannot tell: they are the fields of a struct.
    fn is_key_a_value(&self) -> bool {
        // The value of an element without its type, `{Limit: 1}`, has that of the elements.
        let mut depth = 0;
        for node in self.around.iter().rev() {
            match node.kind() {
                "literal_value" => depth += 1,
                "composite_literal" => {
                    let mut kind = node.child_by_field_name("type");
                    for _ in 1..depth {
                        kind = kind.and_then(|k| {
                            k.child_by_field_name("element")
                                .or(k.child_by_field_name("value"))
                        });
                    }
                    return kind.is_some_and(|k| {
                        matches!(
                            k.kind(),
                            "map_type" | "array_type" | "slice_type" | "implicit_length_array_type"
                        )
                    });
                }
                _ => {}
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::parse;
    use crate::lang::Lang;

    fn read(source: &str) -> GoNames {
        let source = format!("package a\n{source}\n");
        let tree = parse("a.go", Lang::Go, source.as_bytes()).unwrap();
        GoNames::new(&tree, source.as_bytes())
    }

    fn values(source: &str) -> Vec<String> {
        let values = read(source).values.into_iter();
        values.map(|v| v.path.join(".")).collect()
    }

    #[test]
    fn the_package_and_its_imports_are_read() {
        let names = read("import (\n\ts \"app/store\"\n\t. \"app/dot\"\n\t\"app/k\"\n)");
        assert_eq!(names.package, "a");
        let imports = names.imports.iter();
        let imports: Vec<_> = imports
            .map(|i| (i.path.as_str(), i.name.as_deref()))
            .collect();
        assert_eq!(
            imports,
            [
                ("app/store", Some("s")),
                ("app/dot", Some(".")),
                ("app/k", None)
            ]
        );
    }

    #[test]
    fn names_used_as_values_are_read() {
        for (source, expected) in [
            (
                "func f() int { return Max + limits.Max }",
                vec!["Max", "limits.Max"],
            ),
            ("const A, B = C, 1\nvar D = A", vec!["C", "A"]),
            (
                "func f(Max int, limits L) { g(Max, limits.Max) }",
                vec!["g"],
            ),
            (
                "func f() { _ = Max; Max := Max; _ = Max }",
                vec!["Max", "Max"],
            ),
            (
                "func f() { { const Max = 1; h(Max) }; h(Max) }",
                vec!["h", "h", "Max"],
            ),
            (
                "func f() { if Max := g(); Max > 1 { h(Max) } else { h(Max) }; h(Max) }",
                vec!["g", "h", "h", "h", "Max"],
            ),
            (
                "func f() { for i, Max := range xs { h(i, Max) } }",
                vec!["xs", "h"],
            ),
            (
                "func f() { switch Max := x.(type) { case int: h(Max) } }",
                vec!["x", "h"],
            ),
            (
                "func f() { select { case Max := <-c: h(Max) } }",
                vec!["c", "h"],
            ),
            (
                "func f() { g := func(Max int) { h(Max) }; h(Max) }",
                vec!["h", "h", "Max"],
            ),
            ("func f() (Max int) { Max = 1; return }", vec![]),
            // The field of a struct is not a value, the key of a map is.
            ("var a = T{Max: Max}", vec!["Max"]),
            ("var a = map[K]T{Max: {Max: Low}}", vec!["Max", "Low"]),
            ("var a = [...]T{Max: T{}}", vec!["Max"]),
            ("func f() { Max: for { break Max } }", vec![]),
            ("func f() [Max]int { return a.b.Max }", vec!["Max", "a.b"]),
        ] {
            assert_eq!(values(source), expected, "{source}");
        }
    }
}
