//! Per-file extraction: parses a source file with tree-sitter and turns query matches
//! into raw facts (definitions, impl blocks, references, imports, members). No cross-file
//! resolution happens here.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, Range};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use tree_sitter::{Node, Parser, Point, Query, QueryCursor, StreamingIterator, Tree};

use crate::go_names::GoNames;
use crate::graph::SymKind;
use crate::js_modules::{JsModule, split_at_exports};
use crate::js_scopes::LocalNames;
use crate::js_values::{JsValue, NamesOfFile, js_values};
use crate::lang::Lang;
use crate::members::{Members, add_members};
use crate::python_scopes::{ImportedName, PythonImport, PythonScopes};
use crate::python_values::{PythonValue, python_values};
use crate::rust_names::{RustNames, rust_names};

#[derive(Debug, Clone)]
pub struct Def {
    pub kind: SymKind,
    pub name: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: String,
    pub doc: Option<String>,
    /// Explicit owner type (Go receivers).
    pub owner: Option<String>,
    /// JS/TS: declared with `export`, or named in an `export { … }` / `export default`.
    pub exported: bool,
}

#[derive(Debug, Clone)]
pub struct ImplBlock {
    pub type_name: String,
    pub trait_name: Option<String>,
    pub start_byte: usize,
    pub end_byte: usize,
    pub line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefKind {
    Call,
    Base,
    TypeRef,
    /// JS/TS identifier used as a value (may name a top-level constant).
    Value,
}

#[derive(Debug, Clone)]
pub struct Ref {
    pub kind: RefKind,
    pub name: String,
    pub qualifier: Option<String>,
    /// The qualifier is a static path (type or module), not a value.
    pub is_static: bool,
    /// The whole qualifier as written (`self.graph`, `pkg.utils`, `crate::store`).
    pub qualifier_path: Option<String>,
    /// JS/TS and Rust: the first name of the reference (the qualifier's root, or the name
    /// itself) is a local binding there (a parameter or variable), not a global.
    pub local_root: bool,
    pub byte: usize,
    pub line: u32,
}

impl Ref {
    /// The first name of the reference: its qualifier up to one of `separators`, or its own.
    pub(crate) fn root(&self, separators: &[char]) -> &str {
        let path = self.qualifier_path.as_deref().unwrap_or(&self.name);
        path.split(separators).next().unwrap_or(path)
    }
}

#[derive(Debug, Clone)]
pub struct Import {
    pub path: String,
    pub names: Vec<String>,
    /// Rust `mod foo;`
    pub is_mod: bool,
    /// JS/TS `export … from '…'`: the file passes the target's exports on.
    pub reexport: bool,
    pub line: u32,
}

#[derive(Debug, Clone)]
pub struct FileFacts {
    pub path: String,
    pub lang: Lang,
    pub lines: u32,
    pub defs: Vec<Def>,
    pub impls: Vec<ImplBlock>,
    pub refs: Vec<Ref>,
    pub imports: Vec<Import>,
    /// JS/TS: the file has an `export` statement (an ES module).
    pub has_exports: bool,
    /// JS/TS: the file has an `import` statement or CommonJS exports: a module, not a
    /// plain script (whose top-level definitions are globals).
    pub is_module: bool,
    /// Names bound by `import { a } from 'p'` / `import a from 'p'` (JS/TS) or
    /// `from p import a` (Python), with `p`; not those given another name (`a as b`).
    pub import_bindings: Vec<(String, String)>,
    /// Imported names that may be something else than what their source calls so: the
    /// default import of a JS/TS module, a Python name that the file also binds in another
    /// way (an assignment, a definition, another import).
    pub unsure_names: HashSet<String>,
    /// Fields and constant keys declared, and where names are used as members. Empty for
    /// languages without a member query.
    pub members: Members,
}

/// A name or path used as a value, which may be a constant or a function (Rust, Go, Python).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValueUse {
    /// `["limits", "MAX"]`
    pub path: Vec<String>,
    /// Where the path starts.
    pub byte: usize,
    pub line: u32,
    /// Among the arguments of a macro, which are tokens and not surely code.
    pub in_macro: bool,
    /// It is what a call calls: for a function that is a call, not a use of its value.
    pub is_called: bool,
}

impl ValueUse {
    pub fn new(path: Vec<String>, node: Node) -> Self {
        ValueUse {
            path,
            byte: node.start_byte(),
            line: node.start_position().row as u32 + 1,
            in_macro: false,
            is_called: false,
        }
    }
}

/// Whether `node`, with these nodes `around` it (outermost first), is what a call calls:
/// also as `far::<u8>`, `far[int]` or `(far)`. For Rust and Go.
pub(crate) fn is_called(node: Node, around: &[Node]) -> bool {
    let mut called = node;
    for &parent in around.iter().rev() {
        let field = match parent.kind() {
            "call_expression" | "generic_function" => "function",
            "index_expression" => "operand",
            "parenthesized_expression" => {
                called = parent;
                continue;
            }
            _ => return false,
        };
        if parent.child_by_field_name(field) != Some(called) {
            return false;
        }
        if parent.kind() == "call_expression" {
            return true;
        }
        called = parent;
    }
    false
}

/// The facts of a file with those only the indexer uses, kept apart because every field
/// of `FileFacts` is public.
pub(crate) struct IndexFacts {
    file: FileFacts,
    /// JS/TS: what the file imports and exports, by name.
    pub js_module: JsModule,
    pub rust_names: RustNames,
    /// JS/TS: the names used as values, which may be functions or classes.
    pub js_values: Vec<JsValue>,
    /// JS/TS: where the definitions start that a function or a block around hides from the
    /// rest of the file. In a callback without a name (`describe(() => { … })`) they have the
    /// file as parent, as those of the top level.
    pub inner_defs: HashSet<usize>,
    /// Whether the file has a syntax error.
    pub has_errors: bool,
    pub python_names: PythonNames,
    pub go_names: GoNames,
    /// Rust: where the macro calls (`name!(…)`) among `refs` start.
    macro_calls: HashSet<usize>,
    /// JS/TS: where the classes after an `instanceof` among `refs` start.
    tested_classes: HashSet<usize>,
    /// JS/TS: where the `refs` start whose first name is a local one taken from a module
    /// loaded there (`const { a } = await import('./a')`).
    loaded_names: HashSet<usize>,
    /// JS/TS: the calls among `refs` to a destructured member of a value with a type.
    pub member_calls: Vec<MemberCall>,
}

/// A call to a member of a value by the name destructuring gave it: `go()` with
/// `{ run: go }: Props`.
pub(crate) struct MemberCall {
    pub member: String,
    /// The names of the types of the value.
    pub types: Vec<String>,
    pub byte: usize,
    pub line: u32,
}

/// The imports of a Python file, and which of them its references start with.
#[derive(Default)]
pub(crate) struct PythonNames {
    pub imports: Vec<PythonImport>,
    /// Where a reference starts with an imported name -> what that stands for.
    pub used: HashMap<usize, ImportedName>,
    /// The names used as values, which may be functions or classes.
    pub values: Vec<PythonValue>,
    /// Where the functions start that set or delete a property.
    pub accessors: HashSet<usize>,
}

impl PythonNames {
    fn new(tree: &Tree, scopes: PythonScopes, refs: &[Ref], source: &[u8]) -> Self {
        let (values, accessors) = python_values(tree, source, &scopes);
        let names = scopes.imported_names();
        let mut used = HashMap::new();
        for r in refs {
            // In `m.Base` the name says nothing without `m`.
            let is_member = r.byte > 0 && source[r.byte - 1] == b'.';
            let root = r.root(&['.']);
            if !is_member
                && names.contains(root)
                && let Some(imported) = scopes.imported(root, r.byte)
            {
                used.insert(r.byte, imported);
            }
        }
        PythonNames {
            used,
            values,
            accessors,
            imports: scopes.into_imports(),
        }
    }
}

impl IndexFacts {
    /// Whether the name `r`, one of `refs`, starts with is that of a parameter, a variable or
    /// a function around it. A type is never one.
    pub fn is_shadowed(&self, r: &Ref) -> bool {
        r.local_root && r.kind != RefKind::TypeRef
    }

    /// Whether the name `r`, one of `refs`, starts with is that of something of its own
    /// scope, which cannot be what the file imports as such.
    pub fn is_local(&self, r: &Ref) -> bool {
        self.is_shadowed(r) && !self.loaded_names.contains(&r.byte)
    }

    /// Whether `r`, one of `refs`, calls a macro. In `name!(…).f()` the call of `f` starts
    /// at the same byte, but has a qualifier.
    pub fn is_macro_call(&self, r: &Ref) -> bool {
        r.kind == RefKind::Call && r.qualifier.is_none() && self.macro_calls.contains(&r.byte)
    }

    /// Whether `r`, one of `refs`, is the class of an `instanceof`.
    pub fn is_tested_class(&self, r: &Ref) -> bool {
        r.kind == RefKind::TypeRef && self.tested_classes.contains(&r.byte)
    }

    /// Whether some of the `refs` is the class of an `instanceof`.
    pub fn tests_classes(&self) -> bool {
        !self.tested_classes.is_empty()
    }
}

impl Deref for IndexFacts {
    type Target = FileFacts;

    fn deref(&self) -> &FileFacts {
        &self.file
    }
}

/// How a name is used as a member or key (see the member queries in `lang.rs`). The
/// order is the priority when one name matches several patterns (a dict key is also a
/// string): the first wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MemberUseKind {
    /// A field, property or enum member declared in a type, class or enum, or a key of
    /// the literal a top-level constant is initialised with.
    Declaration,
    /// A key in an object, dict or struct literal.
    Key,
    /// A key in a destructuring pattern.
    Pattern,
    /// A keyword argument or JSX attribute.
    Argument,
    Write,
    Call,
    Read,
    /// A string literal equal to the name.
    Text,
}

impl MemberUseKind {
    fn of_capture(capture: &str) -> Option<MemberUseKind> {
        Some(match capture {
            "member.field" => MemberUseKind::Declaration,
            "member.key" => MemberUseKind::Key,
            "member.pattern" => MemberUseKind::Pattern,
            "member.argument" => MemberUseKind::Argument,
            "member.string" => MemberUseKind::Text,
            _ => return None,
        })
    }
}

/// A use of a name as a member or key: where the name itself is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberUse {
    pub name: String,
    pub kind: MemberUseKind,
    pub byte: usize,
    pub line: u32,
}

/// One query per language (`Lang::ALL` order), compiled on first use: a tool call that
/// parses a few files compiles only their languages' queries. `None`: no query.
type Compiled = [OnceLock<Option<Result<Query, String>>>; Lang::ALL.len()];

/// `lang`'s query in `cache`, compiled from `source` the first time.
fn compiled(
    cache: &'static Compiled,
    lang: Lang,
    source: impl FnOnce(Lang) -> Option<String>,
    what: &str,
) -> Result<Option<&'static Query>> {
    let slot = Lang::ALL.iter().position(|&l| l == lang);
    let slot = &cache[slot.expect("every language is in Lang::ALL")];
    let query = slot.get_or_init(|| {
        let source = source(lang)?;
        Some(Query::new(&lang.grammar(), &source).map_err(|e| format!("{e:?}")))
    });
    match query {
        Some(Ok(q)) => Ok(Some(q)),
        Some(Err(e)) => Err(anyhow!("invalid {lang:?} {what}: {e}")),
        None => Ok(None),
    }
}

fn query_for(lang: Lang) -> Result<&'static Query> {
    static QUERIES: Compiled = [const { OnceLock::new() }; Lang::ALL.len()];
    compiled(&QUERIES, lang, |l| Some(l.query_source()), "query")?
        .ok_or_else(|| anyhow!("no query for {lang:?}"))
}

/// The member query of `lang`, if it has one.
fn member_query_for(lang: Lang) -> Result<Option<&'static Query>> {
    static QUERIES: Compiled = [const { OnceLock::new() }; Lang::ALL.len()];
    compiled(&QUERIES, lang, Lang::member_query_source, "member query")
}

/// Validates all built-in queries.
#[cfg(test)]
pub fn check_queries() -> Vec<(Lang, Result<()>)> {
    Lang::ALL
        .iter()
        .map(|&l| (l, query_for(l).and(member_query_for(l)).map(|_| ())))
        .collect()
}

pub fn parse(path: &str, lang: Lang, source: &[u8]) -> Result<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar())?;
    parser
        .parse(source, None)
        .with_context(|| format!("failed to parse {path}"))
}

/// What has a name in `name_places`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Named {
    Definition,
    Call,
}

/// Where a name is in its definition or in a call of it.
#[derive(PartialEq, Eq, Debug)]
pub(crate) struct NamePlace {
    pub line: u32,
    /// What it is called on: `x` of `x.name()`, `m` of `m::name()`.
    pub qualifier: Option<String>,
}

/// The places of `name` in the definitions or calls (`what`) of it starting at the line
/// `start` of a file (`tree`, parsed from `source`), by line. The facts only keep that
/// line, which in a chain of calls or after an attribute is not the one of the name.
pub(crate) fn name_places(
    tree: &Tree,
    lang: Lang,
    source: &[u8],
    name: &str,
    start: u32,
    what: Named,
) -> Result<Vec<NamePlace>> {
    let query = query_for(lang)?;
    let captures = query.capture_names();
    let line = |n: Node| n.start_position().row as u32 + 1;
    let mut found = Vec::new();
    let mut cursor = QueryCursor::new();
    // Only what is on that line, at least in part.
    let row = start as usize - 1;
    cursor.set_point_range(Point::new(row, 0)..Point::new(row + 1, 0));
    let mut matches = cursor.matches(query, tree.root_node(), source);
    while let Some(m) = matches.next() {
        let (mut whole, mut named, mut qualifier) = (None, None, None);
        for c in m.captures() {
            match captures[c.index as usize] {
                "name" => named = Some(c.node),
                "qualifier" | "scope" => qualifier = c.node.utf8_text(source).ok(),
                "call" => whole = Some((c.node, Named::Call)),
                capture if capture.starts_with("def.") => {
                    whole = Some((c.node, Named::Definition));
                }
                _ => {}
            }
        }
        if let (Some((node, kind)), Some(named)) = (whole, named)
            && (kind, line(node)) == (what, start)
            && named.utf8_text(source) == Ok(name)
        {
            found.push(NamePlace {
                line: line(named),
                qualifier: qualifier.map(str::to_string),
            });
        }
    }
    found.sort_by_key(|place| place.line);
    Ok(found)
}

/// Where a name is used as a member or key in a file (`tree`, parsed from `source`), in
/// source order: member accesses, literal and pattern keys, field declarations, keyword
/// arguments and string literals equal to it. Only uses of `only` when given. Empty for
/// languages without a member query.
pub fn member_uses(
    tree: &Tree,
    lang: Lang,
    source: &[u8],
    only: Option<&str>,
) -> Result<Vec<MemberUse>> {
    let nodes = member_nodes(tree, lang, source, only)?;
    Ok(nodes
        .into_iter()
        .map(|m| MemberUse {
            name: member_name(m.name, source).to_string(),
            kind: m.kind,
            byte: m.name.start_byte(),
            line: m.name.start_position().row as u32 + 1,
        })
        .collect())
}

/// A name used as a member or key, as a node of the tree.
pub(crate) struct MemberNode<'t> {
    pub name: Node<'t>,
    pub kind: MemberUseKind,
    /// The whole access (`x.name`), when it is parsed as one.
    pub access: Option<Node<'t>>,
}

/// The name at a `MemberNode::name`. In a JS/TS string, `"a\tb"`, that is only the first
/// of the parts its escape sequences split it into: the name is everything between the
/// quotes, as written.
pub(crate) fn member_name<'s>(name: Node, source: &'s [u8]) -> &'s str {
    let closing_quote = matches!(name.kind(), "string_fragment" | "escape_sequence")
        .then(|| name.parent())
        .flatten()
        .filter(|string| string.kind() == "string")
        .and_then(|string| string.child(string.child_count().saturating_sub(1)));
    let end = closing_quote.map_or(name.end_byte(), |quote| quote.start_byte());
    let text = source.get(name.start_byte()..end);
    text.and_then(|t| std::str::from_utf8(t).ok()).unwrap_or("")
}

/// The nodes `member_uses` reports, for it and for the members kept in the facts.
pub(crate) fn member_nodes<'t>(
    tree: &'t Tree,
    lang: Lang,
    source: &[u8],
    only: Option<&str>,
) -> Result<Vec<MemberNode<'t>>> {
    let Some(query) = member_query_for(lang)? else {
        return Ok(Vec::new());
    };
    let names = query.capture_names();
    let mut uses = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), source);
    while let Some(m) = matches.next() {
        let (mut access, mut name, mut kind) = (None, None, None);
        for c in m.captures() {
            match names[c.index as usize] {
                "member.access" => access = Some(c.node),
                "name" => name = Some(c.node),
                "member.token" => {
                    kind = token_access_kind(c.node);
                    name = Some(c.node);
                }
                capture => {
                    kind = MemberUseKind::of_capture(capture);
                    name = Some(c.node);
                }
            }
        }
        let Some(name) = name else {
            continue;
        };
        if only.is_some_and(|o| o != member_name(name, source)) {
            continue;
        }
        let kind = match (access, kind) {
            (Some(access), _) => access_kind(access),
            (None, Some(MemberUseKind::Key)) if declares_constant_key(name) => {
                MemberUseKind::Declaration
            }
            (None, Some(kind)) => kind,
            (None, None) => continue,
        };
        uses.push(MemberNode { name, kind, access });
    }
    uses.sort_by_key(|u| (u.name.start_byte(), u.kind));
    uses.dedup_by_key(|u| u.name.start_byte());
    Ok(uses)
}

/// Whether a member access (`x.name`, `x["name"]`) is written, called or read.
fn access_kind(access: Node) -> MemberUseKind {
    let Some(parent) = access.parent() else {
        return MemberUseKind::Read;
    };
    let is = |field: &str| {
        parent
            .child_by_field_name(field)
            .is_some_and(|c| c.id() == access.id())
    };
    match parent.kind() {
        "assignment_expression"
        | "augmented_assignment_expression"
        | "assignment"
        | "augmented_assignment"
        | "compound_assignment_expr"
            if is("left") =>
        {
            MemberUseKind::Write
        }
        "update_expression" | "delete_statement" => MemberUseKind::Write,
        "unary_expression" if parent.child(0).is_some_and(|op| op.kind() == "delete") => {
            MemberUseKind::Write
        }
        "call_expression" | "call" if is("function") => MemberUseKind::Call,
        _ => MemberUseKind::Read,
    }
}

/// An identifier among a macro's tokens (Rust `format!("{}", x.name)`), which are not
/// parsed as expressions: a member access when it follows a `.`, called when a
/// parenthesised token tree follows it (after a turbofish, `x.collect::<Vec<_>>()`), read
/// otherwise. `None`: not after a `.`.
fn token_access_kind(token: Node) -> Option<MemberUseKind> {
    token.prev_sibling().filter(|p| p.kind() == ".")?;
    let called = skip_turbofish(token.next_sibling())
        .filter(|n| n.kind() == "token_tree")
        .and_then(|n| n.child(0))
        .is_some_and(|open| open.kind() == "(");
    Some(if called {
        MemberUseKind::Call
    } else {
        MemberUseKind::Read
    })
}

/// The token after a macro's `::<…>` turbofish starting at `token`, or `token` itself
/// when no turbofish starts there.
pub(crate) fn skip_turbofish(token: Option<Node>) -> Option<Node> {
    let open = token
        .filter(|t| t.kind() == "::")
        .and_then(|colons| colons.next_sibling())
        .filter(|t| t.kind() == "<");
    let Some(open) = open else { return token };
    let mut depth = 0usize;
    let mut cur = Some(open);
    while let Some(t) = cur {
        match t.kind() {
            "<" => depth += 1,
            ">" => depth = depth.saturating_sub(1),
            ">>" => depth = depth.saturating_sub(2),
            _ => {}
        }
        cur = t.next_sibling();
        if depth == 0 {
            return cur;
        }
    }
    None
}

/// A key of the literal a top-level constant is initialised with (`const SHEETS = { a: 1 }`,
/// also `as const`, in JS/TS; `SHEETS = {"a": 1}` in Python), nested keys included: the
/// constant declares it. A literal given a type (`: T`, `as T`, `satisfies T`) writes the
/// fields of that type instead.
fn declares_constant_key(key: Node) -> bool {
    let mut cur = key.parent();
    while let Some(n) = cur {
        match n.kind() {
            "pair" | "object" | "dictionary" | "string" | "parenthesized_expression" => {
                cur = n.parent()
            }
            // `x as const` has no type child.
            "as_expression" if n.named_child_count() == 1 => cur = n.parent(),
            "variable_declarator" => {
                return n.child_by_field_name("type").is_none()
                    && n.parent()
                        .and_then(|d| d.parent())
                        .is_some_and(|p| matches!(p.kind(), "program" | "export_statement"));
            }
            "assignment" => {
                return n
                    .parent()
                    .and_then(|s| s.parent())
                    .is_some_and(|p| p.kind() == "module");
            }
            _ => return false,
        }
    }
    false
}

pub fn extract(path: &str, lang: Lang, source: &[u8]) -> Result<FileFacts> {
    index_facts(path, lang, source).map(|facts| facts.file)
}

/// The first name of `r`: `a` in `a.b.f()` and `a::f()`.
fn root_of(r: &Ref) -> &str {
    r.root(&['.', '?', ':'])
}

/// The reference to a class by the expression `class`: `Oops` or `errors.Oops`.
fn class_ref(class: Node, source: &[u8]) -> Option<Ref> {
    let text = |n: Node| n.utf8_text(source).unwrap_or("").to_string();
    let (name, qualifier) = match class.kind() {
        "identifier" => (class, None),
        "member_expression" => (
            class.child_by_field_name("property")?,
            class.child_by_field_name("object").map(text),
        ),
        _ => return None,
    };
    Some(Ref {
        kind: RefKind::TypeRef,
        name: text(name),
        qualifier: qualifier.as_deref().map(last_segment),
        is_static: false,
        qualifier_path: qualifier,
        byte: class.start_byte(),
        line: class.start_position().row as u32 + 1,
        local_root: false,
    })
}

/// `extract`, with what only the indexer uses.
pub(crate) fn index_facts(path: &str, lang: Lang, source: &[u8]) -> Result<IndexFacts> {
    let trees = split_at_exports(parse(path, lang, source)?, lang, source)?;
    let query = query_for(lang)?;
    let names = query.capture_names();

    let mut facts = FileFacts {
        path: path.to_string(),
        lang,
        lines: source.iter().filter(|&&b| b == b'\n').count() as u32 + 1,
        defs: Vec::new(),
        impls: Vec::new(),
        refs: Vec::new(),
        imports: Vec::new(),
        has_exports: false,
        is_module: false,
        import_bindings: Vec::new(),
        unsure_names: HashSet::new(),
        members: Members::default(),
    };
    let mut macro_calls: HashSet<usize> = HashSet::new();
    let mut tested_classes: HashSet<usize> = HashSet::new();
    let mut loaded_names: HashSet<usize> = HashSet::new();
    let mut member_calls: Vec<MemberCall> = Vec::new();
    let mut export_names: HashSet<String> = HashSet::new();
    let mut local_patterns: Vec<(Node, Node)> = Vec::new();
    let mut value_refs: Vec<Ref> = Vec::new();
    // JS/TS: the names of classes and enums, each with the root of its tree.
    let mut class_names: Vec<(Node, Node)> = Vec::new();
    // Each with its parent.
    let mut value_names: Vec<(Node, Node)> = Vec::new();

    let text = |n: Node| n.utf8_text(source).unwrap_or("").to_string();

    let mut cursor = QueryCursor::new();
    for tree in &trees {
        let mut matches = cursor.matches(query, tree.root_node(), source);
        while let Some(m) = matches.next() {
            let mut caps: HashMap<&str, Node> = HashMap::new();
            let mut import_names = Vec::new();
            for c in m.captures() {
                let cname = names[c.index as usize];
                if cname == "import.name" {
                    import_names.push(text(c.node));
                } else {
                    caps.insert(cname, c.node);
                }
            }

            if let Some((kind, node)) = caps
                .iter()
                .find_map(|(k, n)| k.strip_prefix("def.").map(|k| (k, *n)))
            {
                let Some(kind) = SymKind::parse(kind) else {
                    continue;
                };
                let Some(name_node) = caps.get("name") else {
                    continue;
                };
                for (name, range) in declared_names(node, *name_node, source) {
                    facts.defs.push(Def {
                        kind,
                        name,
                        start_byte: range.start,
                        end_byte: range.end,
                        start_line: node.start_position().row as u32 + 1,
                        end_line: node.end_position().row as u32 + 1,
                        signature: signature_of(node, lang, node.start_byte(), source),
                        doc: doc_of(node, source),
                        owner: caps.get("owner").map(|n| simple_type_name(&text(*n))),
                        exported: lang.family() == Lang::JavaScript.family()
                            && has_export_ancestor(node),
                    });
                }
            } else if let Some(node) = caps.get("impl") {
                let Some(ty) = caps.get("impl.type") else {
                    continue;
                };
                facts.impls.push(ImplBlock {
                    type_name: simple_type_name(&text(*ty)),
                    trait_name: caps.get("impl.trait").map(|n| simple_type_name(&text(*n))),
                    start_byte: node.start_byte(),
                    end_byte: node.end_byte(),
                    line: node.start_position().row as u32 + 1,
                });
            } else if let Some(node) = caps
                .get("import")
                .or(caps.get("import.mod"))
                .or(caps.get("import.reexport"))
            {
                let Some(path_node) = caps.get("path") else {
                    continue;
                };
                facts.imports.push(Import {
                    path: text(*path_node)
                        .trim_matches(|c| c == '"' || c == '\'')
                        .to_string(),
                    names: import_names,
                    is_mod: caps.contains_key("import.mod"),
                    reexport: caps.contains_key("import.reexport"),
                    line: node.start_position().row as u32 + 1,
                });
            } else if caps.contains_key("export") {
                facts.has_exports = true;
            } else if caps.contains_key("esm") || caps.contains_key("commonjs") {
                facts.is_module = true;
            } else if let Some(n) = caps.get("export.name") {
                export_names.insert(text(*n));
            } else if let (Some(n), Some(from)) =
                (caps.get("import.binding"), caps.get("import.from"))
            {
                if n.parent().is_some_and(|p| p.kind() == "import_clause") {
                    facts.unsure_names.insert(text(*n));
                }
                facts.import_bindings.push((text(*n), text(*from)));
            } else if let Some(node) = caps.get("binding.pattern") {
                local_patterns.push((tree.root_node(), *node));
            } else if let Some(node) = caps.get("binding.class") {
                class_names.push((tree.root_node(), *node));
            } else if let Some(node) = caps.get("valueref") {
                // Looked for once: it is slow (`Node::parent` goes down from the root).
                let Some(parent) = node.parent().filter(|p| !is_only_a_name(*node, *p)) else {
                    continue;
                };
                value_names.push((*node, parent));
                value_refs.push(Ref {
                    kind: RefKind::Value,
                    name: text(*node),
                    qualifier: None,
                    is_static: false,
                    qualifier_path: None,
                    byte: node.start_byte(),
                    line: node.start_position().row as u32 + 1,
                    local_root: false,
                });
            } else if let Some(operator) = caps.get("instanceof") {
                let class = operator.next_named_sibling();
                if let Some(class) = class.and_then(|class| class_ref(class, source)) {
                    tested_classes.insert(class.byte);
                    value_refs.push(class);
                }
            } else if let Some(node) = caps.get("call") {
                let Some(name_node) = caps.get("name") else {
                    continue;
                };
                if node.kind() == "macro_invocation" {
                    macro_calls.insert(node.start_byte());
                }
                facts.refs.push(Ref {
                    kind: RefKind::Call,
                    name: text(*name_node),
                    qualifier: caps
                        .get("qualifier")
                        .or(caps.get("scope"))
                        .map(|n| last_segment(&text(*n))),
                    is_static: caps.contains_key("scope"),
                    qualifier_path: caps
                        .get("qualifier")
                        .or(caps.get("scope"))
                        .map(|n| text(*n)),
                    byte: node.start_byte(),
                    line: node.start_position().row as u32 + 1,
                    local_root: false,
                });
            } else if let Some((kind, node)) = caps
                .get("base")
                .map(|n| (RefKind::Base, *n))
                .or(caps.get("typeref").map(|n| (RefKind::TypeRef, *n)))
            {
                facts.refs.push(Ref {
                    kind,
                    name: simple_type_name(&text(node)),
                    qualifier: None,
                    is_static: false,
                    qualifier_path: None,
                    byte: node.start_byte(),
                    line: node.start_position().row as u32 + 1,
                    local_root: false,
                });
            }
        }
    }

    let (names, locals) = match lang {
        Lang::Rust => rust_names(&trees[0], source),
        _ => (
            RustNames::default(),
            LocalNames::new(&local_patterns, source),
        ),
    };
    let mut go_names = GoNames::default();
    if lang == Lang::Go {
        go_names = GoNames::new(&trees[0], source);
    }
    for r in &mut facts.refs {
        let root = root_of(r);
        let local_root = locals.bound_at(root, r.byte);
        if locals.is_loaded_at(root, r.byte) {
            loaded_names.insert(r.byte);
        }
        if r.kind == RefKind::Call
            && r.qualifier.is_none()
            && let Some((types, member)) = locals.member_at(root, r.byte)
        {
            member_calls.push(MemberCall {
                member: member.to_string(),
                types: types.to_vec(),
                byte: r.byte,
                line: r.line,
            });
        }
        r.local_root = local_root;
    }
    // A value ref shadowed by a local binding is not the constant or the class.
    facts.refs.extend(
        value_refs
            .into_iter()
            .filter(|r| !locals.bound_at(root_of(r), r.byte)),
    );

    dedupe_defs(&mut facts.defs);
    // `export { a }` names a top-level definition (defs are sorted by start, -end).
    let mut end_of_open = 0;
    for d in &mut facts.defs {
        if d.start_byte >= end_of_open {
            d.exported |= export_names.contains(&d.name);
            end_of_open = d.end_byte;
        }
    }
    // A supertype is also matched as a plain type reference: keep only the inheritance.
    let bases: HashSet<usize> = facts
        .refs
        .iter()
        .filter(|r| r.kind == RefKind::Base)
        .map(|r| r.byte)
        .collect();
    facts
        .refs
        .retain(|r| r.kind != RefKind::TypeRef || !bases.contains(&r.byte));
    let python_scopes = (lang == Lang::Python).then(|| PythonScopes::new(&trees[0], source));
    if let Some(scopes) = &python_scopes {
        let rebound = scopes.rebound_imports();
        facts.unsure_names.extend(rebound.map(str::to_string));
    }
    let is_local = |name: &str, byte: usize| match &python_scopes {
        Some(scopes) => scopes.is_local(name, byte),
        None => locals.bound_at(name, byte),
    };
    let mut js_module = JsModule::default();
    for tree in &trees {
        let FileFacts { members, defs, .. } = &mut facts;
        add_members(members, tree, lang, source, defs, is_local)?;
        if lang.family() == Lang::JavaScript.family() {
            js_module.add_statements(tree, source);
        }
    }
    let classes = LocalNames::of_classes(&class_names, source);
    let mut known: HashSet<&str> = facts.defs.iter().map(|d| d.name.as_str()).collect();
    let imports = js_module.imports.iter().chain(&js_module.required);
    known.extend(imports.map(|i| i.local.as_str()));
    let names_of_file = NamesOfFile {
        known,
        locals: &locals,
        classes: &classes,
    };
    let js_values = js_values(&value_names, &names_of_file, source);
    let mut inner_defs = HashSet::new();
    if lang.family() == Lang::JavaScript.family() {
        let is_inner = |d: &&Def| {
            locals.bound_at(&d.name, d.start_byte) || classes.bound_at(&d.name, d.start_byte)
        };
        inner_defs.extend(facts.defs.iter().filter(is_inner).map(|d| d.start_byte));
    }
    let python_names = match python_scopes {
        Some(scopes) => PythonNames::new(&trees[0], scopes, &facts.refs, source),
        None => PythonNames::default(),
    };
    Ok(IndexFacts {
        file: facts,
        js_module,
        rust_names: names,
        js_values,
        inner_defs,
        has_errors: trees.iter().any(|t| t.root_node().has_error()),
        python_names,
        go_names,
        macro_calls,
        tested_classes,
        loaded_names,
        member_calls,
    })
}

pub(crate) const FUNCTION_KINDS: &[&str] = &[
    "function_declaration",
    "function_expression",
    "function",
    "arrow_function",
    "method_definition",
    "generator_function_declaration",
    "generator_function",
];

/// Identifiers in import/export clauses name bindings, not uses of a value; those in
/// `[limit: number, ...rest: T[]]` and `{ [key: string]: T }` are only for the reader.
fn is_only_a_name(node: Node, parent: Node) -> bool {
    match parent.kind() {
        "import_specifier"
        | "import_clause"
        | "import_require_clause"
        | "namespace_import"
        | "export_specifier"
        // `export default name`
        | "export_statement" => true,
        "index_signature" | "required_parameter" | "optional_parameter" => {
            parent.child_by_field_name("name") == Some(node)
        }
        "rest_pattern" => parent.parent().is_some_and(|p| is_only_a_name(parent, p)),
        _ => false,
    }
}

/// `export function f`, `export class C`, `export const x = …`, `export default …`.
fn has_export_ancestor(node: Node) -> bool {
    let mut cur = node.parent();
    // A declarator sits in a declaration statement, which sits in the export.
    for _ in 0..2 {
        match cur {
            Some(p) if p.kind() == "export_statement" => return true,
            Some(p) if p.kind().ends_with("declaration") => cur = p.parent(),
            _ => return false,
        }
    }
    false
}

/// The names that `node`, a declaration matched with `name`, declares, and the bytes of each:
/// the whole node, unless it is a Go `const A, B = 1, 2` or `var A, B int`. There every name
/// is its own range, and all are read here, since the query may match only the first.
fn declared_names(node: Node, name: Node, source: &[u8]) -> Vec<(String, Range<usize>)> {
    let text = |n: Node| n.utf8_text(source).unwrap_or("").to_string();
    if matches!(node.kind(), "const_spec" | "var_spec") {
        let mut cursor = node.walk();
        let names = node.children_by_field_name("name", &mut cursor);
        // The commas have the field too.
        let names: Vec<Node> = names.filter(|n| n.is_named()).collect();
        if names.len() > 1 {
            let names = names.into_iter().map(|n| (text(n), n.byte_range()));
            return names.filter(|(name, _)| name != "_").collect();
        }
    }
    vec![(text(name), node.byte_range())]
}

/// The same node can match several definition patterns (e.g. a Go `type_spec`
/// matches both the struct and the generic type pattern): keep the most specific.
fn dedupe_defs(defs: &mut Vec<Def>) {
    let mut best: HashMap<(usize, usize), usize> = HashMap::new();
    let mut keep = vec![true; defs.len()];
    for (i, d) in defs.iter().enumerate() {
        match best.get(&(d.start_byte, d.end_byte)) {
            Some(&j) if defs[j].kind.specificity() >= d.kind.specificity() => keep[i] = false,
            Some(&j) => {
                keep[j] = false;
                best.insert((d.start_byte, d.end_byte), i);
            }
            None => {
                best.insert((d.start_byte, d.end_byte), i);
            }
        }
    }
    let mut i = 0;
    defs.retain(|_| {
        i += 1;
        keep[i - 1]
    });
    defs.sort_by_key(|d| (d.start_byte, std::cmp::Reverse(d.end_byte)));
}

/// The signature of the declaration `node`, from its byte `start` on: a JS/TS function up
/// to its body, anything else its first line.
pub(crate) fn signature_of(node: Node, lang: Lang, start: usize, source: &[u8]) -> String {
    let is_js = lang.family() == Lang::JavaScript.family();
    match is_js.then(|| js_header_end(node)).flatten() {
        Some(end) => truncate(one_line(&without_comments(node, start..end, source)), 200),
        None => signature_text(&source[start..node.end_byte()]),
    }
}

/// Where the body of a JS/TS function starts (also of one that is the value of a variable
/// or field), or its declaration ends when it has none. `None`: not a function.
fn js_header_end(node: Node) -> Option<usize> {
    if matches!(
        node.kind(),
        "function_signature" | "method_signature" | "abstract_method_signature"
    ) {
        return Some(node.end_byte());
    }
    let is_function = |n: &Node| FUNCTION_KINDS.contains(&n.kind());
    let function = Some(node)
        .filter(is_function)
        .or_else(|| node.child_by_field_name("value").filter(is_function))?;
    let body = function.child_by_field_name("body")?;
    Some(body.start_byte())
}

/// The text of `range`, which is in `node`, without its comments.
fn without_comments(node: Node, range: Range<usize>, source: &[u8]) -> String {
    let mut comments = Vec::new();
    comments_before(node, range.end, &mut comments);
    let mut text = String::new();
    let mut from = range.start;
    for comment in comments.into_iter().filter(|c| c.start >= range.start) {
        text.push_str(&String::from_utf8_lossy(&source[from..comment.start]));
        text.truncate(text.trim_end_matches(' ').len());
        from = comment.end;
        if text.ends_with(['(', '[', '<']) {
            from += source[from..].iter().take_while(|&&b| b == b' ').count();
        }
    }
    text.push_str(&String::from_utf8_lossy(&source[from..range.end]));
    text
}

/// The comments in `node` that start before `end`, in source order.
fn comments_before(node: Node, end: usize, out: &mut Vec<Range<usize>>) {
    let mut cursor = node.walk();
    let children = node.children(&mut cursor);
    for child in children.take_while(|c| c.start_byte() < end) {
        if child.kind() == "comment" {
            out.push(child.byte_range());
        } else {
            comments_before(child, end, out);
        }
    }
}

/// `text` with its lines joined, as a list written on one line: no space inside brackets,
/// no comma after the last item.
fn one_line(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with([')', ']', '}', '>']) && out.ends_with(',') {
            out.pop();
        }
        let is_tight = out.ends_with(['(', '[', '<']) || line.starts_with([')', ']', '>', ',']);
        if !out.is_empty() && !is_tight {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

/// The first line of a declaration, without the brace opening its body.
fn signature_text(body: &[u8]) -> String {
    let first = String::from_utf8_lossy(body.split(|&b| b == b'\n').next().unwrap_or(b""))
        .trim()
        .trim_end_matches('{')
        .trim()
        .to_string();
    truncate(first, 200)
}

/// Collects comments directly above a definition (skipping attributes/decorators),
/// or the docstring for Python definitions.
fn doc_of(node: Node, source: &[u8]) -> Option<String> {
    // Comments sit before the whole statement: `/** doc */ export const f = () => {}`.
    // A declaration with several declarators keeps its comment to itself.
    let mut anchor = node;
    while let Some(p) = anchor.parent().filter(|p| match p.kind() {
        "export_statement" => true,
        "lexical_declaration" | "variable_declaration" => p.named_child_count() == 1,
        _ => false,
    }) {
        anchor = p;
    }
    let mut lines = Vec::new();
    let mut prev = anchor.prev_sibling();
    while let Some(p) = prev {
        let kind = p.kind();
        if kind.contains("comment") {
            if p.end_position().row + 1 < anchor.start_position().row && lines.is_empty() {
                break;
            }
            let t = p.utf8_text(source).unwrap_or("");
            lines.push(clean_comment(t));
        } else if !(kind.contains("attribute") || kind == "decorator") {
            break;
        }
        prev = p.prev_sibling();
        if lines.len() >= 6 {
            break;
        }
    }
    lines.reverse();
    let mut doc = lines.join(" ").trim().to_string();

    if doc.is_empty() {
        // Python docstring: first statement of the body is a string.
        if let Some(body) = node.child_by_field_name("body")
            && let Some(first) = body.named_child(0)
            && first.kind() == "expression_statement"
            && let Some(s) = first.named_child(0).filter(|s| s.kind() == "string")
        {
            doc = s
                .utf8_text(source)
                .unwrap_or("")
                .trim_matches(|c| c == '"' || c == '\'')
                .trim()
                .to_string();
        }
    }
    // Comments opening a function's body (`fn f() { // does X`), for code documented
    // inside; for a class or trait they would be its first member's doc.
    let function_like = {
        let k = node.kind();
        k.contains("function") || k.contains("method") || k == "variable_declarator"
    };
    if doc.is_empty() && function_like {
        let body = node.child_by_field_name("body").or_else(|| {
            node.child_by_field_name("value")
                .and_then(|v| v.child_by_field_name("body"))
        });
        if let Some(body) = body {
            let mut cursor = body.walk();
            let leading: Vec<String> = body
                .named_children(&mut cursor)
                .take_while(|c| c.kind().contains("comment"))
                .take(6)
                .map(|c| clean_comment(c.utf8_text(source).unwrap_or("")))
                .filter(|c| !is_directive(c))
                .collect();
            doc = leading.join(" ").trim().to_string();
        }
    }
    (!doc.is_empty()).then(|| truncate(doc, 300))
}

/// Tool directives and notes (`TODO`, `eslint-disable`, `noqa`…), not descriptions.
fn is_directive(comment: &str) -> bool {
    let c = comment.trim_start().to_lowercase();
    [
        "todo", "fixme", "hack", "xxx", "eslint", "prettier", "@ts-", "noqa", "pylint", "nolint",
        "type:", "clippy", "istanbul", "c8 ", "biome-",
    ]
    .iter()
    .any(|p| c.starts_with(p))
}

fn clean_comment(t: &str) -> String {
    t.lines()
        .map(|l| {
            l.trim()
                .trim_start_matches("///")
                .trim_start_matches("//!")
                .trim_start_matches("//")
                .trim_start_matches("/**")
                .trim_start_matches("/*")
                .trim_end_matches("*/")
                .trim_start_matches('*')
                .trim_start_matches('#')
                .trim()
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

/// `&mut foo::Bar<T>` -> `Bar`, `*Server` -> `Server`.
pub fn simple_type_name(t: &str) -> String {
    let t = t
        .split('<')
        .next()
        .unwrap_or(t)
        .split('[')
        .next()
        .unwrap_or(t);
    let t = t
        .trim()
        .trim_start_matches('&')
        .trim_start_matches('*')
        .trim_start_matches("mut ")
        .trim_start_matches("dyn ")
        .trim();
    last_segment(t)
}

/// `a::b::C` / `a.b.C` -> `C`
pub fn last_segment(t: &str) -> String {
    t.rsplit(['.', ':']).next().unwrap_or(t).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_queries_compile() {
        for (lang, res) in check_queries() {
            assert!(res.is_ok(), "{lang:?}: {:?}", res.err());
        }
    }

    /// `(line, kind)` of each use of `name` in `source`.
    fn uses(lang: Lang, source: &str, name: &str) -> Vec<(u32, MemberUseKind)> {
        let tree = parse("x", lang, source.as_bytes()).unwrap();
        member_uses(&tree, lang, source.as_bytes(), Some(name))
            .unwrap()
            .into_iter()
            .map(|u| (u.line, u.kind))
            .collect()
    }

    use MemberUseKind::*;

    #[test]
    fn typescript_member_uses() {
        let src = "interface M { still: boolean; other: number }\n\
                   class C { still = 1; f() { this.still = 2; this.still += 1; this.still++; delete o.still; } }\n\
                   export const SHEETS = { still: true, nested: { still: 1 } } as const;\n\
                   function g() { const { still, b: { still: s } } = m; return { still }; }\n\
                   f(m[\"still\"], m?.still, m.still(), \"still\", `still`, \"stillness\", `${a}still`);\n\
                   function h() { let t: { still: boolean } = { \"still\": true }; }\n\
                   enum E { still, B = 2 }\n";
        assert_eq!(
            uses(Lang::TypeScript, src, "still"),
            [
                (1, Declaration),
                (2, Declaration),
                (2, Write),
                (2, Write),
                (2, Write),
                (2, Write),
                (3, Declaration),
                (3, Declaration),
                (4, Pattern),
                (4, Pattern),
                (4, Key),
                (5, Read),
                (5, Read),
                (5, Call),
                (5, Text),
                (5, Text),
                (6, Declaration),
                (6, Key),
                (7, Declaration),
            ]
        );
        // `other` is declared once and never used.
        assert_eq!(uses(Lang::TypeScript, src, "other"), [(1, Declaration)]);
    }

    #[test]
    fn typed_constant_literals_write_their_type_fields() {
        let src = "const A = { k: 1 } as const;\nconst B: T = { k: 1 };\n\
                   const C = { k: 1 } as T;\nconst D = { k: 1 } satisfies T;\n";
        assert_eq!(
            uses(Lang::TypeScript, src, "k"),
            [(1, Declaration), (2, Key), (3, Key), (4, Key)]
        );
    }

    #[test]
    fn javascript_fields_and_jsx_attributes() {
        let src = "class A { still = 1 }\nconst e = <X still={1} />;\n";
        assert_eq!(
            uses(Lang::JavaScript, src, "still"),
            [(1, Declaration), (2, Argument)]
        );
        assert_eq!(
            uses(Lang::Tsx, "const e = <X still={1} />;\n", "still"),
            [(1, Argument)]
        );
    }

    #[test]
    fn python_member_uses() {
        let src = "class C:\n    still: bool = True\n    def f(self):\n        self.still = 1\n\
                   \x20       self.still += 1\n        x = o.still\n        o.still()\n\
                   \x20       d = {\"still\": 1}\n        d[\"still\"] = 2\n        y = d['still']\n\
                   \x20       g(still=3)\n        z = \"still\"\n        del d[\"still\"]\n\
                   SHEETS = {\"still\": 1}\n";
        assert_eq!(
            uses(Lang::Python, src, "still"),
            [
                (2, Declaration),
                (4, Write),
                (5, Write),
                (6, Read),
                (7, Call),
                (8, Key),
                (9, Write),
                (10, Read),
                (11, Argument),
                (12, Text),
                (13, Write),
                (14, Declaration),
            ]
        );
    }

    #[test]
    fn rust_member_uses() {
        let src = "struct S { still: bool }\n\
                   fn f(s: &mut S) {\n    let a = s.still;\n    s.still = true;\n    s.still += 1;\n\
                   \x20   s.still();\n    let t = S { still: true };\n    let u = S { still };\n\
                   \x20   let S { still, .. } = s;\n    let S { still: q } = s;\n    let z = \"still\";\n}\n";
        assert_eq!(
            uses(Lang::Rust, src, "still"),
            [
                (1, Declaration),
                (3, Read),
                (4, Write),
                (5, Write),
                (6, Call),
                (7, Key),
                (8, Key),
                (9, Pattern),
                (10, Pattern),
                (11, Text),
            ]
        );
    }

    #[test]
    fn rust_member_uses_inside_macros() {
        // Macro arguments are tokens, not expressions: `.still` is an access after a `.`.
        let src = "fn f(s: &S) {\n    println!(\"{}\", s.still);\n    assert!(a.b.still > still);\n\
                   \x20   let v = json!({ \"k\": s.still() });\n    m!(still, ..still);\n\
                   \x20   vec![x.still::<Vec<_>>()];\n    m!(x.still::<HashMap<K, Vec<V>>>(), x.still::<T>);\n}\n";
        assert_eq!(
            uses(Lang::Rust, src, "still"),
            [
                (2, Read),
                (3, Read),
                (4, Call),
                (6, Call),
                (7, Call),
                (7, Read)
            ]
        );
    }

    #[test]
    fn typescript_constructor_parameter_properties_are_fields() {
        let src = "class E {\n  constructor(m: string, public code: number, readonly hint?: string,\n\
                   \x20   private readonly z = 1, readonly x: number, public y?: number) {}\n}\n\
                   function f(code: number) { return code; }\n";
        assert_eq!(uses(Lang::TypeScript, src, "code"), [(2, Declaration)]);
        assert_eq!(uses(Lang::TypeScript, src, "hint"), [(2, Declaration)]);
        assert_eq!(uses(Lang::TypeScript, src, "z"), [(3, Declaration)]);
        assert_eq!(uses(Lang::TypeScript, src, "x"), [(3, Declaration)]);
        assert_eq!(uses(Lang::TypeScript, src, "y"), [(3, Declaration)]);
        assert!(uses(Lang::TypeScript, src, "m").is_empty());
    }

    #[test]
    fn languages_without_a_member_query_have_no_uses() {
        let src = "package p\ntype S struct { Still bool }\nfunc f(s S) bool { return s.Still }\n";
        assert!(uses(Lang::Go, src, "Still").is_empty());
    }

    #[test]
    fn names_in_import_and_export_clauses_are_not_values() {
        let src = "import a, { b, c as d } from \"m\";\nimport * as e from \"m\";\n\
                   import f = require(\"m\");\nexport { g, h as i };\nexport { j } from \"m\";\n\
                   export default k;\nexport const l = m;\nexport default { n, o: p(q) };\n";
        let facts = extract("x.ts", Lang::TypeScript, src.as_bytes()).unwrap();
        let values = facts.refs.iter().filter(|r| r.kind == RefKind::Value);
        let values: Vec<_> = values.map(|r| r.name.as_str()).collect();
        assert_eq!(values, ["l", "m", "n", "p", "q"]);
    }

    /// The signatures of the definitions in `source`, in order.
    fn signatures(source: &str) -> Vec<String> {
        let facts = extract("x.ts", Lang::TypeScript, source.as_bytes()).unwrap();
        facts.defs.into_iter().map(|d| d.signature).collect()
    }

    #[test]
    fn a_js_signature_ends_where_the_body_starts() {
        for (source, signature) in [
            (
                "export function draw(opts: {\n  width: number;\n  height: number;\n}, label: string): string { return label; }",
                "function draw(opts: { width: number; height: number; }, label: string): string",
            ),
            // Destructured parameters with defaults and comments, a trailing comma.
            (
                "export async function* walk(\n  { a, b = {} }: { a: string },\n  // which one\n  \
                 n = 1, /* the last */ last = '{',\n): AsyncGenerator<{ id: string }> {\n  yield 1;\n}",
                "async function* walk({ a, b = {} }: { a: string }, n = 1, last = '{'): AsyncGenerator<{ id: string }>",
            ),
            (
                "const Card = ({\n  title,\n  onPick = () => {},\n}: {\n  title: string;\n}) => <T,>(x) => { f(); };",
                "Card = ({ title, onPick = () => {} }: { title: string; }) =>",
            ),
            ("const twice = x => x * 2;", "twice = x =>"),
            (
                "const tag = (/** @type {string} */ t, /* n */ n) => t;",
                "tag = (t, n) =>",
            ),
            (
                "const old = function (a = { b: 1 }) { return a; };",
                "old = function (a = { b: 1 })",
            ),
            (
                "function is(x: unknown): x is { a: string } {\n  return true;\n}",
                "function is(x: unknown): x is { a: string }",
            ),
            (
                "function over(a: {\n  b: string;\n}): void;",
                "function over(a: { b: string; }): void;",
            ),
        ] {
            assert_eq!(signatures(source), [signature], "{source}");
        }
        let class = "abstract class Box<T extends { a: string }> {\n  constructor(\n    \
                     private readonly at: { x: number },\n    public label = '',\n  ) {\n    super();\n  }\n\
                     \x20 static async open({ x }: { x: number }): Promise<Box> { return f(x); }\n\
                     \x20 abstract area(o: {\n    unit: string;\n  }): number;\n}\n\
                     interface I {\n  pick(o: {\n    a: 1;\n  }): void;\n}\n";
        assert_eq!(
            signatures(class),
            [
                "abstract class Box<T extends { a: string }>",
                "constructor(private readonly at: { x: number }, public label = '')",
                "static async open({ x }: { x: number }): Promise<Box>",
                "abstract area(o: { unit: string; }): number",
                "interface I",
                "pick(o: { a: 1; }): void",
            ]
        );
        let long = format!("function f({}) {{}}", "abc: string, ".repeat(30));
        let long = &signatures(&long)[0];
        assert!(long.len() < 210 && long.ends_with('…'), "{long}");
    }

    #[test]
    fn names_of_calls_in_a_chain_and_of_definitions_have_their_line() {
        let cases = [
            (
                "a.ts",
                "class Q {\n  @log(\"add\")\n  add() {}\n}\nq\n  // add\n  .add(1)\n  .add(2);\n",
                (3, 3),
                (5, [7, 8]),
            ),
            (
                "a.py",
                "# add\ndef add(): pass\n(q\n  .add(1)\n  # add\n  .add(2))\n",
                (2, 2),
                (3, [4, 6]),
            ),
            (
                "a.rs",
                "fn add() {}\nfn f() {\n    q\n        // add\n        .add(1)\n        .add(2);\n}\n",
                (1, 1),
                (3, [5, 6]),
            ),
            (
                "a.go",
                "package a\nfunc add() {}\nfunc f() {\n\tq.\n\t\tadd(1).\n\t\tadd(2)\n}\n",
                (2, 2),
                (4, [5, 6]),
            ),
            (
                "a.swift",
                "@objc\nfunc add() {}\nfunc f() {\n  q\n    // add\n    .add(1)\n    .add(2)\n}\n",
                (1, 2),
                (4, [6, 7]),
            ),
        ];
        for (file, src, def, calls) in cases {
            let lang = Lang::from_path(std::path::Path::new(file)).unwrap();
            let tree = parse(file, lang, src.as_bytes()).unwrap();
            let lines = |start: u32, what: Named| {
                let places = name_places(&tree, lang, src.as_bytes(), "add", start, what);
                let places = places.unwrap().into_iter();
                places.map(|p| p.line).collect::<Vec<_>>()
            };
            let of_call = |line: u32| {
                name_places(&tree, lang, src.as_bytes(), "add", line, Named::Call).unwrap()
            };
            let on = of_call(calls.0).into_iter().map(|p| p.qualifier.unwrap());
            let on: Vec<bool> = on.map(|q| q.contains('(')).collect();
            assert_eq!(
                on,
                [false, true],
                "{file}: the second is called on the first"
            );
            assert_eq!(lines(def.0, Named::Definition), [def.1], "{file}");
            assert_eq!(lines(calls.0, Named::Call), calls.1, "{file}");
            // Only what starts at that line.
            assert_eq!(lines(calls.1[1], Named::Call), [0; 0], "{file}");
        }
    }

    #[test]
    fn simple_names() {
        assert_eq!(simple_type_name("&mut foo::Bar<T>"), "Bar");
        assert_eq!(simple_type_name("*Server"), "Server");
        assert_eq!(simple_type_name("models.User"), "User");
    }
}
