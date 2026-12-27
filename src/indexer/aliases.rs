//! Names that an import gives to something called otherwise, in Rust and Python
//! (`use m::far as f`, `from m import far as f`): the calls, types and base classes with
//! that name are of what it stands for, not of a namesake in another file.

use std::collections::BTreeMap;

use super::origins::Origins;
use super::{Builder, MAX_AMBIGUOUS};
use crate::extract::Ref;
use crate::graph::{Confidence, SymKind};
use crate::lang::Lang;

/// What a reference starting with an alias means there.
pub(super) struct Alias {
    /// What the alias stands for: definitions, or the files of modules. None when it is not
    /// in the repository.
    means: Vec<usize>,
    /// Nothing else in its scope has that name.
    is_sure: bool,
}

impl<'a> Builder<'a> {
    /// The alias that `r`, a reference in file `fi`, starts with; `None` when it starts with
    /// something called by its own name.
    pub(super) fn alias_of(&self, fi: usize, r: &'a Ref) -> Option<Alias> {
        let f = self.facts[fi];
        match f.lang {
            Lang::Rust if !f.is_macro_call(r) => self.rust_alias_of(fi, r),
            Lang::Python => self.python_alias_of(fi, r),
            _ => None,
        }
    }

    fn rust_alias_of(&self, fi: usize, r: &'a Ref) -> Option<Alias> {
        let is_path = r.qualifier.is_none() || r.is_static;
        let root = r.root(&[':']);
        let names = &self.facts[fi].rust_names;
        if !is_path
            || r.local_root
            || !self.is_rust_alias(root)
            || names.path_tails.contains(&r.byte)
        {
            return None;
        }
        self.rust_alias_at(fi, r.byte, root)
    }

    /// The alias `name` at `byte` of file `fi`, a Rust one.
    fn rust_alias_at(&self, fi: usize, byte: usize, name: &'a str) -> Option<Alias> {
        let means = self.rust_path(fi, byte, self.file_nodes[fi], &[name]);
        let is_alias = if means.is_empty() {
            self.has_rust_alias_at(fi, byte, name)
        } else {
            means.iter().any(|&n| !self.is_called(n, name))
        };
        is_alias.then_some(Alias {
            means,
            is_sure: true,
        })
    }

    fn python_alias_of(&self, fi: usize, r: &'a Ref) -> Option<Alias> {
        let names = &self.facts[fi].python_names;
        let imported = names.used.get(&r.byte)?;
        let root = r.root(&['.']);
        if !self.is_python_alias(root) {
            return None;
        }
        let imports = imported.imports.iter().map(|&i| &names.imports[i]);
        let mut means: Vec<usize> = imports
            .clone()
            .flat_map(|i| self.python_import(fi, i))
            .collect();
        means.sort_unstable();
        means.dedup();
        let is_alias = if means.is_empty() {
            imports.clone().any(|i| i.is_alias())
        } else {
            means.iter().any(|&n| !self.is_called(n, root))
        };
        is_alias.then_some(Alias {
            means,
            is_sure: imported.is_sure,
        })
    }

    /// Whether `name` is the own name of the node `n`: for a file, that of its module.
    fn is_called(&self, n: usize, name: &str) -> bool {
        let node = &self.graph.nodes[n];
        if node.kind != SymKind::File {
            return node.name == name;
        }
        let path = node.file.rsplit_once('.').map_or("", |(stem, _)| stem);
        let mut parts = path.rsplit('/');
        match parts.next() {
            Some("mod" | "__init__") => parts.next() == Some(name),
            stem => stem == Some(name),
        }
    }

    /// The definitions that the name `r` alone may mean, when it is an alias.
    pub(super) fn defs_of_alias(&self, fi: usize, name: &'a str, alias: &Alias) -> Vec<usize> {
        let mut defs = alias.means.clone();
        let is_python = self.facts[fi].lang == Lang::Python;
        if is_python && (!alias.is_sure || alias.means.is_empty()) {
            defs.extend(self.python_member(self.file_nodes[fi], name));
        }
        defs
    }

    /// The members called as `r` of what the alias before it stands for.
    pub(super) fn members_of_alias(&self, fi: usize, r: &'a Ref, alias: &Alias) -> Vec<usize> {
        let Some(path) = r.qualifier_path.as_deref() else {
            return Vec::new();
        };
        if self.facts[fi].lang == Lang::Rust {
            return self.rust_path(fi, r.byte, self.file_nodes[fi], &rust_names_of(r));
        }
        let mut members = alias.means.clone();
        for name in path.split('.').skip(1).chain([r.name.as_str()]) {
            members = members
                .into_iter()
                .flat_map(|owner| self.python_member_of(owner, name.trim()))
                .collect();
        }
        members
    }

    /// How sure a reference through `alias` to these `targets` is; none when they are many.
    /// When what is imported is not in the repository, the only other one is the target.
    pub(super) fn sure_as(
        &self,
        alias: &Alias,
        mut targets: Vec<usize>,
    ) -> (Vec<usize>, Confidence) {
        targets.sort_unstable();
        targets.dedup();
        match targets.len() {
            1 if alias.is_sure || alias.means.is_empty() => (targets, Confidence::Exact),
            1 => (targets, Confidence::Inferred),
            k if k <= MAX_AMBIGUOUS => (targets, Confidence::Ambiguous),
            _ => (Vec::new(), Confidence::Ambiguous),
        }
    }

    /// The type that `name`, written at `byte` of the Rust file `fi`, stands for as an alias.
    /// `None` when it is not one, or no type is known.
    pub(super) fn type_of_alias(
        &self,
        fi: usize,
        byte: usize,
        name: &'a str,
    ) -> Option<(usize, Confidence)> {
        if self.facts[fi].lang != Lang::Rust || !self.is_rust_alias(name) {
            return None;
        }
        let alias = self.rust_alias_at(fi, byte, name)?;
        let is_type = |&n: &usize| self.graph.nodes[n].kind.is_type();
        let types = alias.means.iter().copied().filter(is_type).collect();
        let (types, confidence) = self.sure_as(&alias, types);
        types.first().map(|&t| (t, confidence))
    }

    /// Adds to `origins` what the aliases of the Rust and Python files stand for, so that
    /// the types they name count as named (see `scope_names`).
    pub(super) fn add_alias_origins(&mut self) {
        for fi in 0..self.facts.len() {
            let f = self.facts[fi];
            let mut found: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
            for u in &f.rust_names.uses {
                if let Some(alias) = u.alias() {
                    let means = self.rust_use(fi, u);
                    found.entry(alias).or_default().extend(means);
                }
            }
            for import in f.python_names.imports.iter().filter(|i| i.is_alias()) {
                let means = self.python_import(fi, import);
                found.entry(&import.name).or_default().extend(means);
            }
            for (name, mut nodes) in found {
                nodes.retain(|&n| self.graph.nodes[n].kind.is_type());
                if !nodes.is_empty() {
                    let places = nodes.into_iter().map(|n| self.place_of(n)).collect();
                    self.origins[fi].insert(name, Origins::declared_in(places));
                }
            }
        }
    }

    /// The file (node) of the definition `node`, and its name there.
    fn place_of(&self, node: usize) -> (usize, &'a str) {
        let fi = self.file_index(node);
        let def = &self.facts[fi].defs[node - self.def_nodes[fi][0]];
        (self.file_nodes[fi], &def.name)
    }
}

/// The names in the path of `r`, a Rust call: `["Buffer", "new"]` for `Buffer::<u8>::new`.
pub(super) fn rust_names_of(r: &Ref) -> Vec<&str> {
    let path = r.qualifier_path.as_deref().unwrap_or("");
    let names = path.split("::").map(|name| match name.split_once('<') {
        Some((name, _)) => name.trim(),
        None => name.trim(),
    });
    names
        .filter(|name| !name.is_empty())
        .chain([r.name.as_str()])
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::graph::EdgeKind;
    use crate::indexer::tests::{incremental_edges, links};

    /// The calls, references and base classes in a repository with these files.
    fn uses(name: &str, files: &[(&str, &str)]) -> Vec<String> {
        links(
            name,
            files,
            &[EdgeKind::Calls, EdgeKind::References, EdgeKind::Inherits],
        )
    }

    #[test]
    fn a_rust_alias_stands_for_what_is_imported() {
        let m = "pub fn far() {}\npub struct Thing { pub n: u8 }\nimpl Thing {\n    pub fn new() -> Thing { todo() }\n}\n\
                 pub trait Shape {}\npub mod deep { pub fn low() {} }\n";
        assert_eq!(
            uses(
                "alias-rust",
                &[
                    (
                        "src/lib.rs",
                        "mod m;\nmod user;\nmod other;\nmod nested;\nmod inner;\n",
                    ),
                    ("src/m.rs", m),
                    (
                        "src/user.rs",
                        "use crate::m::{self as n, far as f, Shape as S, Thing as T, deep::{low as l}};\n\
                         pub fn call() { f() }\npub fn list() { l() }\npub fn module() { n::far(); n::deep::low() }\n\
                         pub fn make() { T::new(); }\npub fn typed(t: &T) {}\npub struct U;\nimpl S for U {}\n",
                    ),
                    // Called like the aliases: not what they mean.
                    (
                        "src/other.rs",
                        "pub fn f() {}\npub fn l() {}\npub struct T;\nimpl T { pub fn new() {} }\npub trait S {}\n\
                         pub fn user() { f() }\n",
                    ),
                    (
                        "src/nested.rs",
                        "pub fn local() { use crate::m::far as f; f() }\npub fn outside() { f() }\n\
                         pub fn shadowed(g: fn()) { use crate::m::far as g2; let g2 = g; g2() }\n",
                    ),
                    (
                        "src/inner.rs",
                        "use crate::m::far as f;\nmod with { use super::*; pub fn a() { f() } }\n\
                         mod without { pub fn b() { f() } }\n",
                    ),
                ]
            ),
            [
                "src/inner.rs::with::a calls src/m.rs::far exact",
                // As before: `f` is not in scope there, the only one in reach is taken.
                "src/inner.rs::without::b calls src/other.rs::f inferred",
                "src/nested.rs::local calls src/m.rs::far exact",
                "src/nested.rs::outside calls src/other.rs::f inferred",
                "src/other.rs::user calls src/other.rs::f exact",
                "src/user.rs::U inherits src/m.rs::Shape exact",
                "src/user.rs::call calls src/m.rs::far exact",
                "src/user.rs::list calls src/m.rs::deep::low exact",
                "src/user.rs::make calls src/m.rs::Thing::new exact",
                "src/user.rs::module calls src/m.rs::deep::low exact",
                "src/user.rs::module calls src/m.rs::far exact",
                "src/user.rs::typed references src/m.rs::Thing exact",
            ]
        );
    }

    #[test]
    fn a_rust_alias_is_followed_through_reexports_and_crates() {
        assert_eq!(
            uses(
                "alias-rust-reexport",
                &[
                    ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
                    ("a/Cargo.toml", "[package]\nname = \"crate-a\"\n"),
                    (
                        "a/src/lib.rs",
                        "mod imp;\npub mod prelude { pub use crate::imp::far as go; }\npub use imp::*;\n",
                    ),
                    ("a/src/imp.rs", "pub fn far() {}\npub fn go() {}\n"),
                    ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
                    (
                        "b/src/lib.rs",
                        "use crate_a::far as f;\nuse crate_a::prelude::go;\nuse std::mem::swap as go2;\n\
                         pub fn direct() { f() }\npub fn renamed() { go() }\npub fn outside() { go2() }\n",
                    ),
                    ("b/src/swap.rs", "pub fn swap() {}\npub fn go2() {}\n"),
                ]
            ),
            [
                "b/src/lib.rs::direct calls a/src/imp.rs::far exact",
                "b/src/lib.rs::renamed calls a/src/imp.rs::far exact",
            ]
        );
    }

    #[test]
    fn a_python_alias_stands_for_what_is_imported() {
        let m = "def far():\n    return 1\n\nclass Thing:\n    @classmethod\n    def make(cls):\n        pass\n";
        assert_eq!(
            uses(
                "alias-python",
                &[
                    ("m.py", m),
                    (
                        "user.py",
                        "import m as n\nfrom m import far as f, Thing as T\n\n\
                         def call():\n    return f()\n\ndef module():\n    return n.far()\n\n\
                         def cls():\n    return T.make()\n\ndef typed(t: T) -> None:\n    pass\n\n\
                         class Sub(T):\n    pass\n\nclass Dotted(n.Thing):\n    pass\n\n\
                         def shadowed(f):\n    return f()\n",
                    ),
                    // Called like the aliases: not what they mean.
                    (
                        "other.py",
                        "def f():\n    pass\n\nclass T:\n    def make(self):\n        pass\n\ndef own():\n    f()\n",
                    ),
                    ("n.py", "def far():\n    pass\n"),
                    (
                        "local.py",
                        "def lazy():\n    from m import far as g\n    return g()\n\n\
                         def other():\n    from n import far as g\n    return g()\n",
                    ),
                ]
            ),
            [
                "local.py::lazy calls m.py::far exact",
                "local.py::other calls n.py::far exact",
                "other.py::own calls other.py::f exact",
                "user.py::Dotted inherits m.py::Thing exact",
                "user.py::Sub inherits m.py::Thing exact",
                "user.py::call calls m.py::far exact",
                "user.py::cls calls m.py::Thing::make exact",
                "user.py::module calls m.py::far exact",
                // A parameter: as before, the only `f` in reach is taken.
                "user.py::shadowed calls other.py::f inferred",
                "user.py::typed references m.py::Thing exact",
            ]
        );
    }

    #[test]
    fn a_python_alias_is_followed_through_packages() {
        assert_eq!(
            uses(
                "alias-python-package",
                &[
                    (
                        "pkg/__init__.py",
                        "from .impl import far as go\nfrom .impl import near\nfrom .rest import *\n",
                    ),
                    ("pkg/impl.py", "def far(): pass\ndef near(): pass\n"),
                    ("pkg/rest.py", "def last(): pass\n"),
                    ("pkg/go.py", "def go(): pass\n"),
                    (
                        "user.py",
                        "from pkg import go, near as n, last as l\nfrom pkg import impl as i\nimport pkg.impl as pi\n\
                         import pkg as p\nimport numpy as np\nfrom json import far as j\n\n\
                         def renamed(): go()\ndef passed(): n()\ndef star(): l()\n\
                         def sub(): i.far()\ndef dotted(): pi.near()\ndef whole(): p.near()\ndef deep(): p.impl.far()\n\
                         def outside(): np.nothing()\ndef unknown(): j()\n",
                    ),
                    ("j.py", "def j(): pass\n"),
                ]
            ),
            [
                "user.py::deep calls pkg/impl.py::far exact",
                "user.py::dotted calls pkg/impl.py::near exact",
                "user.py::passed calls pkg/impl.py::near exact",
                "user.py::renamed calls pkg/impl.py::far exact",
                "user.py::star calls pkg/rest.py::last exact",
                "user.py::sub calls pkg/impl.py::far exact",
                "user.py::whole calls pkg/impl.py::near exact",
            ]
        );
    }

    #[test]
    fn a_python_alias_bound_twice_is_not_sure() {
        assert_eq!(
            uses(
                "alias-python-twice",
                &[
                    ("fast.py", "def run(): pass\n"),
                    ("slow.py", "def run(): pass\n"),
                    (
                        "both.py",
                        "try:\n    from fast import run as go\nexcept ImportError:\n    from slow import run as go\n\n\
                         def user(): go()\n",
                    ),
                    (
                        "maybe.py",
                        "try:\n    from fast import run as go\nexcept ImportError:\n    go = None\n\ndef user(): go()\n",
                    ),
                    (
                        "own.py",
                        "try:\n    from fast import run as go\nexcept ImportError:\n    def go(): pass\n\ndef user(): go()\n",
                    ),
                ]
            ),
            [
                "both.py::user calls fast.py::run ambiguous",
                "both.py::user calls slow.py::run ambiguous",
                "maybe.py::user calls fast.py::run inferred",
                "own.py::user calls fast.py::run ambiguous",
                "own.py::user calls own.py::go ambiguous",
            ]
        );
    }

    #[test]
    fn a_name_also_imported_from_outside_keeps_its_definition() {
        let links = uses(
            "alias-python-fallback",
            &[
                ("base.py", "def exists(): pass\n"),
                (
                    "path.py",
                    "from base import *\ntry:\n    from nt import fast as norm, quick as exists\n\
                     except ImportError:\n    def norm(): pass\n\n\
                     def user():\n    norm()\n    exists()\n",
                ),
            ],
        );
        assert_eq!(
            links,
            [
                "path.py::user calls base.py::exists exact",
                "path.py::user calls path.py::norm exact",
            ]
        );
    }

    #[test]
    fn a_type_named_by_an_alias_does_not_hide_the_one_named() {
        let error = "pub struct Error;\nimpl Error {\n    pub fn remove(&self) {}\n}\n";
        let matcher = "pub struct Matcher;\nimpl Matcher {\n    pub fn remove(&self) {}\n}\n";
        let parser = "use crate::error::Error as E;\nuse crate::parser::Matcher;\n\
                      pub fn f(matcher: &Matcher) -> Option<E> { matcher.remove(); None }\n";
        assert_eq!(
            links(
                "alias-evidence-first",
                &[
                    ("src/lib.rs", "mod error;\nmod parser;\n"),
                    ("src/error.rs", error),
                    ("src/parser/matcher.rs", matcher),
                    (
                        "src/parser/mod.rs",
                        "mod matcher;\nmod run;\npub use matcher::Matcher;\n"
                    ),
                    ("src/parser/run.rs", parser),
                ],
                &[EdgeKind::Calls]
            ),
            ["src/parser/run.rs::f calls src/parser/matcher.rs::Matcher::remove inferred"]
        );
    }

    #[test]
    fn an_alias_names_the_type_of_the_values_around() {
        assert_eq!(
            links(
                "alias-evidence",
                &[
                    (
                        "src/m.rs",
                        "pub struct Thing { pub n: u8 }\nimpl Thing {\n    pub fn add(&self) {}\n}\n",
                    ),
                    (
                        "src/lib.rs",
                        "mod m;\nuse m::Thing as T;\npub fn f(t: &T) { t.add() }\npub fn make() { T { n: 1 }; }\n",
                    ),
                    ("p.py", "class Thing:\n    def add(self):\n        pass\n",),
                    (
                        "q.py",
                        "from p import Thing as T\n\ndef f(t: T):\n    t.add()\n",
                    ),
                ],
                &[EdgeKind::Calls, EdgeKind::Writes]
            ),
            [
                "q.py::f calls p.py::Thing::add inferred",
                "src/lib.rs::f calls src/m.rs::Thing::add inferred",
                "src/lib.rs::make calls src/m.rs::Thing exact",
                "src/lib.rs::make writes src/m.rs::Thing::n inferred",
            ]
        );
    }

    #[test]
    fn an_update_follows_an_alias_changed_elsewhere() {
        let user = "from pkg import go\n\ndef user():\n    go()\n";
        let files = [
            ("pkg/a.py", "def one(): pass\ndef two(): pass\n"),
            ("pkg/__init__.py", "from .a import one as go\n"),
            ("user.py", user),
            (
                "src/lib.rs",
                "mod a;\npub mod p;\nuse p::go;\npub fn user() { go() }\n",
            ),
            ("src/a.rs", "pub fn one() {}\npub fn two() {}\n"),
            ("src/p.rs", "pub use crate::a::one as go;\n"),
        ];
        let updates = [
            ("pkg/__init__.py", "from .a import two as go\n"),
            ("src/p.rs", "pub use crate::a::two as go;\n"),
        ];
        assert_eq!(
            incremental_edges("alias-incremental", &files, &updates, EdgeKind::Calls),
            [
                vec![
                    "src/lib.rs::user calls src/a.rs::one exact",
                    "user.py::user calls pkg/a.py::two exact",
                ],
                vec![
                    "src/lib.rs::user calls src/a.rs::two exact",
                    "user.py::user calls pkg/a.py::two exact",
                ],
            ]
        );
    }
}
