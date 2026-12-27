//! The names bound below the top level of a JS/TS file (parameters, variables, inner
//! functions) and where: inside, they hide what the file itself or an import calls so. Rust
//! keeps its own in the same way, read by `rust_names`.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use tree_sitter::Node;

use crate::extract::FUNCTION_KINDS;

/// The local names of a file.
#[derive(Default)]
pub(crate) struct LocalNames {
    /// Name -> where it is bound.
    bound: HashMap<String, Vec<Binding>>,
    /// JS/TS: the variables of the top level, which hide nothing.
    top: HashMap<String, Binding>,
}

struct Binding {
    /// The bytes where the name has this meaning, but for the scopes inside binding it again.
    scope: Range<usize>,
    /// The binding of the same name around this one: its index.
    around: Option<usize>,
    loaded: Loaded,
    of: ValueOf,
    /// The member of `of` it is: `a` in `{ a }` and `{ a: b }`.
    member: Option<String>,
    /// Where the definition starts of the function, class or enum it is.
    definition: Option<usize>,
    /// The class of the object it is made as: `Store` of `new Store()`.
    class: Option<String>,
}

impl Binding {
    /// That of a value of which nothing is known.
    fn plain(scope: Range<usize>) -> Self {
        Binding {
            scope,
            around: None,
            loaded: Loaded::No,
            of: ValueOf::Types(Rc::default()),
            member: None,
            definition: None,
            class: None,
        }
    }

    /// That of the variable `name` or of the function called so, declared by `binder`.
    fn declared(name: Node, binder: Node, scope: Range<usize>, source: &[u8]) -> Self {
        let mut binding = Self::plain(scope);
        if is_declared_function(name, binder) {
            binding.definition = Some(binder.start_byte());
        }
        if binder.kind() != "variable_declarator" || name.kind() != "identifier" {
            return binding;
        }
        let value = binder.child_by_field_name("value");
        match value.map_or("", |v| v.kind()) {
            // As in the query of the definitions.
            "arrow_function" | "function_expression" => {
                binding.definition = Some(binder.start_byte());
            }
            "new_expression" => {
                let class = value.and_then(|v| v.child_by_field_name("constructor"));
                let class = class.filter(|c| c.kind() == "identifier");
                binding.class = class.map(|c| c.utf8_text(source).unwrap_or("").to_string());
            }
            _ => {}
        }
        binding
    }

    /// The names of the types of the value; none when it is a member of that or a function.
    fn types(&self) -> &[String] {
        match &self.of {
            _ if self.member.is_some() || self.definition.is_some() => &[],
            ValueOf::Types(types) if !types.is_empty() => types,
            _ => self.class.as_slice(),
        }
    }
}

/// Whether a value is taken from a module loaded there: `const { a } = await import('./a')`.
#[derive(Clone)]
enum Loaded {
    No,
    Yes,
    /// It is if this variable, used at this byte, is.
    With(Rc<str>, usize),
}

/// What tells the types of the value a pattern matches.
#[derive(Clone)]
enum ValueOf {
    /// Those its annotation names; often none.
    Types(Rc<[String]>),
    /// It is a variable, used at this byte.
    Variable(Rc<str>, usize),
}

impl LocalNames {
    /// The names of `patterns` (or parameter lists), each with the root of its tree and bound
    /// in its scope if it is local.
    pub fn new(patterns: &[(Node, Node)], source: &[u8]) -> Self {
        let mut locals = Self::default();
        for &(root, pattern) in patterns {
            locals.bind(pattern, &ancestors(root, pattern), source);
        }
        locals.nested()
    }

    /// Those of the classes and enums that `names`, each with the root of its tree, declare
    /// below the top level or give to a class expression, bound inside it alone. Apart from
    /// the others: only the values are looked up here.
    pub fn of_classes(names: &[(Node, Node)], source: &[u8]) -> Self {
        let mut locals = Self::default();
        for &(root, name) in names {
            let around = ancestors(root, name);
            let Some((&class, around)) = around.split_first() else {
                continue;
            };
            let is_expression = class.kind() == "class";
            let scope = if is_expression {
                Some(class)
            } else {
                scope_among(around, true)
            };
            if let Some(scope) = scope {
                let mut binding = Binding::plain(scope.byte_range());
                binding.definition = (!is_expression).then_some(class.start_byte());
                locals.insert(name.utf8_text(source).unwrap_or("").to_string(), binding);
            }
        }
        locals.nested()
    }

    /// Those of a file of another language: each name with the code where it is bound.
    pub fn of_scopes(scopes: impl IntoIterator<Item = (String, Range<usize>)>) -> Self {
        let mut locals = Self::default();
        for (name, scope) in scopes {
            locals.insert(name, Binding::plain(scope));
        }
        locals.nested()
    }

    fn insert(&mut self, name: String, binding: Binding) {
        self.bound.entry(name).or_default().push(binding);
    }

    fn nested(mut self) -> Self {
        self.bound.values_mut().for_each(nest);
        self
    }

    fn bind(&mut self, pattern: Node, around: &[Node], source: &[u8]) {
        let Some(&binder) = around.first() else {
            return;
        };
        let Some(scope) = binding_scope(pattern, around) else {
            if binder.kind() == "variable_declarator" && pattern.kind() == "identifier" {
                let mut binding = Binding::declared(pattern, binder, 0..0, source);
                binding.of = value_of(pattern, Some(binder), source);
                let name = pattern.utf8_text(source).unwrap_or("");
                self.top.entry(name.to_string()).or_insert(binding);
            }
            return;
        };
        let loaded = loaded(pattern, around, source);
        let declarator = (binder.kind() == "variable_declarator").then_some(binder);
        let mut patterns = vec![pattern];
        let mut whole = Binding::declared(pattern, binder, scope.byte_range(), source);
        if pattern.kind() == "formal_parameters" {
            patterns = pattern.named_children(&mut pattern.walk()).collect();
        }
        for pattern in patterns {
            let of = value_of(pattern, declarator, source);
            let mut members = destructured(pattern, source);
            let mut names = Vec::new();
            pattern_names(pattern, source, &mut names);
            for name in names {
                let member = members.remove(&name);
                // Another name of a pattern is something in a member of the value.
                let is_known = member.is_some() || !is_destructuring(pattern);
                let mut binding = Binding::plain(scope.byte_range());
                (binding.definition, binding.class) = (whole.definition, whole.class.take());
                binding.loaded = loaded.clone();
                binding.member = member;
                if is_known {
                    binding.of = of.clone();
                }
                self.insert(name, binding);
            }
        }
    }

    /// The member that `name` stands for at `byte`, and the types of the value it is taken
    /// from: `run` of `Props` for `go` with `{ run: go }: Props`.
    pub fn member_at(&self, name: &str, byte: usize) -> Option<(&[String], &str)> {
        let binding = self.innermost(name, byte)?;
        let member = binding.member.as_deref()?;
        let types = match &binding.of {
            ValueOf::Types(types) => types,
            ValueOf::Variable(variable, at) => match self.innermost(variable, *at)? {
                Binding {
                    of: ValueOf::Types(types),
                    member: None,
                    ..
                } => types,
                _ => return None,
            },
        };
        (!types.is_empty()).then_some((types, member))
    }

    /// Where the definition starts of the function, class or enum that `name`, a local one, is
    /// at `byte`.
    pub fn definition_at(&self, name: &str, byte: usize) -> Option<usize> {
        self.innermost(name, byte)?.definition
    }

    /// Whether `name` at `byte` is the one bound here, not in `others`, by the code nearer to it.
    pub fn covers(&self, others: &Self, name: &str, byte: usize) -> bool {
        let start = |locals: &Self| locals.innermost(name, byte).map(|b| b.scope.start);
        // Both scopes are around `byte`: the inner one starts later.
        start(self).is_some_and(|own| start(others).is_none_or(|other| own >= other))
    }

    /// The names of the types of the value of `name`, a variable or a parameter, at `byte`.
    pub fn types_at(&self, name: &str, byte: usize) -> &[String] {
        let variable = |name: &str, byte| self.innermost(name, byte).or_else(|| self.top.get(name));
        let binding = variable(name, byte).map(|b| match &b.of {
            ValueOf::Variable(other, at) if b.member.is_none() => variable(other, *at),
            _ => Some(b),
        });
        binding.flatten().map_or(&[], Binding::types)
    }

    /// Whether `name` is a local one at `byte`.
    pub fn bound_at(&self, name: &str, byte: usize) -> bool {
        self.innermost(name, byte).is_some()
    }

    /// Whether `name` is a local one at `byte` that a module loaded there gives.
    pub fn is_loaded_at(&self, name: &str, byte: usize) -> bool {
        let binding = self.innermost(name, byte);
        binding.is_some_and(|b| match &b.loaded {
            Loaded::No => false,
            Loaded::Yes => true,
            Loaded::With(variable, at) => self
                .innermost(variable, *at)
                .is_some_and(|b| matches!(b.loaded, Loaded::Yes)),
        })
    }

    /// A name can have thousands of bindings in a minified file: they are not all read.
    fn innermost(&self, name: &str, byte: usize) -> Option<&Binding> {
        let bindings = self.bound.get(name)?;
        let last = bindings.partition_point(|b| b.scope.start <= byte);
        let mut binding = bindings.get(last.checked_sub(1)?)?;
        while binding.scope.end <= byte {
            binding = &bindings[binding.around?];
        }
        Some(binding)
    }
}

/// Sorts the bindings of a name by where they start, each after those around it, and links
/// it to them. Their scopes are nodes, or end with one: one is inside another or apart from it.
fn nest(bindings: &mut Vec<Binding>) {
    bindings.sort_by_key(|b| (b.scope.start, Reverse(b.scope.end)));
    // The first one of a scope tells what the name is.
    bindings.dedup_by(|b, first| b.scope == first.scope);
    let mut open: Vec<usize> = Vec::new();
    for i in 0..bindings.len() {
        let start = bindings[i].scope.start;
        while open
            .pop_if(|&mut o| bindings[o].scope.end <= start)
            .is_some()
        {}
        bindings[i].around = open.last().copied();
        open.push(i);
    }
}

/// Where a `let` or `const` (of a loop too) or the parameter of a `catch` ends.
const BLOCK_KINDS: &[&str] = &[
    "statement_block",
    "switch_body",
    "for_statement",
    "for_in_statement",
    "catch_clause",
];

/// What else than a function bounds a `var`.
const VAR_SCOPE_KINDS: &[&str] = &["class_static_block", "internal_module", "module"];

/// The nodes around `node`, from its parent to `root`. `Node::parent` also goes down from the
/// root, for each of them.
fn ancestors<'t>(root: Node<'t>, node: Node<'t>) -> Vec<Node<'t>> {
    let towards = |n: &Node<'t>| n.child_with_descendant(node).filter(|c| *c != node);
    let mut around: Vec<Node> = std::iter::successors(Some(root), towards).collect();
    around.reverse();
    around
}

/// Whether `name` is that of the function declaration `binder`: bound around it, not only
/// inside.
fn is_declared_function(name: Node, binder: Node) -> bool {
    name.kind() == "identifier"
        && matches!(
            binder.kind(),
            "function_declaration" | "generator_function_declaration"
        )
}

/// The scope of the names bound by `pattern`: the block around for the block-scoped ones,
/// the function for `var`, parameters and the name of a function expression; `None` at the
/// top level. The parameters of a type or signature (`(limit: number) => void`) are bound
/// in it alone.
fn binding_scope<'t>(pattern: Node<'t>, around: &[Node<'t>]) -> Option<Node<'t>> {
    let binder = *around.first()?;
    if pattern.kind() == "formal_parameters" {
        return (!binder.is_error()).then_some(binder);
    }
    let block_scoped = is_block_scoped(pattern, around);
    let own = usize::from(is_declared_function(pattern, binder));
    scope_among(&around[own..], block_scoped)
}

/// The first of the nodes `around` that bounds a name declared there.
fn scope_among<'t>(around: &[Node<'t>], block_scoped: bool) -> Option<Node<'t>> {
    let mut around = around.iter().copied();
    around.find(|n| {
        FUNCTION_KINDS.contains(&n.kind())
            || VAR_SCOPE_KINDS.contains(&n.kind())
            || (block_scoped && BLOCK_KINDS.contains(&n.kind()))
    })
}

fn is_block_scoped(pattern: Node, around: &[Node]) -> bool {
    let binder = around[0];
    match binder.kind() {
        "catch_clause" => true,
        "for_in_statement" => binder
            .child_by_field_name("kind")
            .is_some_and(|kind| kind.kind() != "var"),
        "variable_declarator" => around
            .get(1)
            .is_some_and(|declaration| declaration.kind() != "variable_declaration"),
        _ => is_declared_function(pattern, binder),
    }
}

/// Whether the names of `pattern` come from a `require(…)` or an `import(…)`, awaited or not,
/// or from a variable that does.
fn loaded(pattern: Node, around: &[Node], source: &[u8]) -> Loaded {
    let text = |n: Node| n.utf8_text(source).unwrap_or("").to_string();
    let mut value = match around.first() {
        Some(p) if p.kind() == "variable_declarator" => p.child_by_field_name("value"),
        _ => awaited_by(pattern, around, source),
    };
    while let Some(v) = value {
        value = match v.kind() {
            "await_expression" | "parenthesized_expression" => v.named_child(0),
            // `require('./a').f`
            "member_expression" => v.child_by_field_name("object"),
            "identifier" => return Loaded::With(text(v).into(), v.start_byte()),
            "call_expression" => {
                let called = v.child_by_field_name("function");
                let loads = |f: Node| f.kind() == "import" || text(f) == "require";
                return if called.is_some_and(loads) {
                    Loaded::Yes
                } else {
                    Loaded::No
                };
            }
            _ => None,
        };
    }
    Loaded::No
}

/// The promise whose value the parameters `pattern` take: `p` in `p.then((a) => …)`.
fn awaited_by<'t>(pattern: Node<'t>, around: &[Node<'t>], source: &[u8]) -> Option<Node<'t>> {
    let [callback, arguments, call, ..] = around else {
        return None;
    };
    if arguments.kind() != "arguments" || callback.child_by_field_name("name") == Some(pattern) {
        return None;
    }
    let called = call.child_by_field_name("function")?;
    let method = called.child_by_field_name("property")?;
    let is_then =
        arguments.named_child(0) == Some(*callback) && method.utf8_text(source) == Ok("then");
    called.child_by_field_name("object").filter(|_| is_then)
}

/// What `pattern`, of a variable if there is a `declarator`, matches: a value with an
/// annotation, or a variable.
fn value_of(pattern: Node, declarator: Option<Node>, source: &[u8]) -> ValueOf {
    let binder = declarator.unwrap_or(pattern);
    let mut types = Vec::new();
    if let Some(annotation) = binder.child_by_field_name("type") {
        named_types(annotation, source, &mut types);
    } else if let Some(value) = declarator.and_then(|d| d.child_by_field_name("value"))
        && value.kind() == "identifier"
    {
        let name = value.utf8_text(source).unwrap_or("");
        return ValueOf::Variable(name.into(), value.start_byte());
    }
    ValueOf::Types(types.into())
}

/// Generic types with the members of their first argument.
const TRANSPARENT_TYPES: &[&str] = &[
    "Partial",
    "Required",
    "Readonly",
    "Pick",
    "Omit",
    "PropsWithChildren",
    "PropsWithRef",
];

/// The names of the types whose members a value of `annotation` has.
fn named_types(annotation: Node, source: &[u8], out: &mut Vec<String>) {
    let text = |n: Node| n.utf8_text(source).unwrap_or("").to_string();
    match annotation.kind() {
        "type_identifier" => out.push(text(annotation)),
        "nested_type_identifier" => {
            out.extend(annotation.child_by_field_name("name").map(text));
        }
        "generic_type" => {
            let mut own = Vec::new();
            if let Some(name) = annotation.child_by_field_name("name") {
                named_types(name, source, &mut own);
            }
            let argument = annotation
                .child_by_field_name("type_arguments")
                .and_then(|arguments| arguments.named_child(0));
            match argument {
                Some(a) if own.iter().any(|n| TRANSPARENT_TYPES.contains(&n.as_str())) => {
                    named_types(a, source, out);
                }
                _ => out.extend(own),
            }
        }
        "type_annotation" | "union_type" | "intersection_type" | "parenthesized_type"
        | "readonly_type" => {
            for part in annotation.named_children(&mut annotation.walk()) {
                named_types(part, source, out);
            }
        }
        _ => {}
    }
}

/// The pattern of a parameter, without its annotation.
fn bare_pattern(pattern: Node) -> Node {
    match pattern.kind() {
        "required_parameter" | "optional_parameter" => {
            pattern.child_by_field_name("pattern").unwrap_or(pattern)
        }
        _ => pattern,
    }
}

fn is_destructuring(pattern: Node) -> bool {
    bare_pattern(pattern).kind() != "identifier"
}

/// The names an object pattern gives to the members of its value -> the member. Not those
/// of the patterns nested in it.
fn destructured(pattern: Node, source: &[u8]) -> HashMap<String, String> {
    let pattern = bare_pattern(pattern);
    let mut members = HashMap::new();
    if pattern.kind() != "object_pattern" {
        return members;
    }
    // `a` in `a` and `a = 1`
    let name = |n: Node| {
        let n = n.child_by_field_name("left").unwrap_or(n);
        matches!(
            n.kind(),
            "identifier" | "shorthand_property_identifier_pattern"
        )
        .then(|| n.utf8_text(source).unwrap_or("").to_string())
    };
    for part in pattern.named_children(&mut pattern.walk()) {
        if part.kind() != "pair_pattern" {
            members.extend(name(part).map(|n| (n.clone(), n)));
            continue;
        }
        let key = part
            .child_by_field_name("key")
            .filter(|k| k.kind() == "property_identifier");
        let value = part.child_by_field_name("value").and_then(name);
        if let (Some(key), Some(value)) = (key, value) {
            members.insert(value, key.utf8_text(source).unwrap_or("").to_string());
        }
    }
    members
}

/// Names bound by a parameter list or destructuring pattern (not default values or types).
pub(crate) fn pattern_names(node: Node, source: &[u8], out: &mut Vec<String>) {
    let text = |n: Node| n.utf8_text(source).unwrap_or("").to_string();
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => out.push(text(node)),
        "pair_pattern" => {
            if let Some(v) = node.child_by_field_name("value") {
                pattern_names(v, source, out);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(l) = node.child_by_field_name("left") {
                pattern_names(l, source, out);
            }
        }
        "required_parameter" | "optional_parameter" => {
            if let Some(p) = node.child_by_field_name("pattern") {
                pattern_names(p, source, out);
            }
        }
        "formal_parameters" | "object_pattern" | "array_pattern" | "rest_pattern" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                pattern_names(child, source, out);
            }
        }
        _ => {}
    }
}
