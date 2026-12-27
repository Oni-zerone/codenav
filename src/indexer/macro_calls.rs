//! Calls in the arguments of Rust macros (`assert_eq!(far(), 1)`). They are read from tokens,
//! which a macro may use for something else: at most `inferred`, and a name alone counts
//! only for the function it means there, never for a namesake elsewhere.

use super::Builder;
use super::aliases::rust_names_of;
use crate::extract::{Ref, RefKind};
use crate::graph::{Confidence, EdgeKind, SymKind};

impl<'a> Builder<'a> {
    pub(super) fn resolve_macro_calls(&mut self, fi: usize) {
        let f = self.facts[fi];
        for r in &f.rust_names.macro_calls {
            if !self.names.contains_key(&r.name) && !self.is_rust_alias(&r.name) {
                continue;
            }
            let Some(scope) = self.scope_of(fi, r.byte, RefKind::Call) else {
                continue;
            };
            let (targets, confidence) = self.macro_call_targets(fi, scope, r);
            let confidence = confidence.min(Confidence::Inferred);
            for target in targets {
                let owner = self.owner_confidence.get(&target).copied();
                let confidence = confidence.min(owner.unwrap_or(Confidence::Exact));
                self.add_edge(scope, target, EdgeKind::Calls, r.line, confidence, Some(fi));
            }
        }
    }

    fn macro_call_targets(&self, fi: usize, scope: usize, r: &'a Ref) -> (Vec<usize>, Confidence) {
        let accept = SymKind::is_callable;
        let is_name = r.qualifier.is_none();
        if is_name && r.local_root {
            return (Vec::new(), Confidence::Ambiguous);
        }
        if is_name || r.is_static {
            let mut found = self.rust_path(fi, r.byte, scope, &rust_names_of(r));
            // `name!()` is the call of a macro.
            found.retain(|&n| {
                let kind = self.graph.nodes[n].kind;
                accept(kind) && kind != SymKind::Macro
            });
            if is_name || !found.is_empty() {
                return few(found);
            }
        }
        let alias = self.alias_of(fi, r);
        let named = self.defs_meant(fi, r, alias.as_ref());
        self.pick_targets(fi, scope, r, alias, named, accept)
    }
}

/// `found`, unless they are too many to tell something.
fn few(found: Vec<usize>) -> (Vec<usize>, Confidence) {
    match found.len() {
        1 => (found, Confidence::Exact),
        k if k <= super::MAX_AMBIGUOUS => (found, Confidence::Ambiguous),
        _ => (Vec::new(), Confidence::Ambiguous),
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::EdgeKind;
    use crate::indexer::tests::{incremental_edges, links};

    #[test]
    fn calls_in_macro_arguments_are_linked() {
        assert_eq!(
            links(
                "macro-calls",
                &[
                    (
                        "src/lib.rs",
                        "mod m;\nmod other;\nuse m::{S, far as go};\npub fn inner() -> u8 { 1 }\n\
                         pub fn outer() { println!(\"{}\", inner()); }\npub fn check() { assert_eq!(inner(), 1); }\n\
                         pub fn path() { assert!(m::far() == S::new().n); }\npub fn alias() { vec![go()]; }\n\
                         pub fn method(s: S) { assert!(s.pick()); }\npub fn text() { println!(\"inner()\"); }\n\
                         pub fn bang() { mac!(inner!()); }\npub fn local(inner: fn()) { dbg!(inner()); }\n\
                         pub fn bound() { mac!(let inner = 1; inner()); }\npub fn away() { mac!(hidden()); }\n\
                         pub fn both() { inner(); dbg!(inner()); }\n\
                         macro_rules! mac { ($x:expr) => { inner() } }\n",
                    ),
                    (
                        "src/m.rs",
                        "pub struct S { pub n: u8 }\nimpl S {\n    pub fn new() -> S { todo!() }\n    pub fn pick(&self) -> bool {\n        \
                         matches!(self.n, n if Self::ok(n))\n    }\n    fn ok(n: u8) -> bool { true }\n}\npub fn far() -> u8 { 1 }\n",
                    ),
                    // Called like others, not in scope there.
                    (
                        "src/other.rs",
                        "pub fn hidden() {}\npub fn go() {}\npub fn text() { mac!(far()); }\n"
                    ),
                ],
                &[EdgeKind::Calls]
            ),
            [
                "src/lib.rs::alias calls src/m.rs::far inferred",
                "src/lib.rs::away calls src/lib.rs::mac exact",
                "src/lib.rs::bang calls src/lib.rs::mac exact",
                "src/lib.rs::both calls src/lib.rs::inner exact",
                "src/lib.rs::bound calls src/lib.rs::mac exact",
                "src/lib.rs::check calls src/lib.rs::inner inferred",
                "src/lib.rs::method calls src/m.rs::S::pick inferred",
                "src/lib.rs::outer calls src/lib.rs::inner inferred",
                "src/lib.rs::path calls src/m.rs::S::new inferred",
                "src/lib.rs::path calls src/m.rs::far inferred",
                "src/m.rs::S::pick calls src/m.rs::S::ok inferred",
                "src/other.rs::text calls src/lib.rs::mac inferred",
            ]
        );
    }

    #[test]
    fn constants_and_variants_in_macro_arguments_are_references() {
        assert_eq!(
            links(
                "macro-values",
                &[(
                    "src/lib.rs",
                    "pub enum Kind { A, B(u8) }\nconst MAX: u8 = 1;\npub fn f(n: u8) { assert!(n < MAX); }\n\
                     pub fn g(k: u8) { assert!(matches!(k, Kind::B(_))); }\npub fn h(n: u8) { println!(\"MAX\"); }\n",
                )],
                &[EdgeKind::References]
            ),
            [
                "src/lib.rs::f references src/lib.rs::MAX inferred",
                "src/lib.rs::g references src/lib.rs::Kind inferred",
            ]
        );
    }

    #[test]
    fn an_update_follows_the_calls_in_macros() {
        let files = [
            (
                "src/lib.rs",
                "mod m;\nuse m::far;\npub fn f() { dbg!(far()); }\n",
            ),
            ("src/m.rs", "pub fn far() {}\n"),
        ];
        let updates = [("src/m.rs", "pub fn near() {}\n"), files[1]];
        assert_eq!(
            incremental_edges("macro-incremental", &files, &updates, EdgeKind::Calls),
            [vec![], vec!["src/lib.rs::f calls src/m.rs::far inferred"]]
        );
    }
}
