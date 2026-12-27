//! What a Go file calls things: its package, its imports, the names bound in its functions,
//! the names used as values, which may be functions, constants or variables of a package, and the types
//! it writes down, which tell whose method `New().Add(1)` calls.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::extract::{ValueUse, is_called};

#[derive(Debug, Clone, Default)]
pub(crate) struct GoNames {
    /// The name in the `package` clause.
    pub package: String,
    pub imports: Vec<GoImport>,
    /// `Limit`, or `limits.Max` where `limits` may be a package; not those of variables.
    pub values: Vec<ValueUse>,
    /// `s.Far`, not called, where something is known of the variable `s`.
    pub method_values: Vec<ValueUse>,
    pub locals: GoLocals,
    /// Where each function with one result starts -> its type.
    pub results: HashMap<usize, GoType>,
    /// Where each type starts -> what its definition gives it.
    pub members: HashMap<usize, GoMembers>,
    /// Where the value before `.method()` ends -> that value, when it is not just a name.
    pub receivers: HashMap<usize, GoExpr>,
}

/// A type by name, without its pointer and type arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoType {
    /// `store` in `*store.Item`
    pub package: Option<String>,
    pub name: String,
    pub byte: usize,
}

/// What the definition of a type gives it, besides the methods declared on it.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoMembers {
    /// The fields of a struct (an embedded type is one too), the methods of an interface.
    pub names: Vec<String>,
    pub embedded: Vec<GoType>,
    pub is_interface: bool,
    /// `type T Other`: it has the fields of `Other`.
    pub is_like_another: bool,
}

/// A value whose type may be known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GoExpr {
    /// `T{}`, `&T{}`, `new(T)`, `x.(*T)`, a parameter `x *T`
    Of(GoType),
    /// `New()`, or the conversion `T(x)`
    Call { name: String, byte: usize },
    /// `store.New()`, or `s.Add()` of a variable
    Selected {
        root: String,
        byte: usize,
        name: String,
    },
    /// The call of the method `name` of the value that ends at `on` (see `receivers`).
    Method { on: usize, name: String },
}

/// The names bound in the functions of a file: where, and to what if that is known.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoLocals(HashMap<String, Vec<Bound>>);

/// Where a name is bound, and to what if that is known.
type Bound = (Range<usize>, Option<GoExpr>);

impl GoLocals {
    fn insert(&mut self, name: String, scope: Range<usize>, value: Option<GoExpr>) {
        self.0.entry(name).or_default().push((scope, value));
    }

    /// What `name` is at `byte`: `None` when it is not a local name, `Some(None)` when it is
    /// one we know nothing about.
    pub fn at(&self, name: &str, byte: usize) -> Option<Option<&GoExpr>> {
        let scopes = self.0.get(name)?.iter();
        let around = scopes.filter(|(scope, _)| scope.contains(&byte));
        let innermost = around.max_by_key(|(scope, _)| scope.start)?;
        Some(innermost.1.as_ref())
    }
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

/// The name before the field of a selector: `s` in `s.Far` and `(*s).Far`.
fn pointed(operand: Node) -> Option<Node> {
    match operand.kind() {
        "identifier" => Some(operand),
        "parenthesized_expression" => pointed(operand.named_child(0)?),
        "unary_expression" if operand.child(0)?.kind() == "*" => {
            pointed(operand.child_by_field_name("operand")?)
        }
        _ => None,
    }
}

struct Reader<'t, 's> {
    source: &'s [u8],
    /// The nodes around the one being read, outermost first.
    around: Vec<Node<'t>>,
    names: GoNames,
    /// Where the names declared in functions are.
    bound: HashSet<usize>,
}

impl<'t> Reader<'t, '_> {
    fn finish(mut self) -> GoNames {
        let (bound, locals) = (&self.bound, &self.names.locals);
        let mut method_values = Vec::new();
        self.names.values.retain(|v| {
            let is_bound = bound.contains(&v.byte);
            let local = locals.at(&v.path[0], v.byte);
            if v.path.len() > 1 && !is_bound && !v.is_called && local.flatten().is_some() {
                method_values.push(v.clone());
            }
            !is_bound && local.is_none()
        });
        self.names.method_values = method_values;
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
                    let kind = node.child_by_field_name("type");
                    if node.kind() == "parameter_declaration" {
                        self.bind_type_arguments(kind, &function);
                    }
                    // `...T` is a slice, `[T any]` a type.
                    let kind = kind.filter(|_| node.kind() == "parameter_declaration");
                    let value = kind.and_then(|k| self.type_of(k)).map(GoExpr::Of);
                    self.bind_fields(node, "name", function, value);
                }
            }
            "function_declaration" | "method_declaration" => {
                if let Some(result) = self.result_of(node) {
                    self.names.results.insert(node.start_byte(), result);
                }
            }
            "call_expression" => {
                let function = node.child_by_field_name("function");
                let function = function.filter(|f| f.kind() == "selector_expression");
                let operand = function.and_then(|f| f.child_by_field_name("operand"));
                if let Some(operand) = operand.filter(|o| o.kind() != "identifier")
                    && let Some(value) = self.value_of(operand)
                {
                    self.names.receivers.insert(operand.end_byte(), value);
                }
            }
            "const_spec" | "var_spec" | "type_spec" | "type_alias" => {
                if node.kind() == "type_spec"
                    && let Some(kind) = node.child_by_field_name("type")
                {
                    let members = self.members_of(kind);
                    self.names.members.insert(node.start_byte(), members);
                }
                if let Some(end) = self.block_end() {
                    // A type can name itself.
                    let start = match node.kind() {
                        "const_spec" | "var_spec" => node.end_byte(),
                        _ => node.start_byte(),
                    };
                    let kind = node.child_by_field_name("type");
                    let kind = kind.filter(|_| node.kind() == "var_spec");
                    let value = match kind {
                        Some(kind) => self.type_of(kind).map(GoExpr::Of),
                        None => self.only_value(node, "name", "value"),
                    };
                    self.bind_fields(node, "name", start..end, value);
                }
            }
            "short_var_declaration" | "receive_statement" | "range_clause" => {
                // `for a.b = range c` and `case a.b = <-c` set a variable.
                let is_new = node.kind() == "short_var_declaration" || self.has_token(node, ":=");
                if is_new && let Some(end) = self.block_end() {
                    let value = match node.kind() {
                        "short_var_declaration" => self.only_value(node, "left", "right"),
                        _ => None,
                    };
                    self.bind_fields(node, "left", node.end_byte()..end, value);
                }
            }
            "type_switch_statement" => {
                let value = node.child_by_field_name("value");
                let start = value.map_or(node.start_byte(), |v| v.end_byte());
                self.bind_fields(node, "alias", start..node.end_byte(), None);
            }
            "identifier" if self.is_value(node) && self.text(node) != "_" => {
                self.add_value(vec![self.text(node)], node);
            }
            "selector_expression" => {
                let operand = node.child_by_field_name("operand");
                let field = node.child_by_field_name("field");
                if let (Some(operand), Some(field)) = (operand.and_then(pointed), field) {
                    self.add_value(vec![self.text(operand), self.text(field)], node);
                }
            }
            _ => {}
        }
        true
    }

    /// Adds the use of `path`, written as `node`.
    fn add_value(&mut self, path: Vec<String>, node: Node) {
        let is_called = is_called(node, &self.around);
        let value = ValueUse::new(path, node);
        self.names.values.push(ValueUse { is_called, ..value });
    }

    /// The type written as `node`; `None` when it has no name, as a slice or a function.
    fn type_of(&self, node: Node) -> Option<GoType> {
        let named = |package: Option<Node>, name: Node| GoType {
            package: package.map(|p| self.text(p)),
            name: self.text(name),
            byte: node.start_byte(),
        };
        match node.kind() {
            "type_identifier" => Some(named(None, node)),
            "qualified_type" => Some(named(
                node.child_by_field_name("package"),
                node.child_by_field_name("name")?,
            )),
            "pointer_type" | "parenthesized_type" => self.type_of(node.named_child(0)?),
            "generic_type" => self.type_of(node.child_by_field_name("type")?),
            _ => None,
        }
    }

    /// What the definition `kind` of a type gives it.
    fn members_of(&self, kind: Node) -> GoMembers {
        let mut members = GoMembers {
            is_interface: kind.kind() == "interface_type",
            is_like_another: self.type_of(kind).is_some(),
            ..GoMembers::default()
        };
        let list = match kind.kind() {
            "struct_type" => kind.named_child(0),
            "interface_type" => Some(kind),
            _ => None,
        };
        let Some(list) = list else { return members };
        for member in list.named_children(&mut list.walk()) {
            let mut cursor = member.walk();
            let names = member.children_by_field_name("name", &mut cursor);
            // The commas have the field too.
            let names = names.filter(|n| n.is_named()).map(|n| self.text(n));
            let before = members.names.len();
            members.names.extend(names);
            if members.names.len() > before {
                continue;
            }
            let embedded = match member.kind() {
                "field_declaration" => member.child_by_field_name("type"),
                "type_elem" if member.named_child_count() == 1 => member.named_child(0),
                _ => None,
            };
            if let Some(embedded) = embedded.and_then(|t| self.type_of(t)) {
                if !members.is_interface {
                    members.names.push(embedded.name.clone());
                }
                members.embedded.push(embedded);
            }
        }
        members
    }

    /// The type of the result of `function`, if it has one only.
    fn result_of(&self, function: Node) -> Option<GoType> {
        let result = function.child_by_field_name("result")?;
        if result.kind() != "parameter_list" {
            return self.type_of(result);
        }
        let only = result
            .named_child(0)
            .filter(|_| result.named_child_count() == 1)?;
        let names = only
            .children_by_field_name("name", &mut only.walk())
            .count();
        (names <= 1).then(|| {
            only.child_by_field_name("type")
                .and_then(|t| self.type_of(t))
        })?
    }

    /// What is known of the value of the expression `node`.
    fn value_of(&self, node: Node) -> Option<GoExpr> {
        match node.kind() {
            "parenthesized_expression" => self.value_of(node.named_child(0)?),
            "unary_expression" => {
                let operator = self.text(node.child_by_field_name("operator")?);
                let operand = node.child_by_field_name("operand")?;
                matches!(operator.as_str(), "&" | "*").then(|| self.value_of(operand))?
            }
            "composite_literal" | "type_assertion_expression" => {
                let kind = node.child_by_field_name("type")?;
                self.type_of(kind).map(GoExpr::Of)
            }
            "call_expression" => self.result_of_call(node),
            _ => None,
        }
    }

    fn result_of_call(&self, call: Node) -> Option<GoExpr> {
        let mut function = call.child_by_field_name("function")?;
        // `New[int]()`
        if function.kind() == "index_expression" {
            function = function.child_by_field_name("operand")?;
        }
        if function.kind() == "identifier" {
            let name = self.text(function);
            if name == "new" {
                let arguments = call.child_by_field_name("arguments")?;
                return self.type_of(arguments.named_child(0)?).map(GoExpr::Of);
            }
            let byte = function.start_byte();
            return Some(GoExpr::Call { name, byte });
        }
        if function.kind() != "selector_expression" {
            return None;
        }
        let operand = function.child_by_field_name("operand")?;
        let name = self.text(function.child_by_field_name("field")?);
        Some(match operand.kind() {
            "identifier" => GoExpr::Selected {
                root: self.text(operand),
                byte: operand.start_byte(),
                name,
            },
            _ => GoExpr::Method {
                on: operand.end_byte(),
                name,
            },
        })
    }

    /// The value given to the only name in the field `names` of `node`.
    fn only_value(&self, node: Node, names: &str, values: &str) -> Option<GoExpr> {
        let only = |field: &str| {
            let mut cursor = node.walk();
            let mut parts = node.children_by_field_name(field, &mut cursor);
            let part = parts.next().filter(|_| parts.next().is_none())?;
            match part.kind() {
                "expression_list" if part.named_child_count() == 1 => part.named_child(0),
                "expression_list" => None,
                _ => Some(part),
            }
        };
        only(names)?;
        self.value_of(only(values)?)
    }

    /// Binds the type parameters of a receiver, `T` in `func (s *Set[T]) Get() T`.
    fn bind_type_arguments(&mut self, receiver: Option<Node>, scope: &Range<usize>) {
        let is_receiver = self.around.len() >= 2 && {
            let method = self.around[self.around.len() - 2];
            method.kind() == "method_declaration"
                && method.child_by_field_name("receiver") == self.around.last().copied()
        };
        let mut kind = receiver.filter(|_| is_receiver);
        while let Some(pointer) = kind.filter(|k| k.kind() == "pointer_type") {
            kind = pointer.named_child(0);
        }
        let arguments = kind.and_then(|k| k.child_by_field_name("type_arguments"));
        let Some(arguments) = arguments else { return };
        let mut cursor = arguments.walk();
        for argument in arguments.named_children(&mut cursor) {
            let name = self.text(argument);
            self.names.locals.insert(name, scope.clone(), None);
        }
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

    /// Binds in `scope` the names in the `field` of `node`, to `value` if known.
    fn bind_fields(&mut self, node: Node, field: &str, scope: Range<usize>, value: Option<GoExpr>) {
        let mut cursor = node.walk();
        for name in node.children_by_field_name(field, &mut cursor) {
            if name.kind() == "expression_list" {
                let mut cursor = name.walk();
                for name in name.named_children(&mut cursor) {
                    self.bind(name, &scope, value.clone());
                }
            } else if name.is_named() {
                self.bind(name, &scope, value.clone());
            }
        }
    }

    fn bind(&mut self, name: Node, scope: &Range<usize>, value: Option<GoExpr>) {
        self.bound.insert(name.start_byte());
        let name = self.text(name);
        self.names.locals.insert(name, scope.clone(), value);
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
    fn the_one_result_of_a_function_is_read() {
        for (source, result) in [
            ("func f() *C { }", Some("C")),
            ("func f() (c C) { }", Some("C")),
            ("func f() k.C[int] { }", Some("k.C")),
            ("func (c *C) f() (*C) { }", Some("C")),
            ("func f() (C, error) { }", None),
            ("func f() (a, b C) { }", None),
            ("func f() []C { }", None),
            ("func f() { }", None),
        ] {
            let results = read(source).results;
            let shown = results.values().next().map(|t| match &t.package {
                Some(package) => format!("{package}.{}", t.name),
                None => t.name.clone(),
            });
            assert_eq!(shown.as_deref(), result, "{source}");
        }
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
