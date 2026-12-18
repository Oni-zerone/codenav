//! Fields in the graph: a node for each declared member (see `members`), and `reads` and
//! `writes` edges from the code using one.
//!
//! The type of a value is not known. A use is linked to a field when its receiver names the
//! owner (`this.still`, `SHEETS.bar`), else when the code around it names a type declaring
//! a field with that name; a use with no such owner gets no edge.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use super::{Builder, FastMap, FastSet, MAX_AMBIGUOUS};
use crate::extract::{FileFacts, MemberUseKind, RefKind};
use crate::graph::{Confidence, EdgeKind, Node, SymKind};
use crate::lang::Lang;
use crate::members::{MemberDecl, MemberOwner, MemberRef, Qualifier, QualifierRoot};

/// What a field is declared directly in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Owner<'a> {
    /// A type, a constant, or the field it is nested in.
    Node(usize),
    /// A top-level constant without a node, in this file (node).
    Constant(usize, &'a str),
}

/// A field and, unless it is a constant's key, the type it is declared in (also through
/// the fields it is nested in).
#[derive(Debug, Clone, Copy)]
struct Field {
    node: usize,
    in_type: Option<usize>,
}

/// The fields of the repository, by what is needed to find the one a use refers to.
#[derive(Default)]
pub(super) struct Fields<'a> {
    by_name: FastMap<&'a str, Vec<Field>>,
    by_owner: FastMap<(Owner<'a>, &'a str), Vec<usize>>,
    /// What declares at least one field.
    owners: FastSet<Owner<'a>>,
    /// Name of a constant without a node -> files (nodes) with fields of one.
    constants: FastMap<&'a str, Vec<usize>>,
    /// type -> its supertypes
    supertypes: FastMap<usize, Vec<(usize, Confidence)>>,
    /// (file, scope) -> the types its code names, sorted
    types_in_scope: RefCell<TypesInScope>,
}

type TypesInScope = FastMap<(usize, usize), Rc<Vec<usize>>>;

/// Fields a use may refer to (none: no edge), and how sure that is.
type Targets = (Vec<usize>, Confidence);

const NO_TARGET: Targets = (Vec::new(), Confidence::Ambiguous);

impl<'a> Builder<'a> {
    /// Adds the field nodes. They come after every definition, so that the ids of the
    /// definitions do not depend on them, and stay out of `names`: no other reference
    /// resolves to a field.
    pub(super) fn add_fields(&mut self) {
        let facts = self.facts;
        for (fi, f) in facts.iter().enumerate() {
            let mut nodes: Vec<Field> = Vec::with_capacity(f.members.decls.len());
            for decl in &f.members.decls {
                let (owner, in_type) = match &decl.owner {
                    MemberOwner::Def(d) => {
                        let n = self.def_nodes[fi][*d];
                        let is_type = self.graph.nodes[n].kind.is_type();
                        (Owner::Node(n), is_type.then_some(n))
                    }
                    MemberOwner::Member(m) => (Owner::Node(nodes[*m].node), nodes[*m].in_type),
                    MemberOwner::Constant(name) => {
                        (Owner::Constant(self.file_nodes[fi], name), None)
                    }
                };
                let node = self.push_field(f, decl, owner);
                nodes.push(Field { node, in_type });
                self.fields.add(decl, owner, Field { node, in_type });
            }
        }
    }

    fn push_field(&mut self, f: &FileFacts, decl: &MemberDecl, owner: Owner) -> usize {
        let (parent, id) = match owner {
            Owner::Node(n) => (n, String::new()),
            // The constant is not in the graph: it stays in the id (see `qualified`).
            Owner::Constant(file, name) => (file, format!("{name}::{}", decl.name)),
        };
        self.push_node(
            Node {
                id,
                kind: SymKind::Field,
                name: decl.name.clone(),
                file: f.path.clone(),
                lang: Some(f.lang),
                line: decl.line,
                end_line: decl.end_line,
                signature: decl.signature.clone(),
                doc: None,
                parent: Some(parent),
                community: None,
            },
            f.lang,
        )
    }

    /// Adds the `reads` and `writes` edges. After `resolve_refs`: inherited fields are found
    /// through the `inherits` edges.
    pub(super) fn resolve_field_uses(&mut self) {
        self.fields.supertypes = self.supertypes();
        let facts = self.facts;
        for (fi, f) in facts.iter().enumerate() {
            self.mark_imported_files(fi, true);
            for u in &f.members.uses {
                // Most members are not fields of the repository: skip them first.
                if !self.fields.by_name.contains_key(u.name.as_str()) {
                    continue;
                }
                let Some(kind) = access_kind(u.kind, f.lang) else {
                    continue;
                };
                let Some(scope) = self.scope_of(fi, u.byte, RefKind::Value) else {
                    continue;
                };
                let (targets, conf) = self.fields_used(fi, scope, u);
                for t in targets {
                    self.add_edge(scope, t, kind, u.line, conf, Some(fi));
                }
            }
            self.mark_imported_files(fi, false);
        }
    }

    fn supertypes(&self) -> FastMap<usize, Vec<(usize, Confidence)>> {
        let mut supertypes: FastMap<usize, Vec<(usize, Confidence)>> = FastMap::default();
        for e in &self.graph.edges {
            if e.kind == EdgeKind::Inherits {
                supertypes
                    .entry(e.from)
                    .or_default()
                    .push((e.to, e.confidence));
            }
        }
        supertypes
    }

    fn fields_used(&self, fi: usize, scope: usize, u: &'a MemberRef) -> Targets {
        let known = u
            .qualifier
            .as_ref()
            .and_then(|q| self.fields_of_receiver(fi, scope, q, &u.name));
        known.unwrap_or_else(|| self.fields_of_named_types(fi, scope, u))
    }

    /// The fields `name` of what the qualifier names: the type around for `this`, or a type
    /// or constant by its name. `None` when that does not tell what the receiver is.
    fn fields_of_receiver(
        &self,
        fi: usize,
        scope: usize,
        q: &'a Qualifier,
        name: &'a str,
    ) -> Option<Targets> {
        let (owners, conf) = match &q.root {
            QualifierRoot::This => {
                let (t, conf) = self.type_around(scope)?;
                (vec![Owner::Node(t)], conf)
            }
            QualifierRoot::Name(n) if !q.local_root => self.owners_named(fi, scope, n),
            QualifierRoot::Name(_) | QualifierRoot::Other => return None,
        };
        let receivers: Vec<Owner> = owners
            .iter()
            .filter_map(|&o| self.nested(o, &q.path))
            .filter(|&o| self.may_declare(o))
            .collect();
        if receivers.is_empty() {
            return None;
        }
        let declaring: Vec<&Vec<usize>> = receivers
            .iter()
            .filter_map(|&o| self.fields.by_owner.get(&(o, name)))
            .collect();
        Some(match declaring.len() {
            0 => self.inherited(&receivers, name),
            1 => (declaring[0].clone(), conf),
            // Types or constants sharing the name, all as near.
            k if k <= MAX_AMBIGUOUS => (
                declaring.into_iter().flatten().copied().collect(),
                Confidence::Ambiguous,
            ),
            _ => NO_TARGET,
        })
    }

    /// The innermost type containing `scope` (or itself), where `this` is, and how sure it
    /// is that the method there belongs to it.
    fn type_around(&self, scope: usize) -> Option<(usize, Confidence)> {
        let mut conf = Confidence::Exact;
        let mut cur = scope;
        while !self.graph.nodes[cur].kind.is_type() {
            if let Some(&c) = self.owner_confidence.get(&cur) {
                conf = conf.min(c);
            }
            cur = self.graph.nodes[cur].parent?;
        }
        Some((cur, conf))
    }

    /// `owner`, or the field nested in it at `path`.
    fn nested(&self, owner: Owner<'a>, path: &'a [String]) -> Option<Owner<'a>> {
        path.iter().try_fold(owner, |o, name| {
            let fields = self.fields.by_owner.get(&(o, name))?;
            Some(Owner::Node(fields[0]))
        })
    }

    /// Whether the fields of `owner` are all there are. A constant or a field without any is
    /// a value of some type (`const machine: Machine = …`).
    fn may_declare(&self, owner: Owner<'a>) -> bool {
        let is_type = matches!(owner, Owner::Node(n) if self.graph.nodes[n].kind.is_type());
        is_type || self.fields.owners.contains(&owner)
    }

    /// The fields `name` of the nearest supertypes declaring one.
    fn inherited(&self, owners: &[Owner<'a>], name: &'a str) -> Targets {
        let mut seen: FastSet<usize> = FastSet::default();
        let mut level: Vec<(usize, Confidence)> = owners
            .iter()
            .filter_map(|&o| match o {
                Owner::Node(n) => Some((n, Confidence::Inferred)),
                Owner::Constant(..) => None,
            })
            .collect();
        while !level.is_empty() {
            let mut above = Vec::new();
            for &(t, conf) in &level {
                for &(up, c) in self.fields.supertypes.get(&t).into_iter().flatten() {
                    if seen.insert(up) {
                        above.push((up, conf.min(c)));
                    }
                }
            }
            let mut targets = NO_TARGET;
            for &(t, conf) in &above {
                if let Some(fields) = self.fields.by_owner.get(&(Owner::Node(t), name)) {
                    targets.0.extend(fields);
                    targets.1 = targets.1.max(conf);
                }
            }
            if !targets.0.is_empty() {
                return targets;
            }
            level = above;
        }
        NO_TARGET
    }

    /// The types and constants called `name` as seen from `scope`: the nearest ones.
    fn owners_named(&self, fi: usize, scope: usize, name: &'a str) -> (Vec<Owner<'a>>, Confidence) {
        let is_owner = |k: SymKind| k.is_type() || k == SymKind::Constant;
        let file = self.file_nodes[fi];
        let nodes = self
            .visible_defs(fi, scope, name, is_owner)
            .map(|n| (Owner::Node(n), self.tier_of(file, n)));
        let constants = self.fields.constants.get(name).into_iter().flatten();
        let constants = constants
            .filter(|&&f| self.sees_constant(fi, f, name))
            .map(|&f| (Owner::Constant(f, name), self.tier_of(file, f)));
        nearest(nodes.chain(constants).collect())
    }

    /// The definitions called `name` that code in `scope` can name directly.
    fn visible_defs(
        &self,
        fi: usize,
        scope: usize,
        name: &'a str,
        accept: impl Fn(SymKind) -> bool,
    ) -> impl Iterator<Item = usize> {
        let lang = self.facts[fi].lang;
        let is_js = lang.family_id() == Lang::JavaScript.family_id();
        let named = self.names.get(name).into_iter().flatten().copied();
        named.filter(move |&n| {
            accept(self.graph.nodes[n].kind)
                && self.lang_of_node[n].family_id() == lang.family_id()
                && (!is_js || self.js_visible(fi, scope, n, name, true))
        })
    }

    /// Whether file `fi` can name the constant `name` (one without a node) of the file
    /// `file`. Its facts do not tell if it is exported: in JS/TS the import does.
    fn sees_constant(&self, fi: usize, file: usize, name: &str) -> bool {
        let f = self.facts[fi];
        if self.lang_of_node[file].family_id() != f.lang.family_id() {
            return false;
        }
        f.lang.family_id() != Lang::JavaScript.family_id()
            || file == self.file_nodes[fi]
            || self.script_files.contains(&file)
            || (f.import_bindings.iter().any(|(bound, _)| bound == name)
                && (self.imports_file[file] || self.unresolved_imports[fi].contains(name)))
    }

    /// The fields called like the one used, of the types named by the code of `scope`: a
    /// guess, as any of its values may be the receiver.
    fn fields_of_named_types(&self, fi: usize, scope: usize, u: &'a MemberRef) -> Targets {
        let types = self.types_in_scope(fi, scope);
        let mut by_type: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for f in &self.fields.by_name[u.name.as_str()] {
            if let Some(t) = f.in_type.filter(|t| types.binary_search(t).is_ok()) {
                by_type.entry(t).or_default().push(f.node);
            }
        }
        let path = u.qualifier.as_ref().map_or(&[][..], |q| &q.path);
        let fields: Vec<usize> = by_type
            .into_iter()
            .flat_map(|(t, fields)| self.likeliest(t, fields, path))
            .collect();
        // Declarations of one owner (the variants of a union type) are the same field.
        let owners: FastSet<_> = fields.iter().map(|&f| self.graph.nodes[f].parent).collect();
        match owners.len() {
            0 => NO_TARGET,
            1 => (fields, Confidence::Inferred),
            k if k <= MAX_AMBIGUOUS => (fields, Confidence::Ambiguous),
            _ => NO_TARGET,
        }
    }

    /// Among same-named `fields` of the type `t`, some nested in other fields, those a use
    /// after `path` may refer to: `m.pose.still` is `still` in `pose`, `m.still` is not.
    fn likeliest(&self, t: usize, fields: Vec<usize>, path: &[String]) -> Vec<usize> {
        let nodes = &self.graph.nodes;
        let (direct, nested): (Vec<usize>, Vec<usize>) = fields
            .into_iter()
            .partition(|&f| nodes[f].parent == Some(t));
        if let Some(last) = path.last() {
            let in_last = |&f: &usize| nodes[f].parent.is_some_and(|p| &nodes[p].name == last);
            let nested: Vec<usize> = nested.into_iter().filter(in_last).collect();
            return if nested.is_empty() { direct } else { nested };
        }
        if direct.is_empty() { nested } else { direct }
    }

    /// The types the code of `scope` names (see `scope_names`), sorted.
    fn types_in_scope(&self, fi: usize, scope: usize) -> Rc<Vec<usize>> {
        if let Some(types) = self.fields.types_in_scope.borrow().get(&(fi, scope)) {
            return Rc::clone(types);
        }
        let file = self.file_nodes[fi];
        let mut types = Vec::new();
        for name in self.scope_names(fi, scope) {
            if name == "Self" {
                types.extend(self.type_around(scope).map(|(t, _)| t));
                continue;
            }
            let named = self
                .visible_defs(fi, scope, name, SymKind::is_type)
                .map(|n| (n, self.tier_of(file, n)));
            types.extend(nearest(named.collect()).0);
        }
        types.sort_unstable();
        types.dedup();
        let types = Rc::new(types);
        self.fields
            .types_in_scope
            .borrow_mut()
            .insert((fi, scope), Rc::clone(&types));
        types
    }
}

impl<'a> Fields<'a> {
    fn add(&mut self, decl: &'a MemberDecl, owner: Owner<'a>, field: Field) {
        self.by_name.entry(&decl.name).or_default().push(field);
        self.by_owner
            .entry((owner, &decl.name))
            .or_default()
            .push(field.node);
        if self.owners.insert(owner)
            && let Owner::Constant(file, name) = owner
        {
            self.constants.entry(name).or_default().push(file);
        }
    }
}

/// The edge for a use of a field, if it can be one: Rust has no `x.field()`.
fn access_kind(kind: MemberUseKind, lang: Lang) -> Option<EdgeKind> {
    match kind {
        MemberUseKind::Call if lang == Lang::Rust => None,
        MemberUseKind::Read | MemberUseKind::Pattern | MemberUseKind::Call => Some(EdgeKind::Reads),
        MemberUseKind::Write | MemberUseKind::Key | MemberUseKind::Argument => {
            Some(EdgeKind::Writes)
        }
        MemberUseKind::Declaration | MemberUseKind::Text => None,
    }
}

/// Those of `found` in the nearest tier (see `tier_of`): exact in the same file or an
/// imported one, else inferred, and only if unique when it is nowhere near.
fn nearest<T: Copy>(found: Vec<(T, u8)>) -> (Vec<T>, Confidence) {
    let tier = found.iter().map(|&(_, tier)| tier).min().unwrap_or(4);
    let hits: Vec<T> = found
        .iter()
        .filter(|&&(_, t)| t == tier)
        .map(|&(x, _)| x)
        .collect();
    match tier {
        0 | 1 => (hits, Confidence::Exact),
        4 if hits.len() > 1 => (Vec::new(), Confidence::Inferred),
        _ => (hits, Confidence::Inferred),
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::{Edge, EdgeKind, Graph, SymKind};
    use crate::indexer::index;
    use crate::indexer::tests::TempRepo;

    fn graph(name: &str, files: &[(&str, &str)]) -> Graph {
        index(&TempRepo::new(name, files).0).unwrap().0
    }

    fn shown(g: &Graph, e: &Edge) -> String {
        let (from, to) = (&g.nodes[e.from].id, &g.nodes[e.to].id);
        let (kind, conf) = (e.kind.as_str(), e.confidence.as_str());
        format!("{from} {kind} {to} {conf}")
    }

    /// `from reads to confidence` of each access to a field, sorted.
    fn accesses(g: &Graph) -> Vec<String> {
        let is_access = |e: &&Edge| matches!(e.kind, EdgeKind::Reads | EdgeKind::Writes);
        let accesses = g.edges.iter().filter(is_access);
        let mut v: Vec<String> = accesses.map(|e| shown(g, e)).collect();
        v.sort();
        v
    }

    /// The ids of the fields, in source order.
    fn field_ids(g: &Graph) -> Vec<&str> {
        let fields = g.nodes.iter().filter(|n| n.kind == SymKind::Field);
        fields.map(|n| n.id.as_str()).collect()
    }

    #[test]
    fn every_declaration_is_a_node_under_its_owner() {
        let g = graph(
            "field-nodes",
            &[
                (
                    "a.ts",
                    "export class Err {\n  at = 1;\n  constructor(public code: number) {}\n}\n\
                     export const S = { a: { b: 1 } };\nlet V = { c: { d: 1 } };\n",
                ),
                ("b.py", "SHEETS = {\"a\": {\"b\": 1}}\n"),
                ("c.rs", "pub struct P {\n    pub still: bool,\n}\n"),
            ],
        );
        assert_eq!(
            field_ids(&g),
            [
                "a.ts::Err::at",
                "a.ts::Err::code",
                "a.ts::S::a",
                "a.ts::S::a::b",
                "a.ts::V::c",
                "a.ts::V::c::d",
                "b.py::SHEETS::a",
                "b.py::SHEETS::a::b",
                "c.rs::P::still"
            ]
        );
        let parent = |id: &str| {
            let n = g.by_id[id];
            let into = &g.in_edges[n];
            assert_eq!(into.len(), 1, "{id}");
            assert_eq!(g.edges[into[0]].kind, EdgeKind::Contains);
            assert_eq!(g.nodes[n].parent, Some(g.edges[into[0]].from));
            g.nodes[g.edges[into[0]].from].id.as_str()
        };
        assert_eq!(parent("a.ts::Err::code"), "a.ts::Err");
        assert_eq!(parent("a.ts::S::a"), "a.ts::S");
        assert_eq!(parent("a.ts::S::a::b"), "a.ts::S::a");
        // Constants without a node: the file holds their keys.
        assert_eq!(parent("a.ts::V::c"), "a.ts");
        assert_eq!(parent("b.py::SHEETS::a"), "b.py");
        assert_eq!(parent("b.py::SHEETS::a::b"), "b.py::SHEETS::a");
        let still = &g.nodes[g.by_id["c.rs::P::still"]];
        assert_eq!((still.line, still.end_line), (2, 2));
        assert_eq!(still.signature, "pub still: bool");
    }

    #[test]
    fn a_field_never_takes_the_id_of_a_symbol() {
        // The field comes first in the file: the method keeps its id all the same.
        let g = graph(
            "field-homonyms",
            &[(
                "q.py",
                "class Q:\n    size = 1\n\n    def size(self):\n        return 2\n",
            )],
        );
        assert_eq!(g.nodes[g.by_id["q.py::Q::size"]].kind, SymKind::Method);
        assert_eq!(field_ids(&g), ["q.py::Q::size#2"]);
    }

    #[test]
    fn this_reads_the_field_of_the_type_around() {
        let g = graph(
            "field-this",
            &[
                (
                    "a.ts",
                    "class Base { name = \"\"; }\n\
                     class M extends Base {\n  still = true;\n  pose = { arm: 1 };\n\
                     \x20 stop() { const go = () => { this.still = false; }; return go; }\n\
                     \x20 show() { return this.name + this.pose.arm + this.gone; }\n}\n\
                     class Other { gone = 1; make() { return new M(); } }\n",
                ),
                (
                    "b.py",
                    "class C:\n    still = True\n\n    def f(self):\n        self.other = self.still\n\n\
                     class D:\n    other = 1\n",
                ),
                (
                    "c.rs",
                    "pub struct P { still: bool }\nimpl P {\n    fn new() -> Self { Self { still: true } }\n    \
                     fn f(&self) -> bool { self.still }\n}\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "a.ts::M::show reads a.ts::Base::name inferred",
                "a.ts::M::show reads a.ts::M::pose exact",
                "a.ts::M::stop::go writes a.ts::M::still exact",
                "b.py::C::f reads b.py::C::still exact",
                "c.rs::P::f reads c.rs::P::still exact",
                "c.rs::P::new writes c.rs::P::still inferred",
            ]
        );
    }

    #[test]
    fn a_qualifier_names_the_owner() {
        let types = "export enum Color { Red }\nexport const SHEETS = { bench: 1, deep: { x: 1 } };\n\
                     export let LIVE = { on: 1 };\n";
        let g = graph(
            "field-owner",
            &[
                ("lib/types.ts", types),
                ("lib/barrel.ts", "export { SHEETS } from \"./types\";\n"),
                (
                    "use.ts",
                    "import { Color, SHEETS, LIVE } from \"./lib/types\";\n\
                     export const f = () => [Color.Red, SHEETS[\"bench\"], SHEETS.deep.x, LIVE.on, SHEETS.map];\n",
                ),
                (
                    "through.ts",
                    "import { SHEETS } from \"./lib/barrel\";\nexport const g = () => SHEETS.bench;\n",
                ),
                // Not imported: another `SHEETS`.
                ("lib/global.ts", "export const h = () => SHEETS.bench;\n"),
                ("conf.py", "SHEETS = {\"bench\": 1}\n"),
                (
                    "near.py",
                    "from conf import SHEETS\n\ndef f():\n    return SHEETS[\"bench\"]\n",
                ),
                (
                    "far/away.py",
                    "from lost import SHEETS\n\ndef f():\n    return SHEETS[\"bench\"]\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "far/away.py::f reads conf.py::SHEETS::bench inferred",
                "near.py::f reads conf.py::SHEETS::bench exact",
                "through.ts::g reads lib/types.ts::SHEETS::bench exact",
                "use.ts::f reads lib/types.ts::Color::Red exact",
                "use.ts::f reads lib/types.ts::LIVE::on exact",
                "use.ts::f reads lib/types.ts::SHEETS::bench exact",
                "use.ts::f reads lib/types.ts::SHEETS::deep exact",
                "use.ts::f reads lib/types.ts::SHEETS::deep::x exact",
            ]
        );
    }

    #[test]
    fn a_local_name_is_not_the_constant() {
        let g = graph(
            "field-shadow",
            &[
                (
                    "a.ts",
                    "const SHEETS = { bench: 1 };\nlet LIVE = { on: 1 };\n\
                     export function f(SHEETS: any) { const LIVE = other(); return SHEETS.bench + LIVE.on; }\n",
                ),
                (
                    "b.py",
                    "settings = {\"debug\": 1}\n\ndef f(settings):\n    return settings[\"debug\"]\n\n\
                     def g():\n    return settings[\"debug\"]\n",
                ),
            ],
        );
        assert_eq!(accesses(&g), ["b.py::g reads b.py::settings::debug exact"]);
    }

    #[test]
    fn an_unknown_receiver_needs_its_type_named_around() {
        let g = graph(
            "field-evidence",
            &[
                (
                    "t.ts",
                    "export interface A { still: boolean; a: number; pose: { still: number } }\n\
                     export interface B { still: boolean }\nexport interface C { still: boolean }\n\
                     export interface D { still: boolean }\n\
                     export type U = { tag: \"x\"; still: 1 } | { tag: \"y\" };\n",
                ),
                (
                    "u.ts",
                    "import { A, B, C, D, U } from \"./t\";\n\
                     export function one(x: A) { const { a } = x; return x.still; }\n\
                     export function nested(x: A) { return x.pose.still; }\n\
                     export function two(x: A, y: B) { return x.still; }\n\
                     export function four(x: A, y: B, z: C, w: D) { return x.still; }\n\
                     export function none(x: any) { return x.still; }\n\
                     export function made(): B { return { still: true }; }\n\
                     export function union(x: U) { x.tag(); return x.tag; }\n\
                     export const TYPED: B = { still: false };\n",
                ),
                // A nearer type with the same name, without the field.
                (
                    "v.ts",
                    "interface A { b: number }\nexport function own(x: A) { return x.still; }\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "u.ts::TYPED writes t.ts::B::still inferred",
                "u.ts::made writes t.ts::B::still inferred",
                "u.ts::nested reads t.ts::A::pose inferred",
                "u.ts::nested reads t.ts::A::pose::still inferred",
                "u.ts::one reads t.ts::A::a inferred",
                "u.ts::one reads t.ts::A::still inferred",
                "u.ts::two reads t.ts::A::still ambiguous",
                "u.ts::two reads t.ts::B::still ambiguous",
                "u.ts::union reads t.ts::U::tag inferred",
                "u.ts::union reads t.ts::U::tag#2 inferred",
            ]
        );
    }

    #[test]
    fn python_and_rust_values_of_a_named_type() {
        let g = graph(
            "field-values",
            &[
                (
                    "m.py",
                    "class Config:\n    still: bool = False\n\n\
                     def make():\n    return Config(still=True)\n\n\
                     def read(c: Config):\n    c.still = c.still + 1\n",
                ),
                (
                    "lib.rs",
                    "pub struct Pose { pub still: bool, pub kind: u8 }\n\
                     fn make() -> Pose { Pose { still: true, kind: 1 } }\n\
                     fn read(p: &Pose) -> bool { let Pose { still, .. } = p; println!(\"{}\", p.kind); *still }\n\
                     fn call(p: &Pose) { p.kind(); }\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "lib.rs::make writes lib.rs::Pose::kind inferred",
                "lib.rs::make writes lib.rs::Pose::still inferred",
                "lib.rs::read reads lib.rs::Pose::kind inferred",
                "lib.rs::read reads lib.rs::Pose::still inferred",
                "m.py::make writes m.py::Config::still inferred",
                "m.py::read reads m.py::Config::still inferred",
                "m.py::read writes m.py::Config::still inferred",
            ]
        );
    }

    #[test]
    fn a_field_is_never_where_an_edge_starts() {
        let g = graph(
            "field-origin",
            &[(
                "a.ts",
                "function f() { return 1; }\nconst K = { k: 1 };\n\
                 class C {\n  x = () => f();\n  y = K.k;\n}\nconst T = { run: () => f() };\n",
            )],
        );
        let mut edges: Vec<String> = g
            .edges
            .iter()
            .filter(|e| e.kind != EdgeKind::Contains)
            .map(|e| shown(&g, e))
            .collect();
        edges.sort();
        assert_eq!(
            edges,
            [
                "a.ts::C calls a.ts::f exact",
                "a.ts::C reads a.ts::K::k exact",
                "a.ts::C references a.ts::K exact",
                "a.ts::T calls a.ts::f exact",
            ]
        );
    }

    #[test]
    fn repeated_accesses_are_one_edge_with_every_line() {
        let g = graph(
            "field-lines",
            &[(
                "a.ts",
                "const K = { k: 1 };\nfunction f() {\n  K.k;\n  K.k; K.k;\n  K.k = 2;\n}\n",
            )],
        );
        let of = |kind| g.edges.iter().find(|e| e.kind == kind).unwrap();
        let (reads, writes) = (of(EdgeKind::Reads), of(EdgeKind::Writes));
        assert_eq!((reads.count, &reads.lines), (3, &vec![3, 4]));
        assert_eq!((writes.count, &writes.lines), (1, &vec![5]));
    }
}
