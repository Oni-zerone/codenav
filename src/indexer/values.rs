//! `references` edges to the constants and statics of Rust, to its enums from the code naming
//! a variant, and to the package constants and variables of Go. A name counts only where the
//! language gives it that meaning: a namesake that is not in scope is never a guess.

use super::rust_paths::Item;
use super::{Builder, FastSet, MAX_AMBIGUOUS};
use crate::extract::{RefKind, ValueUse};
use crate::graph::{Confidence, EdgeKind, SymKind};
use crate::lang::Lang;

impl<'a> Builder<'a> {
    pub(super) fn resolve_values(&mut self) {
        let nodes = self.graph.nodes.iter();
        let constants: FastSet<String> = nodes
            .filter(|n| {
                n.kind == SymKind::Constant && matches!(n.lang, Some(Lang::Rust | Lang::Go))
            })
            .map(|n| n.name.clone())
            .collect();
        for fi in 0..self.facts.len() {
            let f = self.facts[fi];
            // Most names are of functions and types: skip them before looking around.
            let may_be_one = |name: &String| constants.contains(name) || self.is_rust_alias(name);
            let rust = f.rust_names.values.iter();
            let rust = rust.filter(|v| {
                let last = v.path.last();
                last.is_some_and(|name| may_be_one(name) || self.is_rust_variant(name))
            });
            let go = f.go_names.values.iter();
            let go = go.filter(|v| v.path.iter().any(may_be_one));
            let used: Vec<&ValueUse> = rust.chain(go).collect();
            for value in used {
                self.resolve_value(fi, value);
            }
        }
    }

    fn resolve_value(&mut self, fi: usize, value: &'a ValueUse) {
        let Some(scope) = self.scope_of(fi, value.byte, RefKind::Value) else {
            return;
        };
        let path: Vec<&'a str> = value.path.iter().map(String::as_str).collect();
        let (targets, mut confidence) = match self.facts[fi].lang {
            Lang::Go => self.go_value(fi, &path),
            _ => {
                let is_constant = |n: usize| self.graph.nodes[n].kind == SymKind::Constant;
                let items = self.rust_items(fi, value.byte, scope, &path).into_iter();
                let found = items.filter_map(|item| match item {
                    Item::Node(node) => is_constant(node).then_some(node),
                    Item::Variant(of) => Some(of),
                });
                (found.collect(), Confidence::Exact)
            }
        };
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
            // An enum naming a variant in its own methods is just containment.
            if target != scope && self.graph.nodes[scope].parent != Some(target) {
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
