//! `references` edges to what is used by its name alone, without a call: the functions of
//! Rust, Go and Python passed as values, the constants and statics of Rust, its enums from the
//! code naming a variant, the package constants and variables of Go, the classes of Python. A
//! name counts only where the language gives it that meaning: a namesake that is not in scope
//! is never a guess.
//!
//! For another language: its own list of values in the facts, read where names are bound, a
//! variant of `Value` for it, and what that means in `resolve_value`.

use super::rust_paths::Item;
use super::{Builder, FastSet, MAX_AMBIGUOUS};
use crate::extract::{RefKind, ValueUse};
use crate::graph::{Confidence, EdgeKind, Node, SymKind};
use crate::lang::Lang;
use crate::python_values::PythonValue;

/// A name used as a value, as the facts of its language give it.
#[derive(Clone, Copy)]
enum Value<'a> {
    /// Rust and Go.
    Name(&'a ValueUse),
    Python(&'a PythonValue),
}

impl<'a> Value<'a> {
    fn used(self) -> &'a ValueUse {
        match self {
            Value::Name(used) => used,
            Value::Python(value) => &value.used,
        }
    }
}

impl<'a> Builder<'a> {
    pub(super) fn resolve_values(&mut self) {
        let named = |accept: fn(&Node) -> bool| -> FastSet<String> {
            let nodes = self.graph.nodes.iter().filter(|n| accept(n));
            nodes.map(|n| n.name.clone()).collect()
        };
        let constants =
            named(|n| n.kind == SymKind::Constant && matches!(n.lang, Some(Lang::Rust | Lang::Go)));
        let functions = named(|n| match n.kind {
            SymKind::Function | SymKind::Method => true,
            kind => n.lang == Some(Lang::Python) && kind.is_type(),
        });
        for fi in 0..self.facts.len() {
            let f = self.facts[fi];
            // Most names are of types, libraries and called functions: skip them before
            // looking around.
            let may_be_one = |v: &ValueUse, name: &String| {
                constants.contains(name)
                    || (!v.is_called && functions.contains(name))
                    || self.is_rust_alias(name)
            };
            let any = |v: &&ValueUse| v.path.iter().any(|name| may_be_one(v, name));
            let rust = f.rust_names.values.iter().filter(|v| {
                let last = v.path.last();
                last.is_some_and(|name| may_be_one(v, name) || self.is_rust_variant(name))
            });
            let go = f.go_names.values.iter().chain(&f.go_names.method_values);
            let values = rust.chain(go.filter(any)).map(Value::Name);
            // In `far.cache()` the function is used, and not called.
            let python = f.python_names.values.iter().filter(|v| {
                let mut path = v.used.path.iter();
                path.any(|name| functions.contains(name) || self.is_python_alias(name))
            });
            let values: Vec<Value> = values.chain(python.map(Value::Python)).collect();
            for value in values {
                self.resolve_value(fi, value);
            }
        }
    }

    fn resolve_value(&mut self, fi: usize, value: Value<'a>) {
        let used = value.used();
        let Some(scope) = self.scope_of(fi, used.byte, RefKind::Value) else {
            return;
        };
        let (targets, confidence) = match value {
            Value::Python(value) => self.python_value(fi, scope, value),
            Value::Name(used) => {
                let path: Vec<&'a str> = used.path.iter().map(String::as_str).collect();
                match self.facts[fi].lang {
                    Lang::Go => self.go_name(fi, used, &path),
                    _ => (self.rust_value(fi, scope, used, &path), Confidence::Exact),
                }
            }
        };
        self.reference(fi, scope, used, targets, confidence);
    }

    /// Whether a definition of this kind is used by naming it as in `value`: a function only
    /// when it is not called.
    fn is_value(kind: SymKind, value: &ValueUse) -> bool {
        match kind {
            SymKind::Constant => true,
            SymKind::Function | SymKind::Method => !value.is_called,
            _ => false,
        }
    }

    fn rust_value(
        &self,
        fi: usize,
        scope: usize,
        value: &ValueUse,
        path: &[&'a str],
    ) -> Vec<usize> {
        let items = self.rust_items(fi, value.byte, scope, path).into_iter();
        let found = items.filter_map(|item| match item {
            Item::Node(n) => Self::is_value(self.graph.nodes[n].kind, value).then_some(n),
            Item::Variant(of) => Some(of),
        });
        found.collect()
    }

    fn go_name(&self, fi: usize, value: &ValueUse, path: &[&str]) -> (Vec<usize>, Confidence) {
        let is_local = self.facts[fi].go_names.locals.at(path[0], value.byte);
        if is_local.is_none() {
            let found = self.go_value(fi, path, |kind| Self::is_value(kind, value));
            if !found.0.is_empty() {
                return found;
            }
        }
        let method = self
            .go_method_value(fi, path, value.byte)
            .filter(|_| !value.is_called);
        method.map_or((Vec::new(), Confidence::Exact), |(n, c)| (vec![n], c))
    }

    /// Adds the edges from `scope` to the `targets` that `value` may be.
    fn reference(
        &mut self,
        fi: usize,
        scope: usize,
        value: &ValueUse,
        targets: Vec<usize>,
        mut confidence: Confidence,
    ) {
        if targets.len() > MAX_AMBIGUOUS {
            return;
        }
        if value.in_macro {
            confidence = confidence.min(Confidence::Inferred);
        }
        if targets.len() > 1 {
            confidence = Confidence::Ambiguous;
        }
        for target in targets {
            // An enum naming a variant in its own methods is just containment, a function
            // naming itself no use by others.
            let is_own_type = self.graph.nodes[target].kind.is_type()
                && self.graph.nodes[scope].parent == Some(target);
            if target != scope && !is_own_type {
                let owner = self.owner_confidence.get(&target).copied();
                let confidence = confidence.min(owner.unwrap_or(Confidence::Exact));
                let kind = EdgeKind::References;
                self.add_edge(scope, target, kind, value.line, confidence, Some(fi));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::EdgeKind;
    use crate::indexer::tests::{incremental_edges, links};

    fn references(name: &str, files: &[(&str, &str)]) -> Vec<String> {
        links(name, files, &[EdgeKind::References])
    }

    #[test]
    fn rust_constants_and_statics_are_referenced() {
        assert_eq!(
            references(
                "values-rust",
                &[
                    (
                        "src/lib.rs",
                        "pub mod limits;\nmod user;\nmod other;\npub const LIMIT: usize = 3;\nstatic COUNT: u8 = 0;\n\
                         const DOUBLE: usize = LIMIT * 2;\n\
                         pub fn cap(n: usize) -> usize { n.min(LIMIT) }\npub fn count() { COUNT; }\n\
                         pub fn hidden(LIMIT: usize) { LIMIT; }\npub fn later() { let COUNT = COUNT; COUNT; }\n\
                         pub fn typed() -> [u8; LIMIT] { todo() }\n\
                         pub fn matched(n: usize) { match n { LIMIT => {} _ => {} } }\n",
                    ),
                    (
                        "src/limits.rs",
                        "pub const MAX: u8 = 1;\npub const LOW: u8 = 0;\nconst N: u8 = 2;\npub struct S;\n\
                         impl S {\n    pub const TOP: u8 = 9;\n    fn top() -> u8 { Self::TOP }\n}\n",
                    ),
                    (
                        "src/user.rs",
                        "use crate::limits::{self, LOW, MAX as M, S};\n\
                         pub fn path() { limits::MAX; }\npub fn whole() { crate::limits::MAX; }\npub fn imported() { LOW; }\n\
                         pub fn alias() { M; }\npub fn of_type() { S::TOP; }\n\
                         pub fn local() { const LOW: u8 = 4; LOW; }\n",
                    ),
                    // The same names, not imported.
                    (
                        "src/other.rs",
                        "pub fn f() { N; MAX; LIMIT; M; }\npub fn g(LOW: u8) { LOW; }\n"
                    ),
                ]
            ),
            [
                "src/lib.rs::DOUBLE references src/lib.rs::LIMIT exact",
                "src/lib.rs::cap references src/lib.rs::LIMIT exact",
                "src/lib.rs::count references src/lib.rs::COUNT exact",
                "src/lib.rs::later references src/lib.rs::COUNT exact",
                "src/lib.rs::matched references src/lib.rs::LIMIT exact",
                "src/lib.rs::typed references src/lib.rs::LIMIT exact",
                "src/limits.rs::S::top references src/limits.rs::S::TOP exact",
                "src/user.rs::alias references src/limits.rs::MAX exact",
                "src/user.rs::imported references src/limits.rs::LOW exact",
                "src/user.rs::local references src/user.rs::local::LOW exact",
                "src/user.rs::of_type references src/limits.rs::S::TOP exact",
                "src/user.rs::path references src/limits.rs::MAX exact",
                "src/user.rs::whole references src/limits.rs::MAX exact",
            ]
        );
    }

    #[test]
    fn rust_functions_passed_as_values_are_referenced() {
        assert_eq!(
            references(
                "values-rust-functions",
                &[
                    (
                        "src/lib.rs",
                        "pub mod m;\nmod other;\nuse m::{far, far as f, S};\nfn near() {}\n\
                         pub fn passed(xs: X) { xs.map(far); }\npub fn generic(xs: X) { xs.map(far::<u8>); }\n\
                         pub fn returned() -> fn() { near }\npub fn alias(xs: X) { xs.map(f); }\n\
                         pub fn path(xs: X) { xs.map(m::far); }\npub fn method(xs: X) { xs.map(S::get); }\n\
                         pub fn tr(xs: X) { xs.map(m::T::act); }\n\
                         pub fn short(near: u8) { let far = far; H { far, near }; }\n\
                         pub fn field() { H { near }; H { near: 1 }; h.near; }\n\
                         pub fn inner(xs: X) { fn own() {} xs.map(own); }\n\
                         pub fn tokens(xs: X) { vec![xs.map(near), m::far]; }\n\
                         static TABLE: [fn(); 1] = [near];\n\
                         pub fn called() { far(1); (far)(1); far::<u8>(1); S::get(s); near! {} }\n\
                         pub fn hidden(far: u8, xs: X) { far; xs.map(|near| near); let f = 1; f; m!(far); }\n\
                         pub fn again() { again; }\n",
                    ),
                    (
                        "src/m.rs",
                        "pub fn far() {}\npub struct S;\nimpl S {\n    pub fn get(&self) {}\n    fn all(xs: X) { xs.map(Self::get); }\n}\n\
                         pub trait T { fn act(&self); }\n",
                    ),
                    // Not in scope: a namesake elsewhere, or a method without its type.
                    (
                        "src/other.rs",
                        "pub fn f(xs: X) { xs.map(far); xs.map(get); far; }\n"
                    ),
                ]
            ),
            [
                "src/lib.rs::TABLE references src/lib.rs::near exact",
                "src/lib.rs::alias references src/m.rs::far exact",
                "src/lib.rs::field references src/lib.rs::near exact",
                "src/lib.rs::generic references src/m.rs::far exact",
                "src/lib.rs::inner references src/lib.rs::inner::own exact",
                "src/lib.rs::method references src/m.rs::S::get exact",
                "src/lib.rs::passed references src/m.rs::far exact",
                "src/lib.rs::path references src/m.rs::far exact",
                "src/lib.rs::returned references src/lib.rs::near exact",
                "src/lib.rs::short references src/m.rs::far exact",
                "src/lib.rs::tokens references src/lib.rs::near inferred",
                "src/lib.rs::tokens references src/m.rs::far inferred",
                "src/lib.rs::tr references src/m.rs::T::act exact",
                "src/m.rs::S::all references src/m.rs::S::get exact",
            ]
        );
    }

    #[test]
    fn go_functions_passed_as_values_are_referenced() {
        assert_eq!(
            references(
                "values-go-functions",
                &[
                    ("go.mod", "module app\n"),
                    (
                        "a.go",
                        "package a\n\nfunc Far() {}\n\ntype S struct{ E; Field func() }\n\ntype E struct{}\n\n\
                         func (s *S) Do() {}\n\nfunc (e E) Deep() {}\n\ntype I interface{ Do() }\n",
                    ),
                    (
                        "user.go",
                        "package a\n\nimport \"app/m\"\nimport n \"app/m\"\n\n\
                         func Returned() func() { return Far }\nfunc Passed() { use(Far, m.Get) }\n\
                         func Alias() { use(n.Get) }\nfunc Table() T { return T{\"a\": Far, Far: 1, \"b\": {Far: 1}} }\n\
                         func Keys() M { return map[string]F{\"a\": Far} }\n\
                         func (s *S) Own() { use(s.Do, s.Deep, s.Field) }\n\
                         func Local() { s := &S{}; use(s.Do); (*s).Do() }\nfunc Expression() { use((*S).Do, E.Deep) }\n\
                         func Called(s S) { Far(); (Far)(); m.Get(); s.Do(); New().Do(); go s.Deep() }\n\
                         func Hidden(Far int, m T, s I) { use(Far, m.Get, s.Do); s.Do = nil }\n\
                         func Unknown() { s := some(); use(s.Do, x.Do) }\n",
                    ),
                    ("m/m.go", "package m\n\nfunc Get() {}\n"),
                    ("other/o.go", "package other\n\nfunc F() { use(Far, Get, m.Get) }\n"),
                ]
            )
            .into_iter()
            // The types that the code names.
            .filter(|edge| !["S", "E", "I"].iter().any(|t| edge.contains(&format!("a.go::{t} "))))
            .collect::<Vec<_>>(),
            [
                "user.go::Alias references m/m.go::Get exact",
                "user.go::Expression references a.go::E::Deep exact",
                "user.go::Expression references a.go::S::Do exact",
                "user.go::Keys references a.go::Far exact",
                "user.go::Local references a.go::S::Do exact",
                "user.go::Passed references a.go::Far exact",
                "user.go::Passed references m/m.go::Get exact",
                "user.go::Returned references a.go::Far exact",
                "user.go::S::Own references a.go::E::Deep exact",
                "user.go::S::Own references a.go::S::Do exact",
                "user.go::Table references a.go::Far exact",
            ]
        );
    }

    #[test]
    fn python_functions_passed_as_values_are_referenced() {
        assert_eq!(
            references(
                "values-python",
                &[
                    (
                        "a.py",
                        "from pkg import far, C\nfrom pkg.m import near as n\nimport pkg.m\nimport pkg.m as m\n\n\
                         def own(): pass\n\ndef passed(xs): return map(far, xs)\ndef returned(): return own\n\
                         def alias(xs): return map(n, xs)\ndef module(xs): return map(m.near, xs)\n\
                         def dotted(xs): return map(pkg.m.near, xs)\ndef keyword(xs): return sorted(xs, key=own)\n\
                         def default(f=own): pass\ndef method(xs): return map(C.act, xs)\n\
                         def cached(): own.cache_clear()\n\
                         def called(): own(); far(own=1); m.near(); C.act(1)\n\
                         def hidden(own, xs): far = xs; use(own, far); return [n for n in xs]\n\
                         def deco(f):\n    def inner(): pass\n    return inner\n\n\
                         @own\ndef decorated(): pass\n\ndef again(): return again\n",
                    ),
                    ("pkg/__init__.py", "from .m import far\nfrom .c import C\n"),
                    (
                        "pkg/m.py",
                        "def far(): pass\ndef near(): pass\nTABLE = {'a': near}\n"
                    ),
                    (
                        "pkg/c.py",
                        "class B:\n    def up(self): pass\n    def tick(self): pass\n\n\
                         class C(B):\n    tick = None\n    def act(self): pass\n    do = act\n\
                         \u{20}   def user(self): return Timer(self.act, self.up, self.tick, self.other)\n\
                         \u{20}   def called(self): self.act()\n    def write(self): self.act = 1\n\
                         \u{20}   def of_class(self): return C\n\ndef same(x): return isinstance(x, C)\n",
                    ),
                    // Not in scope.
                    ("z.py", "def f(xs): return map(far, xs), own, near, x.act\n"),
                    ("again.py", "def far(): pass\nfar = wrap(far)\n"),
                    ("star.py", "from pkg.m import *\n\ndef f(): return near\n"),
                ]
            ),
            [
                "a.py references a.py::own exact",
                "a.py::alias references pkg/m.py::near exact",
                "a.py::cached references a.py::own exact",
                "a.py::deco references a.py::deco::inner exact",
                "a.py::default references a.py::own exact",
                "a.py::dotted references pkg/m.py::near exact",
                "a.py::keyword references a.py::own exact",
                "a.py::method references pkg/c.py::C::act exact",
                "a.py::module references pkg/m.py::near exact",
                "a.py::passed references pkg/m.py::far exact",
                "a.py::returned references a.py::own exact",
                "again.py references again.py::far inferred",
                "pkg/c.py::C references pkg/c.py::C::act exact",
                "pkg/c.py::C::user references pkg/c.py::B::up inferred",
                "pkg/c.py::C::user references pkg/c.py::C::act exact",
                "pkg/c.py::same references pkg/c.py::C exact",
                "pkg/m.py references pkg/m.py::near exact",
                "star.py::f references pkg/m.py::near exact",
            ]
        );
    }

    #[test]
    fn reading_a_python_property_is_a_use_of_what_gets_it() {
        let source = "class A:\n    @property\n    def far(self): return 1\n\
                      \u{20}   @far.setter\n    def far(self, v): pass\n\
                      \u{20}   @far.deleter\n    def far(self): pass\n\
                      \u{20}   def user(self): return self.far\n    def set(self): self.far = 1\n\n\
                      class B(A):\n    @A.far.setter\n    def far(self, v): pass\n\
                      \u{20}   def user(self): return self.far\n";
        assert_eq!(
            references("values-python-property", &[("a.py", source)]),
            [
                "a.py::A::user references a.py::A::far exact",
                "a.py::B::user references a.py::A::far inferred",
            ]
        );
    }

    #[test]
    fn a_python_module_called_like_a_library_is_not_the_library() {
        let files = [
            ("app/__init__.py", ""),
            ("app/utils/__init__.py", ""),
            ("app/utils/logging.py", "def get(): pass\n"),
            (
                "app/a.py",
                "from logging import get\n\ndef f(): return get\n",
            ),
            (
                "app/b.py",
                "from app.utils.logging import get\n\ndef f(): return get\n",
            ),
            ("src/lib/__init__.py", "def far(): pass\n"),
            (
                "src/main.py",
                "from lib import far\n\ndef f(): return far\n",
            ),
        ];
        assert_eq!(
            references("values-python-library", &files),
            [
                "app/b.py::f references app/utils/logging.py::get exact",
                "src/main.py::f references src/lib/__init__.py::far exact",
            ]
        );
    }

    #[test]
    fn an_update_moves_the_references_to_functions() {
        let files = [
            (
                "src/lib.rs",
                "mod m;\nuse m::*;\npub fn f(xs: X) { xs.map(far); }\n",
            ),
            ("src/m.rs", "pub fn far() {}\n"),
            ("a.go", "package a\n\nfunc F() func() { return Far }\n"),
            ("b.go", "package a\n\nfunc Far() {}\n"),
            ("m.py", "from n import far\n\ndef f(): return far\n"),
            ("n.py", "def far(): pass\n"),
        ];
        let updates = [
            ("src/m.rs", "fn far() {}\n"),
            ("b.go", "package b\n\nfunc Far() {}\n"),
            ("n.py", "far = 1\n"),
        ];
        let go = "a.go::F references b.go::Far exact".to_string();
        let python = "m.py::f references n.py::far exact".to_string();
        assert_eq!(
            incremental_edges(
                "values-functions-incremental",
                &files,
                &updates,
                EdgeKind::References
            ),
            [vec![go, python.clone()], vec![python], vec![]]
        );
    }

    #[test]
    fn a_variant_is_a_use_of_its_enum() {
        assert_eq!(
            references(
                "values-variants",
                &[
                    (
                        "src/k.rs",
                        "pub enum Kind { A, B(u8), C { x: u8 }, Low }\nimpl Kind {\n    fn own(&self) { Self::A; }\n}\n\
                         pub fn near() { Kind::A; }\npub struct Low;\n",
                    ),
                    (
                        "src/other.rs",
                        "pub enum Other { A, D }\npub fn f() { A; D; Kind::A; }\n"
                    ),
                    (
                        "src/lib.rs",
                        "pub mod k;\nmod other;\nmod star;\nuse k::Kind::{A, C as See};\nuse k::Kind as K;\n\
                         pub fn only() { let _x = A; }\npub fn full() { let _x = k::Kind::B(1); }\n\
                         pub fn aliased() { K::B(2); }\npub fn renamed() { See { x: 1 }; }\n\
                         pub fn matched(n: u8) { match n { A => {} k::Kind::B(_) => {} _ => {} } }\n\
                         pub fn fields(n: u8) { if let k::Kind::C { x } = n {} }\n\
                         pub fn missing() { k::Kind::D; }\npub fn method() { k::Kind::own(); }\n\
                         pub fn unit() { k::Low; }\n",
                    ),
                    (
                        "src/star.rs",
                        "use crate::k::Kind;\npub fn inside() { use Kind::*; Low; }\npub fn outside() { Low; }\n",
                    ),
                ]
            ),
            [
                "src/k.rs::near references src/k.rs::Kind exact",
                "src/lib.rs::aliased references src/k.rs::Kind exact",
                "src/lib.rs::fields references src/k.rs::Kind exact",
                "src/lib.rs::full references src/k.rs::Kind exact",
                "src/lib.rs::matched references src/k.rs::Kind exact",
                "src/lib.rs::only references src/k.rs::Kind exact",
                "src/lib.rs::renamed references src/k.rs::Kind exact",
                "src/star.rs::inside references src/k.rs::Kind exact",
            ]
        );
    }

    const LIMITS: (&str, &str) = (
        "limits/limits.go",
        "package limits\n\nconst Max = 3\n\nvar Low, High = 1, 2\n\nconst (\n\tA = iota\n\tB\n)\n",
    );

    #[test]
    fn go_constants_and_variables_are_referenced() {
        let user = "package a\n\nimport \"app/limits\"\nimport l \"app/limits\"\n\n\
                    func Path() int { return limits.Max }\nfunc Alias() int { return l.High + l.B }\n\
                    func Sibling() int { return Limit }\nfunc Hidden(limits T, Limit int) int { return limits.Max + Limit }\n\
                    func Later() { Limit := Limit; use(Limit) }\n\
                    func Key() T { return T{Limit: 1} }\nfunc Map() M { return map[int]int{Limit: 1} }\n";
        let files = [
            LIMITS,
            (
                "a.go",
                "package a\n\nconst Limit = 3\n\nfunc Cap(n int) int { return n + Limit }\n",
            ),
            ("user.go", user),
            // Not imported, or of another package.
            (
                "other/o.go",
                "package other\n\nfunc F() int { return Limit + Max + limits.Max }\n",
            ),
            (
                "a_test.go",
                "package a_test\n\nfunc F() int { return Limit }\n",
            ),
        ];
        let expected = |confidence: &str| {
            let of_limits = [("Alias", "B"), ("Alias", "High"), ("Path", "Max")];
            let imported = of_limits.map(|(from, to)| {
                format!("user.go::{from} references limits/limits.go::{to} {confidence}")
            });
            let own = [
                "a.go::Cap",
                "user.go::Later",
                "user.go::Map",
                "user.go::Sibling",
            ];
            let own = own.map(|from| format!("{from} references a.go::Limit exact"));
            let mut all: Vec<String> = imported.into_iter().chain(own).collect();
            all.sort();
            all
        };
        // Only a `go.mod` tells that `app/limits` is of this repository.
        assert_eq!(references("values-go", &files), expected("inferred"));
        let mut with_module = files.to_vec();
        with_module.push(("go.mod", "module app // here\n\ngo 1.22\n"));
        assert_eq!(references("values-go-mod", &with_module), expected("exact"));
    }

    #[test]
    fn a_go_package_of_another_module_is_not_ours() {
        let files = [
            LIMITS,
            ("log/log.go", "package log\n\nconst Std = 1\n"),
            (
                "a.go",
                "package a\n\nimport \"other/limits\"\nimport \"log\"\n\nfunc F() int { return limits.Max + log.Std }\n",
            ),
        ];
        let mut with_module = files.to_vec();
        with_module.push(("go.mod", "module app\n"));
        assert!(references("values-go-outside", &with_module).is_empty());
        assert_eq!(
            references("values-go-no-module", &files),
            ["a.go::F references limits/limits.go::Max inferred"]
        );
    }

    #[test]
    fn a_program_next_to_a_go_package_does_not_name_it() {
        let files = [
            ("go.mod", "module app\n"),
            LIMITS,
            (
                "limits/gen.go",
                "//go:build ignore\n\npackage main\n\nconst Max = 1\n\nfunc main() {}\n",
            ),
            (
                "a.go",
                "package a\n\nimport \"app/limits\"\n\nfunc F() int { return limits.Max }\n",
            ),
        ];
        assert_eq!(
            references("values-go-generator", &files),
            ["a.go::F references limits/limits.go::Max exact"]
        );
    }

    #[test]
    fn every_name_of_a_go_declaration_is_referenced() {
        let source = "package a\n\nconst A, B = 1, 2\n\nconst (\n\tC, D = iota, 1\n\tE, F\n\
                      \tG, _, H int = 1, 2, 3\n)\n\nvar I, J int\n\n\
                      func Use() { _ = []int{A, B, C, D, E, F, G, H, I, J} }\n";
        let expected = "ABCDEFGHIJ".chars();
        let expected = expected.map(|name| format!("a.go::Use references a.go::{name} exact"));
        assert_eq!(
            references("values-go-several", &[("a.go", source)]),
            expected.collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_go_constant_per_system_is_that_of_the_file() {
        let files = [
            (
                "a_linux.go",
                "package a\n\nconst Sep = 1\n\nfunc here() int { return Sep }\n",
            ),
            ("a_windows.go", "package a\n\nconst Sep = 2\n"),
            (
                "b.go",
                "package a\n\nimport . \"app/limits\"\n\nfunc any() int { return Sep + Max }\n",
            ),
            ("go.mod", "module app\n"),
            LIMITS,
        ];
        assert_eq!(
            references("values-go-systems", &files),
            [
                "a_linux.go::here references a_linux.go::Sep exact",
                "b.go::any references a_linux.go::Sep ambiguous",
                "b.go::any references a_windows.go::Sep ambiguous",
                "b.go::any references limits/limits.go::Max exact",
            ]
        );
    }

    #[test]
    fn an_update_moves_the_references_to_constants() {
        let files = [
            (
                "src/lib.rs",
                "mod m;\nmod e;\nuse m::*;\nuse e::E;\npub fn f() { MAX; }\npub fn g() { E::A; }\n",
            ),
            ("src/e.rs", "pub enum E { A }\n"),
            ("src/m.rs", "pub const MAX: u8 = 1;\n"),
            ("a.go", "package a\n\nfunc F() int { return Limit }\n"),
            ("b.go", "package a\n\nconst Limit = 1\n"),
        ];
        let updates = [
            ("src/m.rs", "const MAX: u8 = 1;\n"),
            ("b.go", "package b\n\nconst Limit = 1\n"),
            ("src/e.rs", "pub enum E { B }\n"),
        ];
        assert_eq!(
            incremental_edges("values-incremental", &files, &updates, EdgeKind::References),
            [
                vec![
                    "a.go::F references b.go::Limit exact",
                    "src/lib.rs::g references src/e.rs::E exact",
                ],
                vec!["src/lib.rs::g references src/e.rs::E exact"],
                vec![],
            ]
        );
    }
}
