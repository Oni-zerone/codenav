//! The members of a file, kept in its facts: the fields and constant keys it declares,
//! each with its owner, and where names are used as members, with what stands before the
//! name. Like the rest of the extraction, it sees one file at a time: which field a use
//! refers to is not decided here.

use std::collections::HashMap;

use anyhow::Result;
use tree_sitter::{Node, Tree};

use crate::extract::{self, Def, FUNCTION_KINDS, MemberNode, MemberUseKind};
use crate::lang::Lang;

/// The members declared and used in a file, each list in source order.
#[derive(Debug, Clone, Default)]
pub struct Members {
    pub decls: Vec<MemberDecl>,
    pub uses: Vec<MemberRef>,
}

/// A field of a named type (class, interface, type alias, enum, struct) or a key of the
/// literal a top-level constant is initialised with. Those of types without a name
/// (inline parameter types, class expressions) are left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDecl {
    pub name: String,
    pub owner: MemberOwner,
    /// JS/TS: a `static` field or an enum member, which the type itself has and its
    /// instances do not.
    pub is_static: bool,
    /// Where the name is.
    pub byte: usize,
    pub line: u32,
    /// Last line of the declaration, its value or nested type included.
    pub end_line: u32,
    /// The line declaring it, without what else is on that line (`still: boolean`).
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberOwner {
    /// The type or constant at this index of `FileFacts::defs`.
    Def(usize),
    /// The member at this index of `Members::decls` (always a smaller one), for a nested
    /// key or a field of an inline type.
    Member(usize),
    /// A top-level constant that is not in `FileFacts::defs` (Python, JS/TS `let`/`var`).
    Constant(String),
}

/// A use of a name as a member or key. String literals and JSX attributes are not kept:
/// only `find_usages` looks at them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRef {
    pub name: String,
    /// Never `Declaration` nor `Text`.
    pub kind: MemberUseKind,
    /// Where the name is.
    pub byte: usize,
    pub line: u32,
    /// What the member is accessed on; `None` for keys, destructuring patterns and keyword
    /// arguments.
    pub qualifier: Option<Qualifier>,
    /// Accessed as `x["name"]`, not `x.name`: in Python, a key and not an attribute.
    pub subscript: bool,
}

/// What stands before an accessed member: `SHEETS.nested` in `SHEETS.nested.still` has the
/// root `SHEETS` and the path `["nested"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualifier {
    pub root: QualifierRoot,
    /// The members between the root and the name, outermost first: when empty, the name is
    /// a member of the root itself.
    pub path: Vec<String>,
    /// JS/TS and Python: the root is a local binding there (a parameter or variable), not
    /// the constant or type of that name.
    pub local_root: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualifierRoot {
    /// `this` of the class declaration around (JS/TS), `self` (Rust, Python).
    This,
    /// `this` where it is the class itself: in a `static` member or block (JS/TS).
    StaticThis,
    Name(String),
    /// Any other expression (a call, an array element, the `this` of a function or of an
    /// object's method…); the path is then empty.
    Other,
}

/// Adds the members in `tree`, the file or a part of it. `defs` are the definitions of the
/// file as they end up in the facts; `is_local` tells whether a name is a local binding at
/// a byte.
pub(crate) fn add_members(
    members: &mut Members,
    tree: &Tree,
    lang: Lang,
    source: &[u8],
    defs: &[Def],
    is_local: impl Fn(&str, usize) -> bool,
) -> Result<()> {
    let mut owners = Owners::new(defs, source);
    for m in extract::member_nodes(tree, lang, source, None)? {
        match m.kind {
            MemberUseKind::Text => {}
            MemberUseKind::Argument if lang != Lang::Python => {}
            MemberUseKind::Declaration => {
                let node = declaration_of(m.name);
                let Some(owner) = owners.owner_of(node) else {
                    continue;
                };
                owners.decls.insert(node.id(), members.decls.len());
                members.decls.push(MemberDecl {
                    name: extract::member_name(m.name, source).to_string(),
                    owner,
                    is_static: is_static(node) || is_enum_member(m.name),
                    byte: m.name.start_byte(),
                    line: line_of(m.name),
                    end_line: node.end_position().row as u32 + 1,
                    signature: signature_at(node, m.name, lang, source),
                });
            }
            kind => members.uses.push(MemberRef {
                name: extract::member_name(m.name, source).to_string(),
                kind,
                byte: m.name.start_byte(),
                line: line_of(m.name),
                qualifier: qualifier_of(&m, tree, lang, source, &is_local),
                subscript: m
                    .access
                    .is_some_and(|a| matches!(a.kind(), "subscript" | "subscript_expression")),
            }),
        }
    }
    Ok(())
}

fn text(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

fn line_of(node: Node) -> u32 {
    node.start_position().row as u32 + 1
}

/// The node declaring the member called `name`: the name with its type or value, or just
/// the name (`enum E { A }`, `const C = { a }`).
fn declaration_of(name: Node) -> Node {
    let key = name.parent().filter(|p| p.kind() == "string");
    let key = key.unwrap_or(name);
    key.parent()
        .filter(|p| !matches!(p.kind(), "object" | "enum_body"))
        .unwrap_or(key)
}

/// Whether a JS/TS class member is declared `static`.
fn is_static(member: Node) -> bool {
    let mut cursor = member.walk();
    member
        .children(&mut cursor)
        .any(|child| child.kind() == "static")
}

fn is_enum_member(name: Node) -> bool {
    name.parent()
        .is_some_and(|p| matches!(p.kind(), "enum_body" | "enum_assignment"))
}

/// The line of `decl` with its `name` on it (a decorator may come before).
fn signature_at(decl: Node, name: Node, lang: Lang, source: &[u8]) -> String {
    let before = &source[decl.start_byte()..name.start_byte()];
    let line_start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    extract::signature_of(decl, lang, decl.start_byte() + line_start, source)
}

/// Finds who owns the declared members, from the nodes around them.
struct Owners<'a> {
    defs: &'a [Def],
    source: &'a [u8],
    /// Byte range of a definition -> its index.
    def_at: HashMap<(usize, usize), usize>,
    /// Declaration node of a member -> its index.
    decls: HashMap<usize, usize>,
}

/// Where the fields inside are not those of the type around (methods and functions with a
/// name are definitions, and stop the search by themselves): the signature of a function, a
/// supertype, code run by a class (decorators, static blocks), the fields of a Rust enum
/// variant; or they are under a member whose name is not known (`[key]: { … }`,
/// `#private: { … }`, `[id: string]: { … }`, a mapped type).
const OTHER_OWNER_KINDS: &[&str] = &[
    "function_type",
    "constructor_type",
    "call_signature",
    "construct_signature",
    "type_parameters",
    "class_heritage",
    "extends_type_clause",
    "decorator",
    "class_static_block",
    "enum_variant",
    "property_signature",
    "public_field_definition",
    "field_definition",
    "index_signature",
];

impl<'a> Owners<'a> {
    fn new(defs: &'a [Def], source: &'a [u8]) -> Self {
        let ranges = defs.iter().enumerate();
        Owners {
            defs,
            source,
            def_at: ranges
                .map(|(i, d)| ((d.start_byte, d.end_byte), i))
                .collect(),
            decls: HashMap::new(),
        }
    }

    /// The owner of the member declared by `decl`, if it is a named one.
    fn owner_of(&self, decl: Node) -> Option<MemberOwner> {
        match decl.kind() {
            "pair" | "shorthand_property_identifier" => self.key_owner(decl),
            // A constructor's parameter property is a field of the class.
            "required_parameter" | "optional_parameter" => {
                self.field_owner(decl.parent()?.parent()?)
            }
            _ => self.field_owner(decl),
        }
    }

    fn def(&self, node: Node) -> Option<usize> {
        self.def_at
            .get(&(node.start_byte(), node.end_byte()))
            .copied()
    }

    /// The key or constant whose literal contains `key` (a declared constant key).
    fn key_owner(&self, key: Node) -> Option<MemberOwner> {
        let mut cur = key.parent();
        while let Some(n) = cur {
            let target = match n.kind() {
                // `None`: under a computed or numeric key.
                "pair" => return self.decls.get(&n.id()).map(|&i| MemberOwner::Member(i)),
                // A constant of a namespace is not one of the file.
                "variable_declarator" if !is_top_level(n) => return None,
                "variable_declarator" => n.child_by_field_name("name")?,
                "assignment" => n.child_by_field_name("left")?,
                _ => {
                    cur = n.parent();
                    continue;
                }
            };
            return match self.def(n) {
                Some(d) => Some(MemberOwner::Def(d)),
                None => (target.kind() == "identifier")
                    .then(|| MemberOwner::Constant(text(target, self.source))),
            };
        }
        None
    }

    /// The named type around `node`, or the field whose inline type it is in.
    fn field_owner(&self, node: Node) -> Option<MemberOwner> {
        let mut child = node;
        while let Some(n) = child.parent() {
            if let Some(d) = self.def(n) {
                let is_type = self.defs[d].kind.is_type();
                return is_type.then_some(MemberOwner::Def(d));
            }
            // A type written inside a field's value is not the field's.
            if n.child_by_field_name("value") == Some(child) {
                return None;
            }
            if let Some(&i) = self.decls.get(&n.id()) {
                return Some(MemberOwner::Member(i));
            }
            if OTHER_OWNER_KINDS.contains(&n.kind()) {
                return None;
            }
            child = n;
        }
        None
    }
}

/// Whether a JS/TS variable declarator is at the top level of the file, exported or not.
fn is_top_level(declarator: Node) -> bool {
    let statement = declarator.parent().and_then(|d| d.parent());
    statement
        .filter(|s| s.kind() == "export_statement")
        .map_or(statement, |s| s.parent())
        .is_some_and(|s| s.kind() == "program")
}

/// What a JS/TS `this` at `node` is. It is that of the class declaration around (`This`, or
/// `StaticThis` in a static member) only where nothing in between has its own: arrow
/// functions keep it; other functions, methods of an object and class expressions do not.
/// Walks down from the root, as each `Node::parent` does: going up would cost the square
/// of the depth.
fn this_at(tree: &Tree, node: Node) -> QualifierRoot {
    let mut this = QualifierRoot::Other;
    let mut parent = tree.root_node();
    while let Some(n) = parent.child_with_descendant(node) {
        this = match n.kind() {
            "class_body" if parent.kind() == "class" => QualifierRoot::Other,
            "class_body" => QualifierRoot::This,
            // Methods, fields and blocks.
            _ if parent.kind() == "class_body" && is_static(n) => static_this(this),
            "method_definition" if parent.kind() == "class_body" => this,
            "arrow_function" => this,
            kind if FUNCTION_KINDS.contains(&kind) => QualifierRoot::Other,
            _ => this,
        };
        if n == node {
            break;
        }
        parent = n;
    }
    this
}

/// `this` in a static member of a class whose instances `this` is elsewhere.
fn static_this(this: QualifierRoot) -> QualifierRoot {
    match this {
        QualifierRoot::This => QualifierRoot::StaticThis,
        unknown => unknown,
    }
}

/// What the member `m` is accessed on; `None` if it is not an access.
fn qualifier_of(
    m: &MemberNode,
    tree: &Tree,
    lang: Lang,
    source: &[u8],
    is_local: impl Fn(&str, usize) -> bool,
) -> Option<Qualifier> {
    let mut path = Vec::new();
    let mut root = match m.access {
        Some(access) => access_root(access, lang, source, &mut path),
        None if m.name.parent()?.kind() == "token_tree" => token_root(m.name, source, &mut path),
        None => return None,
    };
    let is_js = lang.family() == Lang::JavaScript.family();
    if is_js && root == QualifierRoot::This {
        root = this_at(tree, m.name);
    }
    if root == QualifierRoot::Other {
        path.clear();
    }
    path.reverse();
    let local_root =
        matches!(&root, QualifierRoot::Name(name) if is_local(name, m.name.start_byte()));
    Some(Qualifier {
        root,
        path,
        local_root,
    })
}

/// The root of what `access` (`a.b.name`) is on, adding the members in between to `path`,
/// innermost first.
fn access_root(access: Node, lang: Lang, source: &[u8], path: &mut Vec<String>) -> QualifierRoot {
    let mut cur = accessed_object(access);
    while let Some(n) = cur {
        match n.kind() {
            "this" | "self" => return QualifierRoot::This,
            "identifier" => {
                let name = text(n, source);
                return if lang == Lang::Python && name == "self" {
                    QualifierRoot::This
                } else {
                    QualifierRoot::Name(name)
                };
            }
            // `(x).name`, `x!.name`, `(*x).name`, `(&x).name`: still `x`.
            "parenthesized_expression" | "non_null_expression" => cur = n.named_child(0),
            "unary_expression" if n.child(0).is_some_and(|op| op.kind() == "*") => {
                cur = n.named_child(0)
            }
            "reference_expression" => cur = n.child_by_field_name("value"),
            _ => {
                let Some(name) = accessed_name(n, source) else {
                    break;
                };
                path.push(name);
                cur = accessed_object(n);
            }
        }
    }
    QualifierRoot::Other
}

/// `x` in a member access `x.name` or `x["name"]`.
fn accessed_object(access: Node) -> Option<Node> {
    access
        .child_by_field_name("object")
        .or_else(|| access.child_by_field_name("value"))
}

/// `name` in a member access `x.name` or `x["name"]`; `None` for anything else.
fn accessed_name(access: Node, source: &[u8]) -> Option<String> {
    let (field, quoted) = match access.kind() {
        "member_expression" => ("property", false),
        "attribute" => ("attribute", false),
        "field_expression" => ("field", false),
        "subscript_expression" => ("index", true),
        "subscript" => ("subscript", true),
        _ => return None,
    };
    let name = access.child_by_field_name(field)?;
    if !quoted {
        return Some(text(name, source));
    }
    let mut cursor = name.walk();
    let mut parts = name
        .named_children(&mut cursor)
        .filter(|_| name.kind() == "string")
        .filter(|c| !matches!(c.kind(), "string_start" | "string_end"));
    match (parts.next(), parts.next()) {
        (Some(only), None) if only.kind() != "interpolation" => Some(text(only, source)),
        // JS/TS, with escape sequences: the first part has the whole name.
        (Some(first), Some(_)) if matches!(first.kind(), "string_fragment" | "escape_sequence") => {
            Some(extract::member_name(first, source).to_string())
        }
        _ => None,
    }
}

/// `access_root` for a member among a macro's tokens, where `a.b.name` is a flat list:
/// follows the names separated by dots backwards.
fn token_root(token: Node, source: &[u8], path: &mut Vec<String>) -> QualifierRoot {
    /// The token before the dot before `t`; the outer `None`: no dot before it.
    fn before_dot(t: Node) -> Option<Option<Node>> {
        let dot = t.prev_sibling().filter(|p| p.kind() == ".")?;
        Some(dot.prev_sibling())
    }
    let mut cur = before_dot(token).flatten();
    while let Some(t) = cur {
        match (t.kind(), before_dot(t)) {
            ("self", _) => return QualifierRoot::This,
            ("identifier" | "integer_literal", Some(before)) => {
                path.push(text(t, source));
                cur = before;
            }
            // `a::b.name`: a path, not a name.
            ("identifier", None) if t.prev_sibling().is_none_or(|p| p.kind() != "::") => {
                return QualifierRoot::Name(text(t, source));
            }
            _ => break,
        }
    }
    QualifierRoot::Other
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{FileFacts, extract};
    use MemberUseKind::*;

    fn facts(lang: Lang, source: &str) -> FileFacts {
        extract("x", lang, source.as_bytes()).unwrap()
    }

    /// `Owner::name` of a declared member, nested ones under their parent.
    fn qualified(f: &FileFacts, i: usize) -> String {
        let d = &f.members.decls[i];
        let owner = match &d.owner {
            MemberOwner::Def(o) => f.defs[*o].name.clone(),
            MemberOwner::Member(p) => {
                assert!(*p < i, "a parent comes before its members");
                qualified(f, *p)
            }
            MemberOwner::Constant(name) => format!("({name})"),
        };
        format!("{owner}::{}", d.name)
    }

    /// The members declared in `source`, qualified by their owner.
    fn declared(lang: Lang, source: &str) -> Vec<String> {
        let f = facts(lang, source);
        (0..f.members.decls.len())
            .map(|i| qualified(&f, i))
            .collect()
    }

    /// `(name, kind, qualifier)` of each use; the qualifier as `root.path`, with `this` for
    /// `QualifierRoot::This`, `static` for `StaticThis`, `?` for `Other`, `~` before a local
    /// root, `-` for none.
    fn used(lang: Lang, source: &str) -> Vec<(String, MemberUseKind, String)> {
        let show = |q: &Qualifier| {
            let root = match &q.root {
                QualifierRoot::This => "this",
                QualifierRoot::StaticThis => "static",
                QualifierRoot::Name(n) => n,
                QualifierRoot::Other => "?",
            };
            let local = if q.local_root { "~" } else { "" };
            let mut parts = vec![format!("{local}{root}")];
            parts.extend(q.path.iter().cloned());
            parts.join(".")
        };
        let uses = facts(lang, source).members.uses;
        uses.into_iter()
            .map(|u| {
                let q = u.qualifier.as_ref().map_or("-".to_string(), show);
                (u.name, u.kind, q)
            })
            .collect()
    }

    fn assert_uses(lang: Lang, source: &str, expected: &[(&str, MemberUseKind, &str)]) {
        let used = used(lang, source);
        let used: Vec<_> = used
            .iter()
            .map(|(n, k, q)| (n.as_str(), *k, q.as_str()))
            .collect();
        assert_eq!(used, expected);
    }

    #[test]
    fn issue_fixture_members() {
        let types = "export interface Machine { name: string; still: boolean }\n\
                     export const SHEETS = { pullup_bar: \"bar.png\", bench: \"bench.png\" };\n";
        let f = facts(Lang::TypeScript, types);
        assert_eq!(
            declared(Lang::TypeScript, types),
            [
                "Machine::name",
                "Machine::still",
                "SHEETS::pullup_bar",
                "SHEETS::bench"
            ]
        );
        let still = &f.members.decls[1];
        assert_eq!(still.byte, types.find("still").unwrap());
        assert_eq!((still.line, still.end_line), (1, 1));
        assert_eq!(still.signature, "still: boolean");
        assert_eq!(f.members.decls[2].signature, "pullup_bar: \"bar.png\"");
        assert!(f.members.uses.is_empty(), "strings are not facts");

        let uses = "import { Machine, SHEETS } from \"./types\";\n\
                    export function isFixed(m: Machine) { return m.still === true; }\n\
                    export function barSheet() { return SHEETS.pullup_bar; }\n\
                    export function build(): Machine { return { name: \"leg press\", still: true }; }\n";
        assert!(declared(Lang::TypeScript, uses).is_empty());
        assert_uses(
            Lang::TypeScript,
            uses,
            &[
                ("still", Read, "~m"),
                ("pullup_bar", Read, "SHEETS"),
                ("name", Key, "-"),
                ("still", Key, "-"),
            ],
        );
        let read = &facts(Lang::TypeScript, uses).members.uses[0];
        assert_eq!((read.line, read.byte), (2, uses.find("still").unwrap()));
    }

    #[test]
    fn parameter_properties_belong_to_the_class() {
        let src = "class E {\n  constructor(m: string, public code: number, readonly at?: { x: number }) {}\n}\n\
                   const F = class { constructor(public hidden: number) {} };\n";
        assert_eq!(
            declared(Lang::TypeScript, src),
            ["E::code", "E::at", "E::at::x"]
        );
        let code = &facts(Lang::TypeScript, src).members.decls[0];
        assert_eq!(code.signature, "public code: number");
    }

    #[test]
    fn typescript_types_own_their_fields() {
        let src = "enum Color { Red, Green = 2 }\n\
                   interface M {\n  pose: {\n    still: boolean;\n  };\n  \"a-b\": number;\n}\n\
                   type A = { x: number } & Partial<{ y: number }>;\n\
                   class C { x = 1; run() { return 1; } y = 2 }\n\
                   abstract class D {\n  @Input()\n  label: string;\n}\n\
                   namespace N { interface I { z: number } }\n";
        assert_eq!(
            declared(Lang::TypeScript, src),
            [
                "Color::Red",
                "Color::Green",
                "M::pose",
                "M::pose::still",
                "M::a-b",
                "A::x",
                "A::y",
                "C::x",
                "C::y",
                "D::label",
                "I::z"
            ]
        );
        let f = facts(Lang::TypeScript, src);
        let sig = |i: usize| f.members.decls[i].signature.as_str();
        assert_eq!((sig(0), sig(1)), ("Red", "Green = 2"));
        let pose = &f.members.decls[2];
        assert_eq!((pose.line, pose.end_line), (3, 5));
        assert_eq!((sig(2), sig(7)), ("pose:", "x = 1"));
        // The line of the name, not that of its decorator.
        assert_eq!((sig(9), f.members.decls[9].line), ("label: string", 12));
    }

    #[test]
    fn fields_of_unnamed_types_are_left_out() {
        let src = "function f(o: { a: number }) { let t: { b: number }; }\n\
                   interface M { on: (e: { c: number }) => void; run(o: { d: number }): void }\n\
                   class C<T extends { e: number }> extends B<{ f: number }> { x = y as { g: number }; }\n\
                   const K: { h: number } = { h: 1 };\n\
                   const L = { k: y as { i: number } };\n\
                   export default class { j = 1 }\n\
                   type F = (o: { l: number }) => { m: number };\n\
                   interface P { [key]: { n: number } }\n";
        assert_eq!(declared(Lang::TypeScript, src), ["M::on", "C::x", "L::k"]);
    }

    /// Each field `zz` is not one of the type around it, `ok` is.
    #[test]
    fn fields_inside_a_type_that_are_not_its_own_are_left_out() {
        for src in [
            "interface T { [id: string]: { zz: boolean }; ok: 1 }",
            "type T = { [k in keyof Y]: { zz: 1 } } & { ok: 1 }",
            "class T { [id: string]: { zz: number }; ok: 1 }",
            "interface T extends Base<{ zz: number }> { ok: 1 }",
            "interface T { (): { zz: number }; ok: 1 }",
            "interface T { new (): { zz: number }; ok: 1 }",
            "type T = { ok: 1 } | (new () => { zz: number })",
            "class T { [key]: { zz: number }; ok: 1 }",
            "class T { #p: { zz: number }; ok: 1 }",
            "@dec(y as { zz: number }) class T { ok: 1 }",
            "@dec(class { zz = 1 }) class T { ok: 1 }",
            "class T { static { f(y as { zz: number }); } ok: 1 }",
            "class T { static { f(class { zz = 1 }); } ok: 1 }",
        ] {
            assert_eq!(declared(Lang::TypeScript, src), ["T::ok"], "{src}");
        }
        let src = "class T { [f(class { zz = 1 })] = 2; ok = 1 }";
        assert_eq!(declared(Lang::JavaScript, src), ["T::ok"]);
    }

    #[test]
    fn constants_of_a_namespace_are_not_those_of_the_file() {
        let src = "namespace N { export const K = { z: { y: 1 } }; const L = { x: 1 }; }\n\
                   export const K = { a: 1 };\nexport let V = { b: 1 };\n";
        assert_eq!(declared(Lang::TypeScript, src), ["K::a", "(V)::b"]);
    }

    #[test]
    fn constant_keys_are_nested() {
        let src = "export const S = {\n  a: { b: { c: 1 }, \"d\": 2 },\n  e,\n  1: { f: 1 },\n} as const;\n\
                   let V = { g: 1 };\n\
                   const T: Type = { h: 1 };\n\
                   function f() { const local = { i: 1 }; }\n";
        for lang in [Lang::TypeScript, Lang::JavaScript] {
            // JavaScript has neither `as const` nor annotations.
            let src = match lang {
                Lang::JavaScript => src.replace(" as const", "").replace(": Type", ""),
                _ => src.to_string(),
            };
            let mut expected = vec!["S::a", "S::a::b", "S::a::b::c", "S::a::d", "S::e", "(V)::g"];
            if lang == Lang::JavaScript {
                expected.push("T::h");
            }
            assert_eq!(declared(lang, &src), expected, "{lang:?}");
        }
        let a = &facts(Lang::TypeScript, src).members.decls[0];
        assert_eq!(a.signature, "a: { b: { c: 1 }, \"d\": 2 }");
    }

    #[test]
    fn a_name_with_escape_sequences_is_one_member() {
        let keys = r#"S = { "a\tb": 1, "back\\slash": 2, "\n": { "\u0041b\t": 3 }, "": 4 }"#;
        let names = ["a\\tb", "back\\\\slash", "\\n", "\\n::\\u0041b\\t"];
        let ts = format!("const {keys};\ninterface I {{ \"c\\td\": number }}\n");
        let mut expected: Vec<String> = names.iter().map(|n| format!("S::{n}")).collect();
        expected.push("I::c\\td".to_string());
        assert_eq!(declared(Lang::TypeScript, &ts), expected);
        let expected: Vec<String> = names.iter().map(|n| format!("(S)::{n}")).collect();
        let python = keys.replace(", \"\": 4", "");
        assert_eq!(declared(Lang::Python, &python), expected);

        let uses = r#"S["a\tb"]; S["\n"]["x\ty"].z; f({ "a\tb": 1 }); g(({ "a\tb": v }) => v);"#;
        let expected = [
            ("a\\tb", Read, "S"),
            ("\\n", Read, "S"),
            ("x\\ty", Read, "S.\\n"),
            ("z", Read, "S.\\n.x\\ty"),
            ("a\\tb", Key, "-"),
            ("a\\tb", Pattern, "-"),
        ];
        assert_uses(Lang::TypeScript, uses, &expected);
    }

    #[test]
    fn rust_struct_fields() {
        let src = "pub struct S {\n    /// Doc.\n    pub still: bool,\n    n: u32,\n}\n\
                   enum E { V { a: u32 }, W }\n\
                   fn f() { struct Local { b: u32 } }\n";
        assert_eq!(declared(Lang::Rust, src), ["S::still", "S::n", "Local::b"]);
        let still = &facts(Lang::Rust, src).members.decls[0];
        assert_eq!(
            (still.line, still.signature.as_str()),
            (3, "pub still: bool")
        );
    }

    #[test]
    fn python_class_attributes_and_dict_keys() {
        let src = "class C:\n    still: bool = True\n    class In:\n        x = 1\n\
                   \x20   def f(self):\n        self.y = 1\n\n\
                   SHEETS = {\"a\": {\"b\": 1}, 2: {\"c\": 1}}\n\
                   settings.MAP = {\"d\": 1}\n";
        assert_eq!(
            declared(Lang::Python, src),
            ["C::still", "In::x", "(SHEETS)::a", "(SHEETS)::a::b"]
        );
        let still = &facts(Lang::Python, src).members.decls[0];
        assert_eq!(still.signature, "still: bool = True");
    }

    #[test]
    fn static_members_are_those_of_the_type_itself() {
        let src = "class C {\n  static a = 1;\n  private static readonly b: number = 1;\n  c = 1;\n\
                   \x20 constructor(public d: number) {}\n}\n\
                   enum E { e, f = 1 }\ninterface I { g: number }\nconst K = { h: 1 };\n";
        let members = facts(Lang::TypeScript, src).members;
        let statics = members.decls.iter().filter(|d| d.is_static);
        let statics: Vec<&str> = statics.map(|d| d.name.as_str()).collect();
        assert_eq!(statics, ["a", "b", "e", "f"]);
        let js = facts(Lang::JavaScript, "class C { static a = 1; b = 1 }\n").members;
        assert!(js.decls[0].is_static && !js.decls[1].is_static);
    }

    #[test]
    fn subscripts_are_told_from_attributes() {
        for lang in [Lang::Python, Lang::TypeScript] {
            let uses = facts(lang, "S[\"x\"]\nS.x\nS.x()\nS[\"y\"].x\n")
                .members
                .uses;
            let x = uses.iter().filter(|u| u.name == "x");
            let subscripts: Vec<bool> = x.map(|u| u.subscript).collect();
            assert_eq!(subscripts, [true, false, false, false], "{lang:?}");
        }
    }

    #[test]
    fn javascript_qualifiers() {
        let src = "class C { f() { this.x = 1; this.p.x(); } }\n\
                   S.n.x; S[\"n\"].x; (S)?.x; S[i].x; S().p.x; super.x; `a`.x;\n\
                   function g(S) { const { x } = S; return <X x={S.x} />; }\n";
        for lang in [Lang::JavaScript, Lang::Tsx] {
            assert_uses(
                lang,
                src,
                &[
                    ("x", Write, "this"),
                    ("p", Read, "this"),
                    ("x", Call, "this.p"),
                    ("n", Read, "S"),
                    ("x", Read, "S.n"),
                    ("n", Read, "S"),
                    ("x", Read, "S.n"),
                    ("x", Read, "S"),
                    ("x", Read, "?"),
                    ("p", Read, "?"),
                    ("x", Read, "?"),
                    ("x", Read, "?"),
                    ("x", Read, "?"),
                    ("x", Pattern, "-"),
                    ("x", Read, "~S"),
                ],
            );
        }
        assert_uses(Lang::TypeScript, "a!.x;\n", &[("x", Read, "a")]);
        // Not Python's `self`.
        assert_uses(Lang::JavaScript, "self.x;\n", &[("x", Read, "self")]);
    }

    /// Each local `S` is used as `zz`, the file's own as `ok`.
    #[test]
    fn javascript_local_names_end_with_their_scope() {
        for src in [
            // Outside functions.
            "if (x) { const S = y(); S.zz; } S.ok;",
            "if (x) { S.zz; let S = y(); } else { S.ok; }",
            "{ const { S } = y(); S.zz; { S.zz; } } S.ok;",
            "for (let S = y(); S.zz; ) { S.zz; } S.ok;",
            "for (const S of y()) S.zz; S.ok;",
            "for (const S in y()) { S.zz; } S.ok;",
            "for (const [S] of y()) { S.zz; } S.ok;",
            "for (const { a: S } of y()) { S.zz; } S.ok;",
            "try { S.ok; } catch (S) { S.zz; } S.ok;",
            "try {} catch ({ S }) { S.zz; } S.ok;",
            "switch (x) { case 1: const S = y(); S.zz; default: S.zz; } S.ok;",
            "class C { static { var S = y(); if (x) { S.zz; } } } S.ok;",
            "if (x) { const S = y(); function f() { return S.zz; } } S.ok;",
            // A `var` in a block, and a loop that declares nothing, are the file's.
            "if (x) { var S = y(); S.ok; } S.ok;",
            "for (var S of y()) { S.ok; } S.ok;",
            "for (S of y()) { S.ok; } S.ok;",
            // Inside.
            "function f() { if (x) { const S = y(); S.zz; } S.ok; }",
            "function f() { if (x) { var S = y(); S.zz; } S.zz; } S.ok;",
            "function f() { for (const { S } of y()) { S.zz; } S.ok; }",
            "function f(S) { { S.zz; } } S.ok;",
            "const f = S => S.zz; S.ok;",
        ] {
            for lang in [Lang::JavaScript, Lang::TypeScript] {
                let uses = facts(lang, src).members.uses;
                let uses = uses.iter().filter(|u| u.qualifier.is_some());
                for u in uses {
                    let local = u.qualifier.as_ref().unwrap().local_root;
                    assert_eq!(local, u.name == "zz", "{} in {src}", u.name);
                }
            }
        }
        let namespace = "namespace N { var S = y(); S.zz; } S.ok;";
        assert_uses(
            Lang::TypeScript,
            namespace,
            &[("zz", Read, "~S"), ("ok", Read, "S")],
        );
    }

    #[test]
    fn this_is_the_class_only_where_it_is_bound_to_it() {
        for (src, root) in [
            ("class C { m() { this.x; } }", "this"),
            ("class C { get m() { return this.x; } }", "this"),
            ("class C { m() { f(() => () => this.x); } }", "this"),
            ("class C { f = () => this.x; }", "this"),
            ("class C { f = { k: this.x }; }", "this"),
            ("class C { static { this.x; } }", "static"),
            ("class C { static m() { f(() => this.x); } }", "static"),
            ("class C { static get m() { return this.x; } }", "static"),
            ("class C { static f = this.x; }", "static"),
            ("class C { static f = () => this.x; }", "static"),
            (
                "class C { static m() { class D { n() { this.x; } } } }",
                "this",
            ),
            (
                "class C { static m() { f(function () { this.x; }); } }",
                "?",
            ),
            (
                "class C { m() { return class { static n() { this.x; } }; } }",
                "?",
            ),
            ("class C { m() { class D { n() { this.x; } } } }", "this"),
            ("class C { m() { f(function () { this.x; }); } }", "?"),
            ("class C { m() { function g() { this.x; } } }", "?"),
            ("class C { m() { function* g() { this.x; } } }", "?"),
            (
                "class C { m() { f(function () { return () => this.x; }); } }",
                "?",
            ),
            ("class C { m() { return { n() { this.x; } }; } }", "?"),
            ("class C { m() { return class { n() { this.x; } }; } }", "?"),
            ("class C { m() { return class { f = this.x; }; } }", "?"),
            ("const S = { m() { this.x; } };", "?"),
            ("this.x;", "?"),
        ] {
            for lang in [Lang::JavaScript, Lang::TypeScript] {
                let used = used(lang, src);
                let (name, _, qualifier) = used.last().unwrap();
                assert_eq!((name.as_str(), qualifier.as_str()), ("x", root), "{src}");
            }
        }
        // Nothing is known of what is between the unknown `this` and the name.
        let path = "class C { m() { f(function () { this.p.x; }); } }";
        assert_eq!(used(Lang::TypeScript, path).last().unwrap().2, "?");
        assert_uses(
            Lang::TypeScript,
            "abstract class C { m() { this.x; } }",
            &[("x", Read, "this")],
        );
    }

    #[test]
    fn python_local_names_are_not_the_constant() {
        assert_uses(
            Lang::Python,
            "settings = {\"a\": 1}\ndef f(settings):\n    return settings[\"a\"]\n\
             def g():\n    settings = load()\n    return settings[\"a\"]\n\
             def h():\n    return settings[\"a\"]\n",
            &[
                ("a", Read, "~settings"),
                ("a", Read, "~settings"),
                ("a", Read, "settings"),
            ],
        );
    }

    #[test]
    fn python_qualifiers() {
        assert_uses(
            Lang::Python,
            "def f(self):\n    self.a[\"b\"].x = 1\n    g(x=o.x)\n    o[f\"{a}\"].x\n",
            &[
                ("a", Read, "this"),
                ("b", Read, "this.a"),
                ("x", Write, "this.a.b"),
                ("x", Argument, "-"),
                ("x", Read, "o"),
                ("x", Read, "?"),
            ],
        );
    }

    #[test]
    fn rust_qualifiers() {
        assert_uses(
            Lang::Rust,
            "fn f(&self) { self.x = 1; (*s).x; (&s).0.x; s[0].x; S { x: 1 }; }\n",
            &[
                ("x", Write, "this"),
                ("x", Read, "s"),
                ("x", Read, "s.0"),
                ("x", Read, "?"),
                ("x", Key, "-"),
            ],
        );
        assert_uses(
            Lang::Rust,
            "fn f(&self) { m!(self.a.x, s.x, s.0.x, s.y().x, a::B.x, \"x\"); }\n",
            &[
                ("a", Read, "this"),
                ("x", Read, "this.a"),
                ("x", Read, "s"),
                ("x", Read, "s.0"),
                ("y", Call, "s"),
                ("x", Read, "?"),
                ("x", Read, "?"),
            ],
        );
    }

    #[test]
    fn languages_without_a_member_query_have_no_members() {
        let f = facts(Lang::Go, "package p\ntype S struct { Still bool }\n");
        assert!(f.members.decls.is_empty() && f.members.uses.is_empty());
    }
}
