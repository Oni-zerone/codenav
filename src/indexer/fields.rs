//! Fields in the graph: a node for each declared member (see `members`), and `reads` and
//! `writes` edges from the code using one.
//!
//! The type of a value is not known. A use is linked to a field when its receiver names the
//! owner (`this.still`, `SHEETS.bar`), else when the code around it names a type declaring
//! a field with that name; a use with no such owner gets no edge.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use super::{Builder, FastMap, FastSet, MAX_AMBIGUOUS, Naming};
use crate::extract::{FileFacts, MemberCall, MemberUseKind, RefKind};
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

/// A member used on a receiver, and what tells which of the owner's fields it can be.
#[derive(Debug, Clone, Copy)]
struct Access<'a> {
    name: &'a str,
    /// The receiver is the type itself (`Color.Red`, `this` in a static method), not one of
    /// its instances.
    on_type: bool,
    /// `x["name"]`, not `x.name`.
    subscript: bool,
}

/// The fields of the repository, by what is needed to find the one a use refers to.
#[derive(Default)]
pub(super) struct Fields<'a> {
    by_name: FastMap<&'a str, Vec<Field>>,
    by_owner: FastMap<(Owner<'a>, &'a str), Vec<usize>>,
    /// Those their type has and its instances do not (see `MemberDecl::is_static`).
    statics: FastSet<usize>,
    /// What declares at least one field.
    owners: FastSet<Owner<'a>>,
    /// Name of a constant without a node -> files (nodes) with fields of one.
    constants: FastMap<&'a str, Vec<usize>>,
    /// type -> its supertypes
    supertypes: FastMap<usize, Vec<(usize, Confidence)>>,
    /// (file, scope, which) -> the types its code names, sorted
    types_in_scope: RefCell<TypesInScope>,
}

type TypesInScope = FastMap<(usize, usize, Naming), Rc<Vec<usize>>>;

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

    /// Reads the `inherits` edges, through which inherited fields and methods are found.
    /// After `resolve_refs`, which adds them.
    pub(super) fn find_supertypes(&mut self) {
        self.fields.supertypes = self.supertypes();
    }

    /// Adds the `reads` and `writes` edges. After `find_supertypes`.
    pub(super) fn resolve_field_uses(&mut self) {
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
            for call in &f.member_calls {
                let Some(scope) = self.scope_of(fi, call.byte, RefKind::Call) else {
                    continue;
                };
                let (methods, conf) = self.methods_called(fi, scope, call);
                for m in methods {
                    self.add_edge(scope, m, EdgeKind::Calls, call.line, conf, Some(fi));
                }
            }
            self.mark_imported_files(fi, false);
        }
    }

    /// The methods a destructured member can be: those of the types of its value, else of
    /// what they inherit from. Fields have their `reads` edges.
    fn methods_called(&self, fi: usize, scope: usize, call: &MemberCall) -> Targets {
        let named = call.types.iter();
        let mut types: Vec<usize> = named
            .flat_map(|name| self.types_called(fi, scope, name))
            .collect();
        types.sort_unstable();
        types.dedup();
        let of_type = |t: usize| -> Vec<usize> {
            let called = self.names.get(&call.member).into_iter().flatten().copied();
            called
                .filter(|&n| {
                    let node = &self.graph.nodes[n];
                    node.kind == SymKind::Method && node.parent == Some(t)
                })
                .collect()
        };
        let methods: Vec<usize> = types.iter().flat_map(|&t| of_type(t)).collect();
        if methods.is_empty() {
            self.inherited(&types, of_type)
        } else {
            self.guessed(methods)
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
            .and_then(|q| self.fields_of_receiver(fi, scope, q, u));
        known.unwrap_or_else(|| self.fields_of_named_types(fi, scope, u))
    }

    /// The fields used by `u` of what its qualifier names: the type around for `this`, or a
    /// type or constant by its name. `None` when that does not tell what the receiver is.
    fn fields_of_receiver(
        &self,
        fi: usize,
        scope: usize,
        q: &'a Qualifier,
        u: &'a MemberRef,
    ) -> Option<Targets> {
        let (owners, conf) = match &q.root {
            QualifierRoot::This | QualifierRoot::StaticThis => {
                let (t, conf) = self.type_around(scope)?;
                (vec![Owner::Node(t)], conf)
            }
            QualifierRoot::Name(n) if !q.local_root => self.owners_named(fi, scope, n),
            QualifierRoot::Name(_) | QualifierRoot::Other => return None,
        };
        let access = Access {
            name: &u.name,
            on_type: q.root != QualifierRoot::This,
            subscript: u.subscript,
        };
        let receivers: Vec<Owner> = owners
            .iter()
            .filter_map(|&o| self.nested(o, &q.path, access.on_type))
            .filter(|&o| self.may_declare(o))
            .collect();
        if receivers.is_empty() {
            return None;
        }
        let declaring: Vec<Vec<usize>> = receivers
            .iter()
            .map(|&o| self.declared(o, access))
            .filter(|fields| !fields.is_empty())
            .collect();
        Some(match declaring.len() {
            0 => {
                let types = receivers.iter().filter_map(|&o| match o {
                    Owner::Node(n) => Some(n),
                    Owner::Constant(..) => None,
                });
                self.inherited(&types.collect::<Vec<_>>(), |t| {
                    self.declared(Owner::Node(t), access)
                })
            }
            1 => (declaring[0].clone(), conf),
            // Types or constants sharing the name, all as near.
            k if k <= MAX_AMBIGUOUS => (
                declaring.into_iter().flatten().collect(),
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
    fn nested(&self, owner: Owner<'a>, path: &'a [String], on_type: bool) -> Option<Owner<'a>> {
        path.iter().try_fold(owner, |o, name| {
            let access = Access {
                name,
                on_type,
                // Not told by the path: in Python only the keys of a dict have others.
                subscript: true,
            };
            self.declared(o, access).first().map(|&f| Owner::Node(f))
        })
    }

    fn is_type(&self, owner: Owner<'a>) -> bool {
        matches!(owner, Owner::Node(n) if self.graph.nodes[n].kind.is_type())
    }

    /// Whether the fields of `owner` are all there are. A constant or a field without any is
    /// a value of some type (`const machine: Machine = …`).
    fn may_declare(&self, owner: Owner<'a>) -> bool {
        self.is_type(owner) || self.fields.owners.contains(&owner)
    }

    /// The fields declared directly in `owner` that `access` refers to. In JS/TS a type has
    /// its static members and an instance the others (a name used as a value is never an
    /// interface or type alias: those have no static members). In Python attributes are
    /// shared, but they are not keys: `SHEETS.items` is not `SHEETS["items"]`.
    fn declared(&self, owner: Owner<'a>, access: Access<'a>) -> Vec<usize> {
        let in_type = self.is_type(owner);
        let fields = self.fields.by_owner.get(&(owner, access.name));
        let reached = |&f: &usize| match self.lang_of_node[f] {
            Lang::Python => access.subscript != in_type,
            _ => !in_type || self.fields.statics.contains(&f) == access.on_type,
        };
        fields
            .into_iter()
            .flatten()
            .copied()
            .filter(reached)
            .collect()
    }

    /// The members `declared` finds in the nearest supertypes of `types` with one.
    fn inherited(&self, types: &[usize], declared: impl Fn(usize) -> Vec<usize>) -> Targets {
        let mut seen: FastSet<usize> = FastSet::default();
        let mut level: Vec<(usize, Confidence)> =
            types.iter().map(|&t| (t, Confidence::Inferred)).collect();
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
                let members = declared(t);
                if !members.is_empty() {
                    targets.0.extend(members);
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

    /// The method `name` of `self` in the code of `scope`: that of the class around, else of
    /// the nearest it inherits from. None when the name is that of an attribute there.
    pub(super) fn python_method_of_self(&self, scope: usize, name: &'a str) -> Targets {
        let Some((class, conf)) = self.type_around(scope) else {
            return NO_TARGET;
        };
        let methods = |class: usize| self.python_attribute_of(class, name);
        let (found, known) = self.methods_of(&[class], name, true, methods);
        (found, conf.min(known))
    }

    /// The method `name` of `this` in the code of `scope`, or of its class in a static
    /// member: as `python_method_of_self`.
    pub(super) fn js_method_of_this(
        &self,
        scope: usize,
        name: &'a str,
        is_static: bool,
    ) -> Targets {
        let Some((class, conf)) = self.type_around(scope) else {
            return NO_TARGET;
        };
        let (found, known) = self.js_method(&[class], name, is_static);
        (found, conf.min(known))
    }

    /// The method `name` of a value of one of the `types`, or of one of those themselves.
    pub(super) fn js_method(&self, types: &[usize], name: &'a str, is_static: bool) -> Targets {
        let methods = |t: usize| self.js_methods_in(t, name, is_static);
        self.methods_of(types, name, is_static, methods)
    }

    /// The `methods` that the `types` have, else those of the nearest they inherit from.
    /// None when the name is that of a field there.
    fn methods_of(
        &self,
        types: &[usize],
        name: &'a str,
        on_type: bool,
        methods: impl Fn(usize) -> Vec<usize>,
    ) -> Targets {
        let access = Access {
            name,
            on_type,
            subscript: false,
        };
        let declared = |t: usize| {
            let fields = self.declared(Owner::Node(t), access).into_iter();
            fields.chain(methods(t)).collect()
        };
        let own: Vec<usize> = types
            .iter()
            .flat_map(|&t| -> Vec<usize> { declared(t) })
            .collect();
        let (found, conf) = match own.is_empty() {
            true => self.inherited(types, declared),
            false => (own, Confidence::Exact),
        };
        let is_method = |&n: &usize| self.graph.nodes[n].kind == SymKind::Method;
        if found.iter().all(is_method) {
            (found, conf)
        } else {
            NO_TARGET
        }
    }

    /// The types and constants called `name` as seen from `scope`: the nearest ones.
    fn owners_named(&self, fi: usize, scope: usize, name: &'a str) -> (Vec<Owner<'a>>, Confidence) {
        let is_owner = |k: SymKind| k.is_type() || k == SymKind::Constant;
        let nodes = self
            .visible_defs(fi, scope, name, is_owner)
            .into_iter()
            .map(|n| (Owner::Node(n), self.def_distance(fi, name, n)));
        let mut called = vec![name];
        if let Some(origins) = self.renamed(fi, name) {
            called.extend(origins.names(name).filter(|&n| n != name));
        }
        // By the name each has in its file.
        let constants = called.into_iter().flat_map(|called| {
            let known = self.fields.constants.get_key_value(called);
            known.into_iter().flat_map(|(&own, files)| {
                let seen = files
                    .iter()
                    .filter(|&&f| self.sees_constant(fi, f, name, own));
                seen.map(move |&f| (Owner::Constant(f, own), self.distance(fi, name, f, own)))
            })
        });
        nearest(nodes.chain(constants).collect())
    }

    /// `distance` of the definition at `node`.
    fn def_distance(&self, fi: usize, name: &str, node: usize) -> Distance {
        self.distance(fi, name, node, &self.graph.nodes[node].name)
    }

    /// How near to file `fi`, which uses `name`, what it means at `node` (or in that file)
    /// is, called `own` there: its `tier_of`, but in the same file or in one that `fi`
    /// imports it is only `Near` if the name may be that of something else: an import from
    /// another source, a variable of the file.
    fn distance(&self, fi: usize, name: &str, node: usize, own: &str) -> Distance {
        let file = self.node_file[node];
        let is_sure = !self.facts[fi].unsure_names.contains(name) && self.is_its_name(name, node);
        let is_imported = || {
            self.imports_name_from(fi, name, file) || self.imports_alias_from(fi, name, file, own)
        };
        match self.tier_of(self.file_nodes[fi], node) {
            0 if is_sure => Distance::SameFile,
            1 if is_sure && is_imported() => Distance::Imported,
            4 => Distance::Far,
            tier => Distance::Near(tier),
        }
    }

    /// Whether `name` at the top level of its file surely means the definition `node`. Not
    /// if it is a Python one inside a class or function (code that can name it has it as a
    /// local name) or the file also imports the name. In JS/TS `js_visible` already told.
    fn is_its_name(&self, name: &str, node: usize) -> bool {
        let parent = self.graph.nodes[node].parent;
        let file = self.file_nodes.binary_search(&self.node_file[node]);
        self.lang_of_node[node] != Lang::Python
            || (parent.is_none_or(|p| self.graph.nodes[p].kind == SymKind::File)
                && file.is_ok_and(|fi| !self.facts[fi].unsure_names.contains(name)))
    }

    /// The definitions that code in `scope` can name directly as `name`.
    fn visible_defs(
        &self,
        fi: usize,
        scope: usize,
        name: &str,
        accept: impl Fn(SymKind) -> bool,
    ) -> Vec<usize> {
        let lang = self.facts[fi].lang;
        let is_js = lang.family_id() == Lang::JavaScript.family_id();
        let named = self.defs_named(fi, name);
        let visible = named.iter().copied().filter(|&n| {
            accept(self.graph.nodes[n].kind)
                && self.lang_of_node[n].family_id() == lang.family_id()
                && (!is_js || self.js_visible(fi, scope, n, name, true))
        });
        visible.collect()
    }

    /// Whether file `fi` means by `name` the constant (one without a node) that the file
    /// `file` calls `own`. Its facts do not tell if it is exported: in JS/TS the import does.
    fn sees_constant(&self, fi: usize, file: usize, name: &str, own: &str) -> bool {
        let f = self.facts[fi];
        if self.lang_of_node[file].family_id() != f.lang.family_id() {
            return false;
        }
        let in_reach = f.lang.family_id() != Lang::JavaScript.family_id()
            || file == self.file_nodes[fi]
            || self.script_files.contains(&file);
        (in_reach && own == name)
            || self.origins[fi]
                .get(name)
                .is_some_and(|o| o.may_be(file, own, name))
    }

    /// The fields called like the one used, of the types named by the code of `scope`: a
    /// guess, as any of its values may be the receiver. When they are too many, those of the
    /// types only an `instanceof` names are left out.
    fn fields_of_named_types(&self, fi: usize, scope: usize, u: &'a MemberRef) -> Targets {
        let fields = |naming| self.fields_of(&self.types_in_scope(fi, scope, naming), u);
        let all = fields(Naming::Any);
        if all.is_empty() {
            return NO_TARGET;
        }
        let targets = self.guessed(all);
        if targets.0.is_empty() && self.facts[fi].tests_classes() {
            return self.guessed(fields(Naming::NotTested));
        }
        targets
    }

    /// The fields called like the one used, of the `types` (sorted).
    fn fields_of(&self, types: &[usize], u: &'a MemberRef) -> Vec<usize> {
        let mut by_type: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for f in &self.fields.by_name[u.name.as_str()] {
            if let Some(t) = f.in_type.filter(|t| types.binary_search(t).is_ok()) {
                by_type.entry(t).or_default().push(f.node);
            }
        }
        let path = u.qualifier.as_ref().map_or(&[][..], |q| &q.path);
        let fields = by_type
            .into_iter()
            .flat_map(|(t, fields)| self.likeliest(t, fields, path));
        fields.collect()
    }

    /// `members`, one of which is meant: none if they have too many owners.
    fn guessed(&self, members: Vec<usize>) -> Targets {
        // Declarations of one owner (the variants of a union type) are the same member.
        let nodes = &self.graph.nodes;
        let owners: FastSet<_> = members.iter().map(|&m| nodes[m].parent).collect();
        match owners.len() {
            0 => NO_TARGET,
            1 => (members, Confidence::Inferred),
            k if k <= MAX_AMBIGUOUS => (members, Confidence::Ambiguous),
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

    /// The types `name` can be in `scope`: the nearest ones.
    pub(super) fn types_called(&self, fi: usize, scope: usize, name: &str) -> Vec<usize> {
        let named = self
            .visible_defs(fi, scope, name, SymKind::is_type)
            .into_iter()
            .map(|n| (n, self.def_distance(fi, name, n)));
        nearest(named.collect()).0
    }

    /// The types the code of `scope` names (see `scope_names`), sorted.
    fn types_in_scope(&self, fi: usize, scope: usize, naming: Naming) -> Rc<Vec<usize>> {
        let key = (fi, scope, naming);
        if let Some(types) = self.fields.types_in_scope.borrow().get(&key) {
            return Rc::clone(types);
        }
        let mut types = Vec::new();
        for name in self.scope_names(fi, scope, naming) {
            if name == "Self" {
                types.extend(self.type_around(scope).map(|(t, _)| t));
                continue;
            }
            types.extend(self.types_called(fi, scope, name));
        }
        types.sort_unstable();
        types.dedup();
        let types = Rc::new(types);
        self.fields
            .types_in_scope
            .borrow_mut()
            .insert(key, Rc::clone(&types));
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
        if decl.is_static {
            self.statics.insert(field.node);
        }
        if self.owners.insert(owner)
            && let Owner::Constant(file, name) = owner
        {
            self.constants.entry(name).or_default().push(file);
        }
    }
}

/// The edge for a use of a field, if it can be one: Rust has no `x.field()`.
pub(crate) fn access_kind(kind: MemberUseKind, lang: Lang) -> Option<EdgeKind> {
    match kind {
        MemberUseKind::Call if lang == Lang::Rust => None,
        MemberUseKind::Read | MemberUseKind::Pattern | MemberUseKind::Call => Some(EdgeKind::Reads),
        MemberUseKind::Write | MemberUseKind::Key | MemberUseKind::Argument => {
            Some(EdgeKind::Writes)
        }
        MemberUseKind::Declaration | MemberUseKind::Text => None,
    }
}

/// How near a definition is to the file using its name, nearest first (see
/// `Builder::distance`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Distance {
    /// In the same file, for sure what the name means.
    SameFile,
    /// In the file the name is imported from.
    Imported,
    /// In the same file or an imported one, but perhaps not what the name means, in the
    /// same directory or the same crate: its `tier_of`.
    Near(u8),
    Far,
}

/// The nearest of `found`: exact when the name is sure to be theirs, else inferred, and
/// only if unique when it is nowhere near.
fn nearest<T: Copy>(found: Vec<(T, Distance)>) -> (Vec<T>, Confidence) {
    let min = found.iter().map(|&(_, distance)| distance).min();
    let min = min.unwrap_or(Distance::Far);
    let hits: Vec<T> = found
        .iter()
        .filter(|&&(_, distance)| distance == min)
        .map(|&(x, _)| x)
        .collect();
    match min {
        Distance::SameFile | Distance::Imported => (hits, Confidence::Exact),
        Distance::Far if hits.len() > 1 => (Vec::new(), Confidence::Inferred),
        Distance::Near(_) | Distance::Far => (hits, Confidence::Inferred),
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
                "through.ts::g reads lib/types.ts::SHEETS::bench inferred",
                "use.ts::f reads lib/types.ts::Color::Red exact",
                "use.ts::f reads lib/types.ts::LIVE::on exact",
                "use.ts::f reads lib/types.ts::SHEETS::bench exact",
                "use.ts::f reads lib/types.ts::SHEETS::deep exact",
                "use.ts::f reads lib/types.ts::SHEETS::deep::x exact",
            ]
        );
    }

    #[test]
    fn a_type_used_as_a_value_has_only_its_static_members() {
        let g = graph(
            "field-type-value",
            &[
                (
                    "types.ts",
                    "export class Machine { name = \"\"; static count = 0; count = 1; static pose = P; }\n\
                     export class Press extends Machine {}\n\
                     export interface Shape { area: number }\nexport const Shape = makeShape();\n\
                     export type Level = \"low\" | { low: 1 };\nexport const Level = { low: 1 };\n",
                ),
                (
                    "use.ts",
                    "import { Machine, Press, Shape, Level } from \"./types\";\n\
                     export const f = () => [Machine.name, Machine.count, Shape.area, Level.low];\n\
                     export const g = () => [Press.name, Press.count];\n",
                ),
                (
                    "c.py",
                    "class C:\n    kind = 1\n\ndef f():\n    return C.kind, C[\"kind\"]\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "c.py::f reads c.py::C::kind exact",
                // The key of the constant, not the field of the type.
                "use.ts::f reads types.ts::Level::low#2 exact",
                "use.ts::f reads types.ts::Machine::count exact",
                "use.ts::g reads types.ts::Machine::count inferred",
            ]
        );
        let count = &g.nodes[g.by_id["types.ts::Machine::count"]];
        assert_eq!(count.signature, "static count = 0");
    }

    #[test]
    fn this_in_a_static_member_is_the_class() {
        let g = graph(
            "field-static-this",
            &[(
                "a.ts",
                "class Counter {\n  static total = 0;\n  total = 1;\n  name = \"\";\n  static label = \"\";\n\
                 \x20 static make() { return this.name + this.total; }\n\
                 \x20 bump() { return this.label + this.total; }\n}\n\
                 class Sub extends Counter {\n  static up() { return this.name + this.label; }\n\
                 \x20 down() { return this.name + this.label; }\n}\n",
            )],
        );
        assert_eq!(
            accesses(&g),
            [
                "a.ts::Counter::bump reads a.ts::Counter::total#2 exact",
                "a.ts::Counter::make reads a.ts::Counter::total exact",
                "a.ts::Sub::down reads a.ts::Counter::name inferred",
                "a.ts::Sub::up reads a.ts::Counter::label inferred",
            ]
        );
    }

    #[test]
    fn an_attribute_of_a_python_dict_is_not_a_key() {
        let g = graph(
            "field-dict",
            &[(
                "a.py",
                "SHEETS = {\"items\": 1, \"get\": 2, \"update\": 3, \"deep\": {\"copy\": 1}}\n\
                 SHEETS.update({})\n\n\
                 def f():\n    return SHEETS.items(), SHEETS.get(\"items\"), SHEETS[\"deep\"].copy\n\n\
                 def g():\n    return SHEETS[\"items\"], SHEETS[\"deep\"][\"copy\"]\n\n\
                 class C:\n    still = 1\n\n    def h(self):\n        return self[\"still\"]\n",
            )],
        );
        assert_eq!(
            accesses(&g),
            [
                "a.py::f reads a.py::SHEETS::deep exact",
                "a.py::g reads a.py::SHEETS::deep exact",
                "a.py::g reads a.py::SHEETS::deep::copy exact",
                "a.py::g reads a.py::SHEETS::items exact",
            ]
        );
    }

    #[test]
    fn a_name_imported_from_elsewhere_is_never_exact() {
        let g = graph(
            "field-import-source",
            &[
                (
                    "lib/a.ts",
                    "export enum Color { Red }\nexport const SHEETS = { bench: 1 };\nexport const help = 1;\n",
                ),
                (
                    "lib/b.ts",
                    "export enum Color { Red }\nexport const other = 1;\n",
                ),
                (
                    "pkg.ts",
                    "import { Color } from \"some-ui-lib\";\nimport { help } from \"./lib/a\";\n\
                     export const pkg = () => Color.Red;\n",
                ),
                (
                    "alias.ts",
                    "import { Tone as Color } from \"./tones\";\nimport { help } from \"./lib/a\";\n\
                     export const alias = () => Color.Red;\n",
                ),
                // Two imported files have a `Color`: the import tells which one.
                (
                    "both.ts",
                    "import { help } from \"./lib/a\";\nimport { Color, other } from \"./lib/b\";\n\
                     export const both = () => Color.Red;\n\
                     export const typed = (c: Color) => c.Red;\n",
                ),
                (
                    "conf.py",
                    "SHEETS = {\"bench\": 1}\n\nclass Tone:\n    RED = 1\n\ndef help():\n    pass\n",
                ),
                (
                    "ext.py",
                    "from django.conf import SHEETS\nfrom enumlib import Tone\nfrom conf import help\n\n\
                     def ext():\n    return SHEETS[\"bench\"], Tone.RED\n",
                ),
                (
                    "near.py",
                    "from conf import SHEETS, Tone\n\n\
                     def near():\n    return SHEETS[\"bench\"], Tone.RED\n",
                ),
                // `Tone` is that of the package, not of its module imported with it.
                ("kit/__init__.py", "from enumlib import Tone\n"),
                ("kit/tools.py", "class Tone:\n    RED = 1\n"),
                (
                    "kit_user.py",
                    "from kit import tools, Tone\n\ndef kit():\n    return Tone.RED\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "both.ts::both reads lib/b.ts::Color::Red exact",
                "both.ts::typed reads lib/b.ts::Color::Red inferred",
                "ext.py::ext reads conf.py::SHEETS::bench inferred",
                "ext.py::ext reads conf.py::Tone::RED inferred",
                "kit_user.py::kit reads kit/tools.py::Tone::RED inferred",
                "near.py::near reads conf.py::SHEETS::bench exact",
                "near.py::near reads conf.py::Tone::RED exact",
                "pkg.ts::pkg reads lib/a.ts::Color::Red inferred",
            ]
        );
    }

    #[test]
    fn a_name_imported_through_a_barrel_is_never_exact() {
        let legacy = "reads legacy.ts::CONF::a inferred";
        for (barrel, read) in [
            ("export { CONF } from \"./legacy\";\n", legacy),
            ("export * from \"./legacy\";\n", legacy),
            (
                "export { CONF } from \"ext\";\nexport { help } from \"./legacy\";\n",
                legacy,
            ),
            (
                "export const CONF = { a: 2 };\nexport { help } from \"./legacy\";\n",
                "reads barrel.ts::CONF::a exact",
            ),
        ] {
            let g = graph(
                "field-barrel",
                &[
                    (
                        "legacy.ts",
                        "export const CONF = { a: 1 };\nexport const help = 1;\n",
                    ),
                    ("modern.ts", "export const MODERN = { b: 1 };\n"),
                    ("barrel.ts", barrel),
                    (
                        "use.ts",
                        "import { CONF } from \"./barrel\";\nexport const f = () => CONF.a;\n",
                    ),
                ],
            );
            assert_eq!(accesses(&g), [format!("use.ts::f {read}")], "{barrel}");
        }
        // The constant is the barrel's own, with keys we do not know, or another one with an
        // alias: not that of `legacy.ts`.
        for own in [
            "export const CONF = make();\n",
            "export { MODERN as CONF } from \"./modern\";\n",
        ] {
            let g = graph(
                "field-barrel-own",
                &[
                    (
                        "legacy.ts",
                        "export const CONF = { a: 1 };\nexport const help = 1;\n",
                    ),
                    ("modern.ts", "export const MODERN = { b: 1 };\n"),
                    (
                        "barrel.ts",
                        &format!("{own}export {{ help }} from \"./legacy\";\n"),
                    ),
                    (
                        "use.ts",
                        "import { CONF } from \"./barrel\";\nexport const f = () => CONF.a;\n",
                    ),
                ],
            );
            assert_eq!(accesses(&g), [""; 0], "{own}");
        }
    }

    #[test]
    fn a_default_import_is_what_the_module_exports_by_default() {
        let g = graph(
            "field-default-import",
            &[
                (
                    "def.ts",
                    "export const CONF = { a: 1 };\nconst real = { a: 2 };\nexport default real;\n",
                ),
                (
                    "default.ts",
                    "import CONF from \"./def\";\nexport const f = () => CONF.a;\n",
                ),
                // The default export does not tell its name.
                (
                    "made.ts",
                    "export const CONF = { a: 1 };\nexport default freeze(CONF);\n",
                ),
                (
                    "expression.ts",
                    "import CONF from \"./made\";\nexport const f = () => CONF.a;\n",
                ),
                (
                    "named.ts",
                    "import real, { CONF } from \"./def\";\nexport const f = () => CONF.a;\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "default.ts::f reads def.ts::real::a inferred",
                "expression.ts::f reads made.ts::CONF::a inferred",
                "named.ts::f reads def.ts::CONF::a exact",
            ]
        );
    }

    #[test]
    fn an_imported_alias_is_followed_to_the_fields() {
        let g = graph(
            "field-import-alias",
            &[
                (
                    "api.ts",
                    "export type Label = { uses: number };\nexport const CONF = { a: 1 };\n\
                     export let MODES = { a: 1 };\n",
                ),
                ("ui.ts", "export function Label() { return 1; }\n"),
                (
                    "other.ts",
                    "export const CONF = { a: 2 };\nexport type LabelT = { uses: string };\n",
                ),
                ("index.ts", "export { CONF as SETUP } from \"./api\";\n"),
                // The other `Label` is not the type.
                (
                    "type.ts",
                    "import { type Label as LabelT } from \"./api\";\nimport { Label } from \"./ui\";\n\
                     export function page(l: LabelT) { Label(); return l.uses; }\n\
                     export function none(l: any) { Label(); return l.uses; }\n",
                ),
                (
                    "constant.ts",
                    "import { CONF as C, MODES as M } from \"./api\";\nimport { CONF } from \"./other\";\n\
                     export const f = () => C.a;\nexport const g = () => M.a;\n\
                     export const h = () => CONF.a;\nexport const local = (C: any) => C.a;\n",
                ),
                (
                    "barrel.ts",
                    "import { SETUP as S } from \"./index\";\nexport const f = () => S.a;\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "barrel.ts::f reads api.ts::CONF::a inferred",
                "constant.ts::f reads api.ts::CONF::a exact",
                "constant.ts::g reads api.ts::MODES::a exact",
                "constant.ts::h reads other.ts::CONF::a exact",
                "type.ts::page reads api.ts::Label::uses inferred",
            ]
        );
    }

    #[test]
    fn a_nested_python_class_is_not_what_its_name_means_elsewhere() {
        let g = graph(
            "field-nested-class",
            &[
                (
                    "a.py",
                    "from ext import Config\n\nclass Model:\n    class Config:\n        debug = 1\n\n\
                     def f():\n    return Config.debug\n",
                ),
                (
                    "b.py",
                    "def make():\n    class Opt:\n        z = 1\n    return Opt\n\n\
                     def g():\n    return Opt.z\n",
                ),
                // In JS/TS it is told apart from what is visible where.
                (
                    "a.ts",
                    "function f() {\n  class Opt { static z = 1; }\n  return Opt.z;\n}\n\
                     const g = () => Opt.z;\n",
                ),
                // The one of the file wins over the nested one.
                (
                    "c.py",
                    "class Tone:\n    red = 1\n\nclass Box:\n    class Tone:\n        red = 2\n\n\
                     def h():\n    return Tone.red\n",
                ),
                // Imported: the `Config` of the module, not that of its class.
                (
                    "d.py",
                    "from a import Config\n\ndef i():\n    return Config.debug\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "a.py::f reads a.py::Model::Config::debug inferred",
                "a.ts::f reads a.ts::f::Opt::z exact",
                "b.py::g reads b.py::make::Opt::z inferred",
                "c.py::h reads c.py::Tone::red exact",
                "d.py::i reads a.py::Model::Config::debug inferred",
            ]
        );
    }

    #[test]
    fn an_imported_python_name_bound_again_is_never_exact() {
        let g = graph(
            "field-rebound",
            &[
                ("m.py", "CONF = {\"a\": 1}\nLEVELS = {\"a\": 1}\n"),
                (
                    "again.py",
                    "from m import CONF, LEVELS\nCONF = load(CONF)\n\n\
                     def f():\n    return CONF[\"a\"], LEVELS[\"a\"]\n",
                ),
                (
                    "own.py",
                    "try:\n    from ext import Tone\nexcept ImportError:\n    class Tone:\n        \
                     red = 1\n\ndef g():\n    return Tone.red\n",
                ),
                (
                    "from_own.py",
                    "from own import Tone\n\ndef h():\n    return Tone.red\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "again.py::f reads m.py::CONF::a inferred",
                "again.py::f reads m.py::LEVELS::a exact",
                "from_own.py::h reads own.py::Tone::red inferred",
                "own.py::g reads own.py::Tone::red inferred",
            ]
        );
    }

    #[test]
    fn a_function_with_the_name_of_a_constant_is_local() {
        for code in [
            "{ function CONF() {} CONF.on; }",
            "function f() { function CONF() {} return CONF.on; }",
            "const g = () => { function* CONF() {} return CONF.on; };",
            "run(function CONF() { return CONF.on; });",
            "run(function* CONF() { return CONF.on; });",
        ] {
            for file in ["a.ts", "a.js"] {
                let source = |code: &str| format!("const CONF = {{ on: 1 }};\n{code}\n");
                let g = graph("field-function", &[(file, &source(code))]);
                assert_eq!(accesses(&g), [""; 0], "{code}");
                // After it, the constant again.
                let g = graph(
                    "field-function",
                    &[(file, &source(&format!("{code} CONF.on;")))],
                );
                let read = format!("{file} reads {file}::CONF::on exact");
                assert_eq!(accesses(&g), [read], "{code}");
            }
        }
        // The parameters of a declaration are still bound inside it only.
        let g = graph(
            "field-function",
            &[(
                "a.ts",
                "const CONF = { on: 1 };\nfunction f() { function g(CONF) { CONF.on; } CONF.on; }\n",
            )],
        );
        let reads: Vec<u32> = g
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Reads)
            .map(|e| e.count)
            .collect();
        assert_eq!(reads, [1]);
    }

    #[test]
    fn a_constant_without_keys_is_a_value_of_some_type() {
        let g = graph(
            "field-typed-constant",
            &[(
                "a.ts",
                "interface Machine { still: boolean }\nconst press: Machine = load();\n\
                 export function f() { const m: Machine = press; return press.still; }\n",
            )],
        );
        assert_eq!(
            accesses(&g),
            ["a.ts::f reads a.ts::Machine::still inferred"]
        );
    }

    #[test]
    fn a_method_of_a_guessed_type_reads_its_fields_as_guesses() {
        let g = graph(
            "field-guessed-owner",
            &[
                ("src/p.rs", "pub struct P { pub still: bool }\n"),
                // `P` is not imported: the one of the same directory.
                (
                    "src/q.rs",
                    "impl P { fn f(&self) -> bool { self.still } }\n",
                ),
                (
                    "src/r.rs",
                    "use crate::p::P;\nimpl P {\n    fn g(&self) -> bool { self.still }\n    \
                     fn new() -> Self { Self { still: true } }\n}\n",
                ),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "src/q.rs::P::f reads src/p.rs::P::still inferred",
                "src/r.rs::P::g reads src/p.rs::P::still exact",
                "src/r.rs::P::new writes src/p.rs::P::still inferred",
            ]
        );
    }

    #[test]
    fn a_qualifier_that_is_not_imported_needs_a_near_or_unique_owner() {
        let conf = "SHEETS = {\"bench\": 1}\n";
        let use_it = "def f():\n    return SHEETS[\"bench\"]\n";
        let g = graph(
            "field-distance",
            &[
                ("a/conf.py", conf),
                ("a/near.py", use_it),
                // Two of them in the same directory.
                ("b/conf.py", conf),
                ("b/other.py", conf),
                ("b/near.py", use_it),
                // Too many.
                ("c/one.py", conf),
                ("c/two.py", conf),
                ("c/three.py", conf),
                ("c/four.py", conf),
                ("c/near.py", use_it),
                // Two, none of them near.
                ("d/one.py", "LEVELS = {\"low\": 1}\n"),
                ("e/two.py", "LEVELS = {\"low\": 1}\n"),
                ("f/far.py", "def f():\n    return LEVELS[\"low\"]\n"),
                // One, in another language.
                ("g/live.js", "let LIVE = { on: 1 };\n"),
                ("g/near.py", "def f():\n    return LIVE[\"on\"]\n"),
            ],
        );
        assert_eq!(
            accesses(&g),
            [
                "a/near.py::f reads a/conf.py::SHEETS::bench inferred",
                "b/near.py::f reads b/conf.py::SHEETS::bench ambiguous",
                "b/near.py::f reads b/other.py::SHEETS::bench ambiguous",
            ]
        );
    }

    #[test]
    fn inherited_fields_are_as_sure_as_the_supertypes() {
        let g = graph(
            "field-inherited",
            &[
                ("x.ts", "export class Base { id = 1; far = 1; }\n"),
                ("y.ts", "export class Base { id = 1; }\n"),
                ("z.ts", "export class HasId { id = 1; }\n"),
                (
                    "a.ts",
                    "import \"./x\";\nimport \"./y\";\nimport { HasId } from \"./z\";\n\
                     class A extends Base { f() { return this.far; } }\n\
                     class B extends Base implements HasId { f() { return this.id; } }\n\
                     class C extends HasId implements Base { f() { return this.id; } }\n",
                ),
                // A loop of supertypes ends.
                (
                    "loop.ts",
                    "class D extends E { f() { return this.far; } }\nclass E extends D {}\n",
                ),
            ],
        );
        let of_a: Vec<String> = accesses(&g)
            .into_iter()
            .filter(|a| a.starts_with("a.ts::A") || a.starts_with("loop"))
            .collect();
        assert_eq!(of_a, ["a.ts::A::f reads x.ts::Base::far ambiguous"]);
        // With a sure supertype among them, as sure as that one.
        for class in ["B", "C"] {
            let from = format!("a.ts::{class}::f reads ");
            let found: Vec<String> = accesses(&g)
                .into_iter()
                .filter_map(|a| a.strip_prefix(&from).map(str::to_string))
                .collect();
            assert_eq!(
                found,
                [
                    "x.ts::Base::id inferred",
                    "y.ts::Base::id inferred",
                    "z.ts::HasId::id inferred"
                ],
                "{class}"
            );
        }
    }

    #[test]
    fn a_nested_field_is_found_without_its_path() {
        let g = graph(
            "field-nested",
            &[(
                "a.ts",
                "interface A { pose: { arm: number; leg: number }; leg: number }\n\
                 export function f(x: A) { const { pose: { arm, leg } } = x; }\n",
            )],
        );
        assert_eq!(
            accesses(&g),
            [
                "a.ts::f reads a.ts::A::leg inferred",
                "a.ts::f reads a.ts::A::pose inferred",
                "a.ts::f reads a.ts::A::pose::arm inferred",
            ]
        );
    }

    #[test]
    fn a_constant_without_a_node_is_seen_as_its_file_allows() {
        let module = "export let LIVE = { on: 1 };\nexport const own = () => LIVE.on;\n";
        let use_it = "export const f = () => LIVE.on;\n";
        let imports =
            |from: &str, names: &str| format!("import {names} from \"{from}\";\n{use_it}");
        let files = |live: (&'static str, &'static str), user: String| {
            let g = graph("field-let", &[live, ("use.ts", &user)]);
            let of_use = accesses(&g).into_iter().find(|a| a.starts_with("use.ts"));
            let own = accesses(&g).into_iter().find(|a| !a.starts_with("use.ts"));
            (own, of_use)
        };
        let shown = |s: &str| Some(s.to_string());
        let own = shown("lib/live.ts::own reads lib/live.ts::LIVE::on exact");
        let live = ("lib/live.ts", module);
        let seen = |conf: &str| shown(&format!("use.ts::f reads lib/live.ts::LIVE::on {conf}"));
        for (user, expected) in [
            (imports("./lib/live", "{ LIVE }"), seen("exact")),
            // From a source that is not resolved: perhaps that file.
            (imports("#live", "{ LIVE }"), seen("inferred")),
            (imports("./lib/live", "{ own }"), None),
            (use_it.to_string(), None),
        ] {
            assert_eq!(files(live, user.clone()), (own.clone(), expected), "{user}");
        }
        // The top-level names of a script are globals, but not for another language.
        let script = files(("lib/live.js", "let LIVE = { on: 1 };\n"), use_it.into());
        let global = shown("use.ts::f reads lib/live.js::LIVE::on inferred");
        assert_eq!(script, (None, global));
        let python = files(("lib/live.py", "LIVE = {\"on\": 1}\n"), use_it.into());
        assert_eq!(python, (None, None));
    }

    #[test]
    fn a_type_named_around_is_the_nearest_one() {
        let g = graph(
            "field-nearest-type",
            &[
                ("a/m.py", "class Config:\n    still = 1\n"),
                ("b/m.py", "class Config:\n    still = 1\n"),
                ("a/use.py", "def f(c: Config):\n    return c.still\n"),
            ],
        );
        assert_eq!(
            accesses(&g),
            ["a/use.py::f reads a/m.py::Config::still inferred"]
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
    fn a_name_bound_in_a_block_is_not_the_constant() {
        let blocks = [
            "if (x) { const CONF = other(); CONF.on; }",
            "if (x) { let CONF = other(); CONF.on; }",
            "{ const CONF = other(); CONF.on; }",
            "for (const CONF of xs()) { CONF.on; }",
            "for (let CONF = first(); CONF.on; ) {}",
            "try { run(); } catch (CONF) { CONF.on; }",
        ];
        for block in blocks {
            let code = format!("export const CONF = {{ on: 1 }};\n{block}\n");
            assert_eq!(
                accesses(&graph("field-block", &[("a.ts", &code)])),
                [""; 0],
                "{block}"
            );
            // Outside the block it still is, and so it is for the calls and values.
            let code = format!("{code}CONF.on;\nexport function f() {{ return CONF.on; }}\n");
            let g = graph("field-block", &[("a.ts", &code)]);
            let on = "reads a.ts::CONF::on exact";
            assert_eq!(
                accesses(&g),
                [format!("a.ts {on}"), format!("a.ts::f {on}")],
                "{block}"
            );
        }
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
