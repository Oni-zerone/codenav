//! The names that a Python file uses as values, without calling them (`map(far, xs)`,
//! `return utils.far`, `Timer(self.tick)`), when they may be functions or classes: not those
//! of variables and parameters.

use std::collections::HashSet;

use tree_sitter::{Node, Tree};

use crate::extract::ValueUse;
use crate::python_scopes::PythonScopes;

/// A name or dotted path used as a value, and what its first name is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PythonValue {
    pub used: ValueUse,
    pub root: PythonRoot,
    /// Nothing else in the scope of the first name binds it.
    pub is_sure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PythonRoot {
    /// `self` or `cls`, a parameter.
    Instance,
    /// Defined in the function or class around: where its definitions start.
    Defined(Vec<usize>),
    /// Indexes in `PythonNames::imports`.
    Imported(Vec<usize>),
    /// A definition of the module, or a name from an `import *`.
    Module,
}

/// The values of the file `tree`, in source order, and where the functions start that set or
/// delete a property.
pub(crate) fn python_values(
    tree: &Tree,
    source: &[u8],
    scopes: &PythonScopes,
) -> (Vec<PythonValue>, HashSet<usize>) {
    let mut values = Vec::new();
    let mut accessors = HashSet::new();
    let mut around: Vec<Node> = Vec::new();
    let mut cursor = tree.walk();
    // Most names are of variables and builtins: skip them before looking around.
    let roots = scopes.roots();
    let may_be_root = |name: Node| {
        let name = name.utf8_text(source).unwrap_or("");
        roots.as_ref().is_none_or(|roots| roots.contains(name))
    };
    loop {
        let node = cursor.node();
        if node.kind() == "identifier" {
            if may_be_root(node) {
                values.extend(value_of(node, &around, source, scopes));
            }
        } else if !has_no_values(node) && cursor.goto_first_child() {
            accessors.extend(accessor_defined_by(node, source));
            around.push(node);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return (values, accessors);
            }
            around.pop();
        }
    }
}

/// Where the function that `node` defines starts, if decorated with `@far.setter` or
/// `@far.deleter`: reading `far` does not run it.
fn accessor_defined_by(node: Node, source: &[u8]) -> Option<usize> {
    if node.kind() != "decorated_definition" {
        return None;
    }
    let mut cursor = node.walk();
    let mut decorators = node.named_children(&mut cursor);
    let is_accessor = decorators.any(|n| {
        let text = n.utf8_text(source).unwrap_or("").trim_end();
        n.kind() == "decorator" && (text.ends_with(".setter") || text.ends_with(".deleter"))
    });
    let definition = node.child_by_field_name("definition")?;
    is_accessor.then(|| definition.start_byte())
}

/// Types are references of their own; the others only name or bind things.
fn has_no_values(node: Node) -> bool {
    matches!(
        node.kind(),
        "import_statement"
            | "import_from_statement"
            | "future_import_statement"
            | "global_statement"
            | "nonlocal_statement"
            | "delete_statement"
            | "dotted_name"
            | "type"
    )
}

/// The value starting with the name `name`, with these nodes `around` it, if it may be a
/// function or a class.
fn value_of(
    name: Node,
    around: &[Node],
    source: &[u8],
    scopes: &PythonScopes,
) -> Option<PythonValue> {
    let mut around = around.iter().rev().copied().peekable();
    // `far` in `utils.far.cache` is read with `utils`.
    let is_member =
        |n: &Node| n.kind() == "attribute" && n.child_by_field_name("object") != Some(name);
    if around.peek().is_some_and(is_member) {
        return None;
    }
    let mut whole = name;
    let mut members = Vec::new();
    while let Some(attribute) = around.next_if(|n| n.kind() == "attribute") {
        members.push(attribute.child_by_field_name("attribute")?);
        whole = attribute;
    }
    let parent = around.next()?;
    let is_field = |field| parent.child_by_field_name(field) == Some(whole);
    let is_used = match parent.kind() {
        // The base classes are references of their own; `metaclass=far` is a value.
        "argument_list" => around.next()?.kind() != "class_definition",
        "keyword_argument" => !is_field("name"),
        // The name in `C(x=1)`, as a pattern.
        "keyword_pattern" => false,
        "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
            !is_field("left")
        }
        "pattern_list" | "tuple_pattern" | "list_pattern" | "as_pattern_target" => false,
        _ => !scopes.is_bound_at(name.start_byte()),
    };
    if !is_used {
        return None;
    }
    let is_called = parent.kind() == "call" && is_field("function");
    let text = |n: Node| n.utf8_text(source).unwrap_or("");
    // `@far.setter` only adds to the property `far`.
    let accessor = members.last().map(|&n| text(n));
    if parent.kind() == "decorator"
        && accessor.is_some_and(|name| matches!(name, "setter" | "getter" | "deleter"))
    {
        return None;
    }
    let root = text(name);
    let (root_is, is_sure) = scopes.root_of(root, name.start_byte())?;
    let is_method_call = root_is == PythonRoot::Instance && members.len() == 1;
    if is_called && (members.is_empty() || is_method_call) {
        return None;
    }
    let path = [name].into_iter().chain(members).map(text);
    let mut used = ValueUse::new(path.map(str::to_string).collect(), whole);
    used.is_called = is_called;
    // That of the last name, of what is used.
    used.line = whole.end_position().row as u32 + 1;
    Some(PythonValue {
        used,
        root: root_is,
        is_sure,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::parse;
    use crate::lang::Lang;

    /// Whether each `far` of `line`, in a function of a module that defines `far`, is a
    /// value that is not called.
    fn uses(line: &str) -> usize {
        let source = format!("def far(): pass\ndef user(xs, a):\n    {line}\n");
        let tree = parse("x.py", Lang::Python, source.as_bytes()).unwrap();
        let scopes = PythonScopes::new(&tree, source.as_bytes());
        let (values, _) = python_values(&tree, source.as_bytes(), &scopes);
        let uses = values.iter().filter(|v| v.used.path[0] == "far");
        uses.filter(|v| !v.used.is_called).count()
    }

    #[test]
    fn a_name_is_a_value_where_it_is_not_called_nor_bound() {
        for line in [
            "map(far, xs)",
            "return far",
            "a(key=far)",
            "x = far",
            "x: int = far",
            "x = [far, 1]",
            "x = {'a': far}",
            "x = {far: 1}",
            "a[far] = 1",
            "x = a or far",
            "x = far if a else None",
            "x = lambda: far",
            "x = [far for _ in xs]",
            "def g(cb=far): pass",
            "@far\n    def g(): pass",
            "with a(far) as x: pass",
            "for x in far: pass",
            "x = f'{far}'",
            "x = far.__name__",
            "class A(metaclass=far): pass",
            "yield far",
        ] {
            assert_eq!(uses(line), 1, "{line}");
        }
        for line in [
            "far()",
            "far(1).b",
            "a(far=1)",
            "a.far",
            "a.far()",
            "x: far = 1",
            "def g() -> far: pass",
            "import far",
            "from m import far",
            "class A(far): pass",
            "@far.setter\n    def g(): pass",
            "global far",
            "del far",
            "'far'",
            // Bound in the function.
            "far = 1; a(far)",
            "for far in xs: a(far)",
            "x = [far for far in xs]",
            "x = lambda far: far",
            "def g(far): return far",
            "def g(*far): return far",
            "with a() as far: a(far)",
            "try: pass\n    except E as far: a(far)",
            "(far := 1); a(far)",
        ] {
            assert_eq!(uses(line), 0, "{line}");
        }
    }

    #[test]
    fn the_first_name_is_what_its_scope_binds() {
        // The last value of `source`.
        let last = |source: &str| {
            let tree = parse("x.py", Lang::Python, source.as_bytes()).unwrap();
            let scopes = PythonScopes::new(&tree, source.as_bytes());
            let (values, _) = python_values(&tree, source.as_bytes(), &scopes);
            let last = values.last();
            last.map(|v| (v.used.path.join("."), v.root.clone(), v.is_sure))
        };
        let some = |path: &str, root, is_sure| Some((path.to_string(), root, is_sure));
        use PythonRoot::*;
        for (source, expected) in [
            ("def far(): pass\n[far]", some("far", Module, true)),
            (
                "def far(): pass\nfar = 1\n[far]",
                some("far", Module, false),
            ),
            ("far = 1\n[far]", None),
            ("from m import *\n[far]", some("far", Module, true)),
            ("[far]", None),
            (
                "from m import far\n[far]",
                some("far", Imported(vec![0]), true),
            ),
            (
                "import a.b\n[a.b.far]",
                some("a.b.far", Imported(vec![0]), true),
            ),
            (
                "def f():\n    from m import far\n    return far",
                some("far", Imported(vec![0]), true),
            ),
            (
                "try:\n    from m import far\nexcept E:\n    def far(): pass\n[far]",
                some("far", Module, false),
            ),
            (
                "def f():\n    def far(): pass\n    return far",
                some("far", Defined(vec![13]), true),
            ),
            (
                "class A:\n    def far(self): pass\n    b = property(far)",
                some("far", Defined(vec![13]), true),
            ),
            (
                "class A:\n    def g(self): return self.far",
                some("self.far", Instance, true),
            ),
            ("class A:\n    def g(self): self.far()", None),
            ("class A:\n    def g(self): self.far = 1", None),
        ] {
            assert_eq!(last(source), expected, "{source}");
        }
    }
}
