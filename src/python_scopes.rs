//! The names bound in the scopes of a Python file, to tell a local `settings` from the
//! module's constant of the same name, and an imported name from one bound again.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::python_values::PythonRoot;

/// The scopes of a file, in source order (an outer one comes first).
pub(crate) struct PythonScopes<'s> {
    source: &'s [u8],
    /// The module is the first.
    scopes: Vec<Scope<'s>>,
    /// Name imported for the module or a function -> the module it comes from (empty for
    /// `import name`).
    imports: HashMap<&'s str, &'s str>,
    /// Every import, in source order, with the scope it is in.
    declared: Vec<(usize, PythonImport)>,
    /// The names that a scope binds otherwise than by importing them.
    rebound: HashSet<(usize, &'s str)>,
    /// Those of them bound by something else than a definition.
    assigned: HashSet<(usize, &'s str)>,
    /// The functions and classes that a scope defines: name -> where they start.
    defined: HashMap<(usize, &'s str), Vec<usize>>,
    /// Where the names being bound are.
    bound_at: HashSet<usize>,
}

/// What an `import` brings in scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PythonImport {
    /// As written: `pkg.mod`, `.mod`.
    pub module: String,
    pub what: Imported,
    /// The name it has here (`*` for `Imported::All`).
    pub name: String,
    /// Not in a function or class.
    pub of_module: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Imported {
    /// `import m`, `import m as n`
    Module,
    /// `from m import name`
    Member(String),
    /// `from m import *`
    All,
}

impl PythonImport {
    /// Whether the name given here is another than the one it has.
    pub fn is_alias(&self) -> bool {
        match &self.what {
            // `import a.b` is an import of `a`.
            Imported::Module => self.module != self.name,
            Imported::Member(member) => *member != self.name,
            Imported::All => false,
        }
    }
}

/// The imports an imported name may stand for where it is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportedName {
    /// Indexes in `PythonScopes::into_imports`.
    pub imports: Vec<usize>,
    /// Its scope binds it only once.
    pub is_sure: bool,
}

const MODULE: usize = 0;

struct Scope<'s> {
    kind: ScopeKind,
    bytes: Range<usize>,
    /// The iterable of a comprehension's first `for`, evaluated in the scope around it.
    iterable: Range<usize>,
    parent: Option<usize>,
    /// Names bound here -> whether they are local (not under `global`).
    names: HashMap<&'s str, bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Module,
    Function,
    /// Its names are not visible in the scopes inside.
    Class,
    Comprehension,
}

impl Scope<'_> {
    fn contains(&self, byte: usize) -> bool {
        self.bytes.contains(&byte) && !self.iterable.contains(&byte)
    }
}

impl<'s> PythonScopes<'s> {
    pub fn new(tree: &Tree, source: &'s [u8]) -> Self {
        let mut scopes = PythonScopes {
            source,
            scopes: vec![Scope {
                kind: ScopeKind::Module,
                bytes: 0..usize::MAX,
                iterable: 0..0,
                parent: None,
                names: HashMap::new(),
            }],
            imports: HashMap::new(),
            declared: Vec::new(),
            rebound: HashSet::new(),
            assigned: HashSet::new(),
            defined: HashMap::new(),
            bound_at: HashSet::new(),
        };
        let mut cursor = tree.walk();
        let mut current = MODULE;
        loop {
            let node = cursor.node();
            current = scopes.enclosing(current, |s| node.start_byte() < s.bytes.end);
            for kind in opened_scopes(node, cursor.field_name()) {
                current = scopes.open(node, kind, current);
            }
            scopes.bind_names_of(node, current);
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return scopes;
                }
            }
        }
    }

    /// Whether `name`, used at `byte`, is bound by a scope around it, not by the module.
    /// Names imported inside a function are not local: they stand for the imported ones.
    pub fn is_local(&self, name: &str, byte: usize) -> bool {
        self.binding(name, byte).is_some_and(|(_, local)| local)
    }

    /// The scope inside the module that binds `name` for a use at `byte`, and whether the
    /// name is local to it (not under `global`).
    fn binding(&self, name: &str, byte: usize) -> Option<(usize, bool)> {
        let last_started = self.scopes.partition_point(|s| s.bytes.start <= byte);
        let innermost = self.enclosing(last_started - 1, |s| s.contains(byte));
        let mut around = innermost;
        while let Some(parent) = self.scopes[around].parent {
            let scope = &self.scopes[around];
            let visible = scope.kind != ScopeKind::Class || around == innermost;
            if let Some(&local) = scope.names.get(name).filter(|_| visible) {
                return Some((around, local));
            }
            around = self.enclosing(parent, |s| s.contains(byte));
        }
        None
    }

    /// The imports that `name`, used at `byte`, may stand for; `None` when it is bound there
    /// by something else. A name imported in a function without an alias counts for the whole
    /// module, as in `is_local`.
    pub fn imported(&self, name: &str, byte: usize) -> Option<ImportedName> {
        let local = self.binding(name, byte).filter(|&(_, local)| local);
        let scope = local.map_or(MODULE, |(scope, _)| scope);
        let is_there = |(of, import): &(usize, PythonImport)| {
            import.name == name && (*of == scope || (scope == MODULE && !import.is_alias()))
        };
        let declared = self.declared.iter().enumerate();
        let imports: Vec<usize> = declared
            .filter(|(_, d)| is_there(d))
            .map(|(i, _)| i)
            .collect();
        (!imports.is_empty()).then(|| ImportedName {
            is_sure: imports.len() == 1 && !self.rebound.contains(&(scope, name)),
            imports,
        })
    }

    /// Whether the name at `byte` is being bound there, not used.
    pub fn is_bound_at(&self, byte: usize) -> bool {
        self.bound_at.contains(&byte)
    }

    /// What `name`, used at `byte`, is when it may be a function, a class or a module, and
    /// whether nothing else binds it in its scope. `None` for a variable or a parameter.
    pub fn root_of(&self, name: &str, byte: usize) -> Option<(PythonRoot, bool)> {
        let local = self.binding(name, byte).filter(|&(_, local)| local);
        let scope = local.map_or(MODULE, |(scope, _)| scope);
        let imported = self.imported(name, byte);
        if let Some(starts) = self.defined.get(&(scope, name)) {
            let is_sure = imported.is_none() && !self.assigned.contains(&(scope, name));
            let root = match scope {
                MODULE => PythonRoot::Module,
                _ => PythonRoot::Defined(starts.clone()),
            };
            return Some((root, is_sure));
        }
        if let Some(imported) = imported {
            return Some((PythonRoot::Imported(imported.imports), imported.is_sure));
        }
        if scope != MODULE {
            return matches!(name, "self" | "cls").then_some((PythonRoot::Instance, true));
        }
        let may_come = self.has_open_import() && !self.assigned.contains(&(MODULE, name));
        may_come.then_some((PythonRoot::Module, true))
    }

    /// The names for which `root_of` may give something; `None` when any may.
    pub fn roots(&self) -> Option<HashSet<&str>> {
        let defined = self.defined.keys().map(|&(_, name)| name);
        let names = self.imported_names().into_iter().chain(defined);
        (!self.has_open_import()).then(|| names.chain(["self", "cls"]).collect())
    }

    /// Whether the module has an `import *`.
    fn has_open_import(&self) -> bool {
        let mut declared = self.declared.iter();
        declared.any(|(of, import)| *of == MODULE && import.what == Imported::All)
    }

    /// The names that some import binds.
    pub fn imported_names(&self) -> HashSet<&str> {
        let declared = self.declared.iter();
        declared.map(|(_, import)| import.name.as_str()).collect()
    }

    pub fn into_imports(self) -> Vec<PythonImport> {
        self.declared
            .into_iter()
            .map(|(_, import)| import)
            .collect()
    }

    /// The imported names that the module also binds in another way, anywhere in the file:
    /// which of the two a use means is not known.
    pub fn rebound_imports(&self) -> impl Iterator<Item = &'s str> {
        let module = &self.scopes[MODULE].names;
        let imported = self.imports.keys().copied();
        imported.filter(|name| module.contains_key(name))
    }

    /// The first scope from `from` outwards that satisfies `accept`, else the module.
    fn enclosing(&self, from: usize, accept: impl Fn(&Scope) -> bool) -> usize {
        std::iter::successors(Some(from), |&i| self.scopes[i].parent)
            .find(|&i| accept(&self.scopes[i]))
            .unwrap_or(MODULE)
    }

    fn open(&mut self, node: Node, kind: ScopeKind, parent: usize) -> usize {
        let iterable = (kind == ScopeKind::Comprehension)
            .then(|| first_iterable(node))
            .flatten();
        self.scopes.push(Scope {
            kind,
            bytes: node.byte_range(),
            iterable: iterable.map_or(0..0, |n| n.byte_range()),
            parent: Some(parent),
            names: HashMap::new(),
        });
        let scope = self.scopes.len() - 1;
        if kind == ScopeKind::Function {
            let function = node.parent();
            self.bind_pattern(
                function.and_then(|f| f.child_by_field_name("parameters")),
                scope,
            );
        }
        scope
    }

    /// Binds in `scope` the names that `node` itself binds there.
    fn bind_names_of(&mut self, node: Node, scope: usize) {
        match node.kind() {
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                self.bind_pattern(node.child_by_field_name("left"), scope)
            }
            "function_definition" | "class_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.bind_at(name, scope);
                    let of_scope = (scope, self.text(name));
                    let starts = self.defined.entry(of_scope).or_default();
                    starts.push(node.start_byte());
                }
            }
            // `:=` in a comprehension binds in the function around it.
            "named_expression" => {
                let function = self.enclosing(scope, |s| s.kind != ScopeKind::Comprehension);
                self.bind_pattern(node.child_by_field_name("name"), function)
            }
            "import_statement" | "import_from_statement" => self.bind_imports(node, scope),
            // `with … as x`, `except … as x`; in a `case` the name is the last child.
            "as_pattern" => {
                let target = node.child_by_field_name("alias");
                self.bind_pattern(target.or_else(|| last_named_child(node)), scope)
            }
            // `case x:`, `case C(key=x):`.
            "case_pattern" | "keyword_pattern" | "splat_pattern" => {
                self.bind_pattern(last_named_child(node), scope)
            }
            "global_statement" => {
                let mut cursor = node.walk();
                for name in node.named_children(&mut cursor) {
                    let name = self.text(name);
                    self.scopes[MODULE].names.insert(name, true);
                    self.rebound.insert((MODULE, name));
                    self.assigned.insert((MODULE, name));
                    self.scopes[scope].names.insert(name, false);
                }
            }
            _ => {}
        }
    }

    /// Binds the names of an import in `scope`. Only those given with `as` are local there:
    /// the others stand for what they are called in their module.
    fn bind_imports(&mut self, import: Node, scope: usize) {
        let module = import.child_by_field_name("module_name");
        let module = module.map_or("", |m| self.text(m));
        self.declare_imports(import, module, scope);
        let mut cursor = import.walk();
        for name in import.children_by_field_name("name", &mut cursor) {
            let alias = name.child_by_field_name("alias");
            if let Some(alias) = alias {
                self.bind(self.text(alias), scope);
            }
            if alias.is_some() && scope != MODULE {
                continue;
            }
            // `import a.b` binds `a`.
            let Some(name) = alias.or_else(|| name.named_child(0)) else {
                continue;
            };
            let name = self.text(name);
            if *self.imports.entry(name).or_insert(module) != module {
                // Two sources: the second import binds the name again.
                self.scopes[MODULE].names.insert(name, true);
            }
        }
    }

    /// Adds to `declared` what `import` brings in `scope`, from `module` for a `from` one.
    fn declare_imports(&mut self, import: Node, module: &str, scope: usize) {
        let mut add = |module: &str, what: Imported, name: &str| {
            let import = PythonImport {
                module: module.to_string(),
                what,
                name: name.to_string(),
                of_module: scope == MODULE,
            };
            self.declared.push((scope, import));
        };
        let mut cursor = import.walk();
        for child in import.named_children(&mut cursor) {
            if child.kind() == "wildcard_import" {
                add(module, Imported::All, "*");
            }
        }
        let text = |n: Node| n.utf8_text(self.source).unwrap_or("");
        for name in import.children_by_field_name("name", &mut cursor) {
            let alias = name.child_by_field_name("alias").map(text);
            let own = text(name.child_by_field_name("name").unwrap_or(name));
            if import.kind() == "import_from_statement" {
                add(
                    module,
                    Imported::Member(own.to_string()),
                    alias.unwrap_or(own),
                );
            } else if let Some(alias) = alias {
                add(own, Imported::Module, alias);
            } else {
                let root = own.split('.').next().unwrap_or(own);
                add(root, Imported::Module, root);
            }
        }
    }

    fn bind(&mut self, name: &'s str, scope: usize) {
        // `global` wins wherever it is.
        self.scopes[scope].names.entry(name).or_insert(true);
    }

    /// Binds in `scope` the name written as `node`.
    fn bind_at(&mut self, node: Node, scope: usize) {
        let name = self.text(node);
        self.bound_at.insert(node.start_byte());
        self.rebound.insert((scope, name));
        self.bind(name, scope);
    }

    /// Binds in `scope` the names of a parameter list or assignment target.
    fn bind_pattern(&mut self, pattern: Option<Node>, scope: usize) {
        let Some(pattern) = pattern else { return };
        match pattern.kind() {
            "identifier" => {
                self.bind_at(pattern, scope);
                self.assigned.insert((scope, self.text(pattern)));
            }
            "default_parameter" | "typed_default_parameter" => {
                self.bind_pattern(pattern.child_by_field_name("name"), scope)
            }
            "typed_parameter" => self.bind_pattern(pattern.named_child(0), scope),
            // In a `case`, `x` binds and `a.b` compares.
            "dotted_name" if pattern.named_child_count() == 1 => {
                self.bind_pattern(pattern.named_child(0), scope)
            }
            "parameters"
            | "lambda_parameters"
            | "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "dictionary_splat_pattern"
            | "as_pattern_target"
            | "tuple"
            | "list" => {
                let mut cursor = pattern.walk();
                for child in pattern.named_children(&mut cursor) {
                    self.bind_pattern(Some(child), scope);
                }
            }
            _ => {}
        }
    }

    fn text(&self, node: Node) -> &'s str {
        node.utf8_text(self.source).unwrap_or("")
    }
}

/// The kinds of scope `node` is, outermost first: two for a comprehension that is the whole
/// body of a lambda.
fn opened_scopes(node: Node, field: Option<&str>) -> impl Iterator<Item = ScopeKind> {
    let body = (field == Some("body")).then(|| body_scope(node)).flatten();
    let is_comprehension = matches!(
        node.kind(),
        "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    );
    body.into_iter()
        .chain(is_comprehension.then_some(ScopeKind::Comprehension))
}

/// The scope of a function or class is its body: default values, annotations and base
/// classes belong to the scope around.
fn body_scope(body: Node) -> Option<ScopeKind> {
    match body.parent()?.kind() {
        "function_definition" | "lambda" => Some(ScopeKind::Function),
        "class_definition" => Some(ScopeKind::Class),
        _ => None,
    }
}

fn last_named_child(node: Node) -> Option<Node> {
    let last = node.named_child_count().checked_sub(1)?;
    node.named_child(last as _)
}

fn first_iterable(comprehension: Node) -> Option<Node> {
    let mut cursor = comprehension.walk();
    let first_for = comprehension
        .named_children(&mut cursor)
        .find(|c| c.kind() == "for_in_clause")?;
    first_for.child_by_field_name("right")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::parse;
    use crate::lang::Lang;

    /// Whether each `S.` in `source` is local.
    fn local_uses(source: &str) -> Vec<bool> {
        let tree = parse("x.py", Lang::Python, source.as_bytes()).unwrap();
        let scopes = PythonScopes::new(&tree, source.as_bytes());
        source
            .match_indices("S.")
            .map(|(byte, _)| scopes.is_local("S", byte))
            .collect()
    }

    #[test]
    fn every_kind_of_binding_is_local_to_its_function() {
        for binding in [
            "S = 1",
            "S: int = 1",
            "a = S = 1",
            "S += 1",
            "a, (b, *S) = c",
            "[S, b] = c",
            "for S in c: pass",
            "for a, S in c: pass",
            "with c as S: pass",
            "with c as (a, S): pass",
            "if (S := c): pass",
            "a = [b for b in c if (S := b)]",
            "def S(): pass",
            "class S: pass",
            "nonlocal S; S = 1",
        ] {
            let src = format!("def f():\n    {binding}\n    S.x\nS.x\n");
            assert_eq!(local_uses(&src), [true, false], "{binding}");
        }
        let except = "def f():\n    try: pass\n    except E as S: pass\n    S.x\nS.x\n";
        assert_eq!(local_uses(except), [true, false]);
    }

    #[test]
    fn every_kind_of_parameter_is_local() {
        for parameter in ["S", "S: T", "S=1", "S: T = 1", "*S", "**S", "*S: T", "*, S"] {
            let src = format!("def f(a, {parameter}):\n    S.x\nS.x\n");
            assert_eq!(local_uses(&src), [true, false], "{parameter}");
        }
        for parameter in ["S", "S=1", "*S", "**S"] {
            let src = format!("(lambda a, {parameter}: S.x, S.x)\n");
            assert_eq!(local_uses(&src), [true, false], "{parameter}");
        }
    }

    #[test]
    fn match_patterns_bind_names() {
        for (pattern, local) in [
            ("S", true),
            ("[a, *S]", true),
            ("{\"k\": S, **r}", true),
            ("C(k=S)", true),
            ("C(S=1)", false),
            ("C(k=a.S)", false),
            ("C() as S", true),
            ("S(a)", false),
            ("a.S", false),
        ] {
            let src = format!("def f(v):\n    match v:\n        case {pattern}: S.x\n");
            assert_eq!(local_uses(&src), [local], "{pattern}");
        }
    }

    #[test]
    fn names_that_are_not_bound_are_not_local() {
        for body in [
            "S.x = 1",
            "S[\"x\"] = 1; S.x",
            "g(S=1); S.x",
            "global S; S = 1; S.x",
            "S = 1; global S; S.x",
            "from m import S; S.x",
        ] {
            let src = format!("def f():\n    {body}\n");
            assert_eq!(local_uses(&src), [false], "{body}");
        }
    }

    #[test]
    fn an_import_with_an_alias_is_local_to_its_function() {
        for import in ["import m as S", "from m import a as S"] {
            let src = format!("def f():\n    {import}\n    S.x\nS.x\n");
            assert_eq!(local_uses(&src), [true, false], "{import}");
        }
    }

    #[test]
    fn imported_names_bound_again_by_the_module() {
        for (src, rebound) in [
            ("from m import S\nS = f(S)", true),
            ("from m import S\nS |= {}", true),
            ("if a:\n    from m import S\nelse:\n    S = 1", true),
            (
                "try:\n    from m import S\nexcept E:\n    class S: pass",
                true,
            ),
            ("from m import S\ndef S(): pass", true),
            ("from m import S\nfor S in b: pass", true),
            ("from m import S\nif (S := 1): pass", true),
            ("from m import S\nfrom n import S", true),
            ("from m import S\nfrom n import a as S", true),
            ("from m import S\nimport n as S", true),
            ("from m import S\nimport S", true),
            ("from n import a as S\nS = {}", true),
            ("S = {}\ndef f():\n    from m import S", true),
            ("from m import S\ndef f():\n    global S\n    S = 1", true),
            // Only once, or elsewhere.
            ("from m import S", false),
            ("from m import S\nfrom m import S, T", false),
            ("from m import S\nS.x = 1; S[\"x\"] = 1; f(S=1)", false),
            ("from m import S\ndef f(S): S = 1", false),
            ("from m import S\nclass C:\n    S = 1", false),
            ("from m import S\na = [S for S in b]", false),
            ("from m import S\ndef f():\n    from n import a as S", false),
            ("import T.S\nS = 1", false),
            ("S = 1\nS = 2", false),
        ] {
            let tree = parse("x.py", Lang::Python, src.as_bytes()).unwrap();
            let scopes = PythonScopes::new(&tree, src.as_bytes());
            assert_eq!(scopes.rebound_imports().any(|n| n == "S"), rebound, "{src}");
        }
    }

    #[test]
    fn a_name_stands_for_the_imports_of_its_scope() {
        // The imports that the last `S.` may stand for, and whether it is sure.
        let imported = |source: &str| {
            let tree = parse("x.py", Lang::Python, source.as_bytes()).unwrap();
            let scopes = PythonScopes::new(&tree, source.as_bytes());
            let found = scopes.imported("S", source.rfind("S.").unwrap());
            let imports = scopes.into_imports();
            found.map(|f| {
                let modules = f.imports.iter().map(|&i| imports[i].module.clone());
                (modules.collect::<Vec<_>>().join(" "), f.is_sure)
            })
        };
        let some = |modules: &str, is_sure| Some((modules.to_string(), is_sure));
        for (source, expected) in [
            ("from m import a as S\nS.x", some("m", true)),
            ("import m.n as S\ndef f(): S.x", some("m.n", true)),
            ("from .m import S\ndef f(): S.x", some(".m", true)),
            (
                "def f():\n    from m import a as S\n    S.x",
                some("m", true),
            ),
            ("def f():\n    from m import a as S\nS.x", None),
            (
                "from m import a as S\ndef f():\n    from n import a as S\n    S.x",
                some("n", true),
            ),
            ("from m import a as S\ndef f(S): S.x", None),
            ("from m import a as S\n[S.x for S in b]", None),
            (
                "try:\n    from m import a as S\nexcept E:\n    from n import a as S\nS.x",
                some("m n", false),
            ),
            (
                "try:\n    from m import a as S\nexcept E:\n    S = None\nS.x",
                some("m", false),
            ),
            ("from m import *\nS.x", None),
        ] {
            assert_eq!(imported(source), expected, "{source}");
        }
    }

    #[test]
    fn imports_with_another_name_are_aliases() {
        let source = "import a, b.c, d as e, f.g as f\nfrom .h import i, j as k\nfrom l import *\n";
        let tree = parse("x.py", Lang::Python, source.as_bytes()).unwrap();
        let imports = PythonScopes::new(&tree, source.as_bytes()).into_imports();
        let described = imports.iter().map(|i| (i.name.as_str(), i.is_alias()));
        assert_eq!(
            described.collect::<Vec<_>>(),
            [
                ("a", false),
                ("b", false),
                ("e", true),
                ("f", true),
                ("i", false),
                ("k", true),
                ("*", false),
            ]
        );
    }

    #[test]
    fn module_bindings_are_not_local() {
        let src = "S = 1\nfor S in c: S.x\nif (S := 1): S.x\na = [S.x for b in c if (S := b)]\n";
        assert_eq!(local_uses(src), [false, false, false]);
    }

    #[test]
    fn functions_see_the_names_of_the_functions_around() {
        let src = "def f(S):\n    def g():\n        return S.x\n    return lambda: S.x\n\
                   def h():\n    def g(S): pass\n    return S.x\n";
        assert_eq!(local_uses(src), [true, true, false]);
        let global =
            "def f(S):\n    def g():\n        global S\n        return lambda: S.x\n    S.x\n";
        assert_eq!(local_uses(global), [false, true]);
    }

    #[test]
    fn signatures_belong_to_the_scope_around() {
        let src = "@S.x\ndef f(S=S.x, a=lambda S: S.x) -> S.x: S.x\nclass C(S.x):\n    S = 1\n";
        assert_eq!(local_uses(src), [false, false, true, false, true, false]);
    }

    #[test]
    fn class_names_are_not_visible_in_its_methods() {
        let src =
            "class C:\n    S = 1\n    S.x\n    def f(self): S.x\n    a = [S.x for b in S.y]\n";
        assert_eq!(local_uses(src), [true, false, false, true]);
    }

    #[test]
    fn comprehension_names_are_local_to_it() {
        for comprehension in [
            "[S.x for S in S.y]",
            "{S.x for S in S.y}",
            "(S.x for S in S.y)",
            "{S.x: 1 for S in S.y}",
            "[S.x for a, S in S.y]",
        ] {
            let src = format!("{comprehension}\nS.x\n");
            assert_eq!(local_uses(&src), [true, false, false], "{comprehension}");
        }
        // As the body of a lambda, it sees the parameters, its iterable too.
        for (lambda, local) in [
            ("lambda S: [S.x for b in c]", true),
            ("lambda S: [b for b in S.x]", true),
            ("lambda S: {b: S.x for b in c}", true),
            ("lambda a: [S.x for S in c]", true),
            ("lambda a: [b for S in S.x]", false),
        ] {
            let src = format!("({lambda}, S.x)\n");
            assert_eq!(local_uses(&src), [local, false], "{lambda}");
        }
        // Only the first iterable is evaluated outside.
        let second = "[a for S in b for a in S.y]\n";
        assert_eq!(local_uses(second), [true]);
    }
}
