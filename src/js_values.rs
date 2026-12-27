//! The names that a JS/TS file uses as values, without calling them (`list.map(far)`,
//! `{ onPick: far }`, `onClick={far}`, `utils.far`), when they may be functions or classes:
//! not those of variables and parameters.

use std::collections::HashSet;

use tree_sitter::Node;

use crate::extract::ValueUse;
use crate::js_scopes::LocalNames;

/// A name or dotted path used as a value, and what its first name is there. Those of
/// `this` are not here: they are among the members of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsValue {
    pub used: ValueUse,
    pub root: JsRoot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsRoot {
    /// A function, class or enum defined in the code around: where its definition starts.
    Local(usize),
    /// Some value of one of these types, and the path goes on with a member of it.
    Typed(Vec<String>),
    /// A definition of the top level or of a namespace around, or an import.
    Module,
}

/// What the names of a file may be: those it defines and imports, those of its parameters,
/// variables and inner functions, those of its inner classes and enums.
pub(crate) struct NamesOfFile<'a> {
    pub known: HashSet<&'a str>,
    pub locals: &'a LocalNames,
    pub classes: &'a LocalNames,
}

/// The values starting with `names`, identifiers of a file each with the node around it.
pub(crate) fn js_values(
    names: &[(Node, Node)],
    of_file: &NamesOfFile,
    source: &[u8],
) -> Vec<JsValue> {
    let values = names
        .iter()
        .filter_map(|&(name, around)| value_of(name, around, of_file, source));
    values.collect()
}

fn value_of(name: Node, mut around: Node, of_file: &NamesOfFile, source: &[u8]) -> Option<JsValue> {
    let NamesOfFile {
        known,
        locals,
        classes,
    } = of_file;
    let text = |n: Node| n.utf8_text(source).unwrap_or("");
    let (root, byte) = (text(name), name.start_byte());
    let mut path = vec![root.to_string()];
    // Most names are of variables: skip them before looking around.
    let root = if classes.covers(locals, root, byte) {
        // The name of a class expression has no definition.
        JsRoot::Local(classes.definition_at(root, byte)?)
    } else if let Some(start) = locals.definition_at(root, byte) {
        JsRoot::Local(start)
    } else if let Some((types, member)) = locals.member_at(root, byte) {
        path.push(member.to_string());
        JsRoot::Typed(types.to_vec())
    } else {
        match locals.types_at(root, byte) {
            [] if locals.bound_at(root, byte) || !known.contains(root) => return None,
            [] => JsRoot::Module,
            types => JsRoot::Typed(types.to_vec()),
        }
    };
    let mut whole = name;
    loop {
        let object = match around.kind() {
            "member_expression" => around.child_by_field_name("object"),
            // `far!`
            "non_null_expression" => Some(whole),
            _ => break,
        };
        if object != Some(whole) {
            break;
        }
        path.extend(
            around
                .child_by_field_name("property")
                .map(|p| text(p).to_string()),
        );
        (whole, around) = (around, around.parent()?);
    }
    if matches!(root, JsRoot::Typed(_)) && path.len() == 1 {
        return None;
    }
    let is_field = |field| around.child_by_field_name(field) == Some(whole);
    let is_called = is_field("function") || is_field("constructor");
    // What is called: the function itself, or the method of the value.
    let own = if matches!(root, JsRoot::Typed(_)) {
        2
    } else {
        1
    };
    if (is_called && path.len() == own) || !is_used(whole, around, source) {
        return None;
    }
    let mut used = ValueUse::new(path, name);
    used.is_called = is_called;
    // That of the last name, of what is used.
    used.line = whole.end_position().row as u32 + 1;
    Some(JsValue { used, root })
}

/// Whether `whole`, in the node `around` it, is a value used there: not a name being
/// declared, exported or assigned, nor what has a reference of its own (a base class, a JSX
/// element, the class of an `instanceof`).
fn is_used(whole: Node, around: Node, source: &[u8]) -> bool {
    let is_field = |field| around.child_by_field_name(field) == Some(whole);
    match around.kind() {
        "class_heritage" | "extends_clause" | "export_statement" => false,
        "nested_identifier" | "nested_type_identifier" | "import_alias" => false,
        "array_pattern" | "rest_pattern" => false,
        "pair_pattern" => !is_field("value"),
        "assignment_expression"
        | "augmented_assignment_expression"
        | "for_in_statement"
        | "assignment_pattern"
        | "object_assignment_pattern" => !is_field("left") && !is_module_exports(around, source),
        "binary_expression" => {
            let operator = around.child_by_field_name("operator");
            !is_field("right") || operator.is_none_or(|o| o.kind() != "instanceof")
        }
        "object" => !around
            .parent()
            .is_some_and(|p| is_module_exports(p, source)),
        "pair" => {
            let object = around.parent().and_then(|object| object.parent());
            !object.is_some_and(|p| is_module_exports(p, source))
        }
        // The names of declarations and of JSX elements.
        _ => !is_field("name"),
    }
}

/// Whether `node` assigns what a CommonJS module exports: `module.exports = …`,
/// `exports.far = …`.
fn is_module_exports(node: Node, source: &[u8]) -> bool {
    let left = node.child_by_field_name("left");
    let left = left.filter(|l| l.kind() == "member_expression");
    let left = left.map_or("", |l| l.utf8_text(source).unwrap_or(""));
    node.kind() == "assignment_expression"
        && (left.starts_with("module.exports") || left.starts_with("exports."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::index_facts;
    use crate::lang::Lang;

    fn values(path: &str, source: &str) -> Vec<JsValue> {
        let lang = Lang::from_path(std::path::Path::new(path)).unwrap();
        index_facts(path, lang, source.as_bytes())
            .unwrap()
            .js_values
    }

    /// How many times `far` is used as a value in `line`, in a function of a module.
    fn uses(line: &str) -> usize {
        let source =
            format!("import {{ far }} from './f';\nfunction user(xs, a) {{\n  {line}\n}}\n");
        let values = values("a.tsx", &source).into_iter();
        let uses = values.filter(|v| v.used.path[0] == "far" && v.root == JsRoot::Module);
        uses.count()
    }

    #[test]
    fn a_name_is_a_value_where_it_is_not_called_nor_bound() {
        for line in [
            "xs.map(far)",
            "return far",
            "const x = far",
            "a = far",
            "x = [far]",
            "x = { onPick: far }",
            "x = { far }",
            "x = { ...far }",
            "x = a ?? far",
            "x = a ? far : null",
            "x = () => far",
            "x = far.bind(a)",
            "x = far.length",
            "x = far!",
            "x = far as any",
            "xs[far] = 1",
            "function g(f = far) {}",
            "const { f = far } = a",
            "x = <a onClick={far} />",
            "x = <a {...far} />",
            "x = `${far}`",
            "x = far instanceof a",
            "x = new a(far)",
            "class A extends a(far) {}",
            "class A { f = far }",
            "class A { @far f() {} }",
            "throw far",
            "far.x()",
            "let x: typeof far",
        ] {
            assert_eq!(uses(line), 1, "{line}");
        }
        for line in [
            "far()",
            "far?.()",
            "new far()",
            "far`a`",
            "a.far",
            "a.far()",
            "x = { far: 1 }",
            "x = { far() {} }",
            "far = 1",
            "far += 1",
            "far.x = 1",
            "[far] = xs",
            "({ x: far } = a)",
            "for (far of xs) {}",
            "x = <far.B />",
            "x = <far.B></far.B>",
            "x = <a far={1} />",
            "x = a instanceof far",
            "x = a instanceof far.B",
            "class A extends far {}",
            "class A extends far.B {}",
            "module.exports = far",
            "module.exports = { far, b: far }",
            "exports.b = far",
            "x = 'far'",
            "let x: far",
            "let x: far.B",
            "far: for (;;) { break far }",
            // Bound in the function.
            "const far = 1; a(far)",
            "for (const far of xs) a(far)",
            "xs.map((far) => far)",
            "xs.map(({ far }) => far)",
            "xs.map((...far) => far)",
            "try {} catch (far) { a(far) }",
            "function g(far = 1) { return far }",
            "let x: (far: number) => void",
            "const { far } = a; a(far)",
        ] {
            assert_eq!(uses(line), 0, "{line}");
        }
    }

    #[test]
    fn a_parameter_is_no_value_in_js_too() {
        // Without types, a parameter is only its name.
        for source in [
            "function far(st) { return st.x; }",
            "function far(st) { return st; }",
            "const far = (st) => st.x;",
            "const far = st => g(st);",
            "function st(far, st) { return [far, st]; }",
            "class A { st(st) { return st.x; } }",
        ] {
            assert_eq!(values("a.js", source), [], "{source}");
        }
    }

    #[test]
    fn names_of_modules_only_bind_or_export() {
        for source in [
            "import far from './a';\nimport { far as b } from './a';",
            "function far() {}\nexport { far };\nexport default far;",
            "export { far } from './a';\nexport * as far from './a';",
            "import * as far from './a';\nexport default far.b;",
            "export default function far() {}",
            "enum far { A }\nnamespace far {}\ndeclare function far(): void;",
        ] {
            let values = values("a.ts", source);
            assert_eq!(values, [], "{source}");
        }
    }

    #[test]
    fn the_first_name_is_what_its_scope_binds() {
        // The last value of `source`.
        let last = |source: &str| {
            let last = values("a.ts", source).pop();
            last.map(|v| (v.used.path.join("."), v.root))
        };
        let some = |path: &str, root| Some((path.to_string(), root));
        let typed = |types: &[&str]| JsRoot::Typed(types.iter().map(|t| t.to_string()).collect());
        for (source, expected) in [
            (
                "function f() { function far() {} return far }",
                some("far", JsRoot::Local(15)),
            ),
            (
                "function f() { const far = () => 1; return far }",
                some("far", JsRoot::Local(21)),
            ),
            (
                "function f() { const far = () => 1; { let far; g(far) } }",
                None,
            ),
            ("const f = function far() { return far }", None),
            // The name of a class expression is that class, only inside.
            (
                "import { far } from './a';\nconst X = class far { f = far }",
                None,
            ),
            (
                "import { far } from './a';\ng(class far {}, far)",
                some("far", JsRoot::Module),
            ),
            (
                "import { far } from './a';\ng(class far { f(far: Far) { return far.x } })",
                some("far.x", typed(&["Far"])),
            ),
            (
                "g(() => { class far {} return far })",
                some("far", JsRoot::Local(10)),
            ),
            (
                "g((far) => { enum far { A } return far })",
                some("far", JsRoot::Local(13)),
            ),
            (
                "g(() => { abstract class far {} g((far) => g(far)) })",
                None,
            ),
            (
                "class far {}\ng(() => { { class far {} } return far })",
                some("far", JsRoot::Module),
            ),
            (
                "function f(s: Store) { return s.far }",
                some("s.far", typed(&["Store"])),
            ),
            (
                "function f(s: A | B) { return s.far.bind(s) }",
                some("s.far.bind", typed(&["A", "B"])),
            ),
            (
                "function f({ far: g }: Props) { return g }",
                some("g.far", typed(&["Props"])),
            ),
            ("function f({ far: g }: Props) { return g() }", None),
            ("function f(s: Store) { return s.far() }", None),
            ("function f(s: Store) { return s }", None),
            ("function f(s) { return s.far }", None),
            (
                "function f() { const s = new Store(); return s.far }",
                some("s.far", typed(&["Store"])),
            ),
            (
                "const s = new Store();\nconst t = s;\nfunction f() { return t.far }",
                some("t.far", typed(&["Store"])),
            ),
            (
                "const s: Store = make();\ng(s.far)",
                some("s.far", typed(&["Store"])),
            ),
            (
                "const far: Handler = () => 1;\ng(far)",
                some("far", JsRoot::Module),
            ),
        ] {
            assert_eq!(last(source), expected, "{source}");
        }
    }
}
