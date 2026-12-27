//! Whose method a Go call on a value is, when the code writes down its type: the result of a
//! function (`New().Add(1)`), a literal, a type assertion, or a chain of them.

use super::{Builder, FastSet};
use crate::extract::Ref;
use crate::go_names::{GoExpr, GoMembers, GoType};
use crate::graph::{Confidence, SymKind};

/// Steps from a value to what gives its type, after which it is unknown.
const MAX_STEPS: usize = 64;

/// A type (node) and how sure it is.
type Known = (usize, Confidence);

/// What a name after a value of a known type is.
enum Selected {
    Method(Known),
    Field,
}

impl Builder<'_> {
    /// The method that `r`, a call in the Go file `fi`, is of, when the type of the value
    /// before it is known: none when the name surely is a field there. `None` when the type
    /// does not tell.
    pub(super) fn go_method_called(&self, fi: usize, r: &Ref) -> Option<(Vec<usize>, Confidence)> {
        let end = r.byte + r.qualifier_path.as_ref()?.len();
        let receiver = self.facts[fi].go_names.receivers.get(&end)?;
        let (owner, confidence) = self.go_type_of(fi, receiver, MAX_STEPS)?;
        match self.go_selected(fi, owner, &r.name)? {
            Selected::Method((method, found)) => Some((vec![method], confidence.min(found))),
            Selected::Field => (confidence == Confidence::Exact).then_some((vec![], confidence)),
        }
    }

    /// The method that `path` is in the Go file `fi`: `s.Far` of a variable whose type is
    /// known, or `T.Far` of a type of its package.
    pub(super) fn go_method_value(&self, fi: usize, path: &[&str], byte: usize) -> Option<Known> {
        let &[root, name] = path else { return None };
        let (owner, confidence) = match self.facts[fi].go_names.locals.at(root, byte) {
            Some(variable) => self.go_type_of(fi, variable?, MAX_STEPS)?,
            None => {
                let types = self.go_members(self.go_package_of(fi), root).into_iter();
                let mut types = types.filter(|&n| self.graph.nodes[n].kind.is_type());
                let owner = types.next().filter(|_| types.next().is_none())?;
                (owner, Confidence::Exact)
            }
        };
        match self.go_selected(fi, owner, name)? {
            Selected::Method((method, found)) => Some((method, confidence.min(found))),
            Selected::Field => None,
        }
    }

    /// The type of `value`, an expression in file `fi`.
    fn go_type_of(&self, fi: usize, value: &GoExpr, steps: usize) -> Option<Known> {
        let steps = steps.checked_sub(1)?;
        let names = &self.facts[fi].go_names;
        match value {
            GoExpr::Of(kind) => self.go_type(fi, kind),
            GoExpr::Call { name, byte } => {
                if names.locals.at(name, *byte).is_some() {
                    return None;
                }
                let own = self.go_package_of(fi);
                self.go_result(self.go_members(own, name), Confidence::Exact)
            }
            GoExpr::Selected { root, byte, name } => {
                if let Some(variable) = names.locals.at(root, *byte) {
                    let owner = self.go_type_of(fi, variable?, steps)?;
                    return self.go_method_result(fi, owner, name);
                }
                let (package, confidence) = self.go_package_named(fi, root)?;
                self.go_result(self.go_members(package, name), confidence)
            }
            GoExpr::Method { on, name } => {
                let owner = self.go_type_of(fi, names.receivers.get(on)?, steps)?;
                self.go_method_result(fi, owner, name)
            }
        }
    }

    /// The type that the method `name` of `owner` gives, called in file `fi`.
    fn go_method_result(&self, fi: usize, (owner, confidence): Known, name: &str) -> Option<Known> {
        match self.go_selected(fi, owner, name)? {
            Selected::Method((method, found)) => {
                self.go_result(vec![method], confidence.min(found))
            }
            Selected::Field => None,
        }
    }

    /// The type that a call of `called` gives: the result of a function, or the type itself
    /// in the conversion `T(x)`. Several definitions, one per system, must agree.
    fn go_result(&self, called: Vec<usize>, confidence: Confidence) -> Option<Known> {
        let results = called.into_iter().map(|node| {
            if self.graph.nodes[node].kind.is_type() {
                return Some((node, confidence));
            }
            let fi = self.file_index(node);
            let start = self.facts[fi].defs[node - self.def_nodes[fi][0]].start_byte;
            let result = self.facts[fi].go_names.results.get(&start)?;
            let (kind, found) = self.go_type(fi, result)?;
            Some((kind, confidence.min(found)))
        });
        let results: Vec<Known> = results.collect::<Option<_>>()?;
        let first = *results.first()?;
        results.iter().all(|r| r.0 == first.0).then_some(first)
    }

    /// The type called `kind` in file `fi`; `None` when it is not one of the repository.
    fn go_type(&self, fi: usize, kind: &GoType) -> Option<Known> {
        let (package, confidence) = match &kind.package {
            Some(package) => self.go_package_named(fi, package)?,
            None => {
                // A type parameter, or a type declared in the function.
                let locals = &self.facts[fi].go_names.locals;
                if locals.at(&kind.name, kind.byte).is_some() {
                    return None;
                }
                (self.go_package_of(fi), Confidence::Exact)
            }
        };
        let mut types = self.go_members(package, &kind.name);
        types.retain(|&n| self.graph.nodes[n].kind.is_type());
        match types[..] {
            [only] => Some((only, confidence)),
            _ => None,
        }
    }

    /// What `name`, written in file `fi`, selects in a value of the type `owner`: what is
    /// nearest among its own and those of the types embedded in it, level by level. `None`
    /// when nothing is found, more things at one level, or a method of an interface: any type
    /// may have it, so it goes by name.
    fn go_selected(&self, fi: usize, owner: usize, name: &str) -> Option<Selected> {
        let is_exported = name.starts_with(char::is_uppercase);
        let here = self.go_package_of(fi);
        let mut level = vec![Some((owner, Confidence::Exact))];
        let mut seen: FastSet<usize> = FastSet::default();
        // Lowered below a type we know nothing about: it may have the name.
        let mut limit = Confidence::Exact;
        while !level.is_empty() {
            let mut found = Vec::new();
            let mut deeper = Vec::new();
            let mut has_unknown = false;
            while let Some(kind) = level.pop() {
                let Some((kind, confidence)) = kind else {
                    has_unknown = true;
                    continue;
                };
                if !seen.insert(kind) {
                    continue;
                }
                let fi = self.file_index(kind);
                // Another package does not see `attach`, and may use the name for its own.
                let is_visible = is_exported || self.go_package_of(fi) == here;
                let methods = self.go_own_methods(kind, name).filter(|_| is_visible);
                found.extend(methods.map(|(n, owner)| (Some(n), confidence.min(owner))));
                let Some(members) = self.go_members_of(kind) else {
                    has_unknown = true;
                    continue;
                };
                has_unknown |= members.is_like_another;
                if is_visible && members.names.iter().any(|member| member == name) {
                    if members.is_interface {
                        return None;
                    }
                    found.push((None, confidence));
                }
                let embedded = members.embedded.iter().map(|embedded| {
                    let (kind, found) = self.go_type(fi, embedded)?;
                    Some((kind, confidence.min(found)))
                });
                // An interface has the methods of those embedded in it as its own.
                let at = if members.is_interface {
                    &mut level
                } else {
                    &mut deeper
                };
                at.extend(embedded);
            }
            match found[..] {
                [] => {}
                [(Some(method), confidence)] => {
                    return Some(Selected::Method((method, confidence.min(limit))));
                }
                [(None, Confidence::Exact)] if limit == Confidence::Exact => {
                    return Some(Selected::Field);
                }
                _ => return None,
            }
            if has_unknown {
                limit = Confidence::Inferred;
            }
            level = deeper;
        }
        None
    }

    /// The methods `name` declared on the type `kind`.
    fn go_own_methods(&self, kind: usize, name: &str) -> impl Iterator<Item = Known> {
        let named = self.names.get(name).into_iter().flatten().copied();
        let nodes = &self.graph.nodes;
        let own = named
            .filter(move |&n| nodes[n].parent == Some(kind) && nodes[n].kind == SymKind::Method);
        own.map(|n| {
            let owner = self.owner_confidence.get(&n).copied();
            (n, owner.unwrap_or(Confidence::Exact))
        })
    }

    /// What the definition of the type `kind` gives it.
    fn go_members_of(&self, kind: usize) -> Option<&GoMembers> {
        let fi = self.file_index(kind);
        let start = self.facts[fi].defs[kind - self.def_nodes[fi][0]].start_byte;
        self.facts[fi].go_names.members.get(&start)
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::EdgeKind;
    use crate::indexer::tests::{incremental_edges, links};

    fn calls(name: &str, files: &[(&str, &str)]) -> Vec<String> {
        let calls = links(name, files, &[EdgeKind::Calls]);
        // Not the functions, linked by name, nor the guesses between the methods with a name.
        let is_method = |c: &String| c.starts_with("user.go") && c.matches("::").count() > 2;
        calls
            .into_iter()
            .filter(|c| is_method(c) && !c.ends_with("ambiguous"))
            .collect()
    }

    /// Two types with the same methods, so that names alone tell nothing.
    const TYPES: &str = "package a\n\ntype C struct{ n int }\n\nfunc New() *C { return &C{} }\n\n\
        func (c *C) Add(n int) *C { return c }\n\nfunc (c *C) Run() D { return D{} }\n\n\
        type D struct{ n int }\n\nfunc (d D) Add(n int) D { return d }\n\nfunc (d D) Run() int { return 1 }\n";

    #[test]
    fn the_result_of_a_function_tells_its_methods() {
        let user = "package a\n\nfunc Chain() { New().\n\tAdd(1) }\nfunc Long() { New().Add(1).Add(2).Run().Add(3) }\n\
            func Literal() { (&D{}).Add(1) }\nfunc Made() { new(C).Add(1) }\nfunc Asserted(x any) { x.(*D).Add(1) }\n\
            func Converted(c C) { D(c).Add(1) }\n\
            func Variable() { c := New(); c.Run().Add(1) }\nfunc Parameter(d *D) { d.Add(1).Run() }\n\
            func Hidden(New func() D) { New().Add(1) }\nfunc Unknown(x []C) { x[0].Add(1) }\n";
        assert_eq!(
            calls("go-chain", &[("a.go", TYPES), ("user.go", user)]),
            [
                "user.go::Asserted calls a.go::D::Add exact",
                "user.go::Chain calls a.go::C::Add exact",
                "user.go::Converted calls a.go::D::Add exact",
                "user.go::Literal calls a.go::D::Add exact",
                "user.go::Long calls a.go::C::Add exact",
                "user.go::Long calls a.go::C::Run exact",
                "user.go::Long calls a.go::D::Add exact",
                "user.go::Made calls a.go::C::Add exact",
                "user.go::Parameter calls a.go::D::Run exact",
                "user.go::Variable calls a.go::D::Add exact",
            ]
        );
    }

    #[test]
    fn the_functions_of_other_packages_and_embedded_types_count() {
        let store = "package store\n\ntype Item[T any] struct{ *base }\n\ntype base struct{}\n\n\
            func (b *base) Add() {}\n\nfunc New[T any]() *Item[T] { return nil }\n\n\
            func Any[T any]() T { panic(1) }\n\ntype T struct{}\n\nfunc (t T) Add() {}\n\n\
            func (i *Item[T]) Get() T { panic(1) }\n";
        let user = "package app\n\nimport s \"app/store\"\nimport \"strings\"\n\nfunc Embedded() { s.New[int]().Add() }\n\
            func Parameter() { s.Any[int]().Add() }\nfunc Argument() { s.New[int]().Get().Add() }\n\
            func Outside() { strings.New().Add() }\n";
        let files = [
            ("store/store.go", store),
            (
                "strings/strings.go",
                "package strings\n\ntype S struct{}\n\nfunc New() S { return S{} }\n\nfunc (s S) Add() {}\n",
            ),
            ("user.go", user),
            ("go.mod", "module app\n"),
        ];
        assert_eq!(
            calls("go-packages", &files),
            [
                "user.go::Argument calls store/store.go::Item::Get exact",
                "user.go::Embedded calls store/store.go::base::Add exact",
            ]
        );
        // Without `go.mod` the package is only likely that one.
        assert_eq!(
            calls("go-packages-unsure", &files[..3]),
            [
                "user.go::Argument calls store/store.go::Item::Get inferred",
                "user.go::Embedded calls store/store.go::base::Add inferred",
            ]
        );
    }

    /// The calls from a function called `User` of a type `C` (from `newC()`), defined by
    /// `types` next to a `deep` with the method `Attach`, embedded in `mid`; also the guesses.
    fn calls_with_embedded(name: &str, types: &str, body: &str) -> Vec<String> {
        let source = format!(
            "package a\n\nimport \"sync\"\n\ntype deep struct{{}}\n\nfunc (d deep) Attach() {{}}\n\n\
             func (d deep) Lock() {{}}\n\ntype mid struct{{ deep }}\n\n{types}\n\n\
             func newC() *C {{ return nil }}\n"
        );
        let user = format!("package a\n\nfunc User() {{ {body} }}\n");
        let other = "package a\n\ntype Other struct{}\n\nfunc (o Other) Attach() {}\n";
        let files = [
            ("go.mod", "module app\n"),
            ("a.go", source.as_str()),
            ("other.go", other),
            ("user.go", &user),
        ];
        let calls = links(name, &files, &[EdgeKind::Calls]);
        let of_user = calls
            .iter()
            .filter_map(|c| c.strip_prefix("user.go::User calls "));
        let of_user = of_user.filter(|c| c.matches("::").count() == 2);
        of_user.map(str::to_string).collect()
    }

    #[test]
    fn a_nearer_field_hides_an_embedded_method() {
        let hidden: [(&str, &str); 4] = [
            ("field", "type C struct {\n\tmid\n\tn, Attach func()\n}"),
            (
                "type",
                "type C struct {\n\tmid\n\t*Attach\n}\n\ntype Attach struct{}",
            ),
            (
                "struct",
                "type C struct {\n\tmid\n\tS\n}\n\ntype S struct{ Attach func() }",
            ),
            ("own-field", "type C struct{ Attach func() }"),
        ];
        for (name, types) in hidden {
            let name = format!("go-hidden-{name}");
            let calls = calls_with_embedded(&name, types, "newC().Attach()");
            assert!(calls.is_empty(), "{types}: {calls:?}");
        }
        // The names of a struct inside are not those of the type.
        let types = "type C struct {\n\tmid\n\tin struct{ Attach func() }\n}";
        assert_eq!(
            calls_with_embedded("go-not-hidden", types, "newC().Attach()"),
            ["a.go::deep::Attach exact"]
        );
    }

    #[test]
    fn a_method_below_an_unknown_embedded_type_is_not_sure() {
        for (name, types) in [
            ("outside", "type C struct {\n\tsync.Mutex\n\tmid\n}"),
            ("alias", "type C struct {\n\tA\n\tmid\n}\n\ntype A = Other"),
            (
                "interface",
                "type C struct {\n\tI\n\tmid\n}\n\ntype I interface{ sync.Locker }",
            ),
            ("like", "type C struct {\n\tL\n\tmid\n}\n\ntype L Other"),
        ] {
            let name = format!("go-unknown-{name}");
            assert_eq!(
                calls_with_embedded(&name, types, "newC().Lock()"),
                ["a.go::deep::Lock inferred"],
                "{types}"
            );
        }
        // At the same level the unknown type cannot have it: the call would not compile.
        let types = "type C struct {\n\tsync.Mutex\n\tdeep\n}";
        assert_eq!(
            calls_with_embedded("go-unknown-beside", types, "newC().Lock()"),
            ["a.go::deep::Lock exact"]
        );
    }

    #[test]
    fn two_methods_at_one_level_or_an_interface_go_by_name() {
        let guesses = [
            "a.go::deep::Attach ambiguous",
            "other.go::Other::Attach ambiguous",
        ];
        for (name, types) in [
            ("two", "type C struct {\n\tdeep\n\tOther\n}"),
            ("interface", "type C interface{ Attach() }"),
            (
                "embedded",
                "type C struct {\n\tI\n\tmid\n}\n\ntype I interface{ Attach() }",
            ),
            (
                "embedded-inside",
                "type C struct {\n\tI\n\tmid\n}\n\ntype I interface{ J }\n\ntype J interface{ Attach() }",
            ),
        ] {
            let name = format!("go-by-name-{name}");
            let calls = calls_with_embedded(&name, types, "newC().Attach()");
            assert_eq!(calls, guesses, "{types}");
        }
    }

    #[test]
    fn the_only_type_with_the_method_of_an_embedded_interface_is_likely() {
        let store = "package a\n\ntype Store interface{ Load() }\n\ntype Mem struct{}\n\n\
                     func (m *Mem) Load() {}\n\ntype Server struct{ Store }\n";
        let user = "package a\n\nfunc User() { Server{Store: &Mem{}}.Load() }\n";
        assert_eq!(
            calls("go-one-store", &[("a.go", store), ("user.go", user)]),
            ["user.go::User calls a.go::Mem::Load inferred"]
        );
    }

    #[test]
    fn unexported_names_of_another_package_are_not_seen() {
        for (name, dep) in [
            ("method", "type P struct{}\n\nfunc (p P) attach() {}\n"),
            ("field", "type P struct{ attach func() }\n"),
            ("interface", "type P interface{ attach() }\n"),
        ] {
            let dep = format!("package dep\n\n{dep}");
            let types = "package a\n\nimport \"app/dep\"\n\ntype base struct{}\n\n\
                         func (b base) attach() {}\n\ntype mid struct{ base }\n\n\
                         type C struct {\n\tdep.P\n\tmid\n}\n\nfunc newC() *C { return nil }\n";
            let files = [
                ("go.mod", "module app\n"),
                ("dep/d.go", dep.as_str()),
                ("a.go", types),
                ("user.go", "package a\n\nfunc User() { newC().attach() }\n"),
            ];
            assert_eq!(
                calls(&format!("go-unexported-{name}"), &files),
                ["user.go::User calls a.go::base::attach exact"],
                "{dep}"
            );
        }
    }

    #[test]
    fn an_update_follows_the_result_of_a_function() {
        let new = |kind: &str| format!("package a\n\nfunc Make() *{kind} {{ return nil }}\n");
        let (first, second) = (new("C"), new("D"));
        let files = [
            ("a.go", TYPES),
            ("make.go", first.as_str()),
            ("user.go", "package a\n\nfunc User() { Make().Add(1) }\n"),
        ];
        let edges = incremental_edges(
            "go-incremental",
            &files,
            &[files[1], ("make.go", &second)],
            EdgeKind::Calls,
        );
        let added = |edges: &[String]| edges.iter().find(|e| e.contains("::Add")).cloned();
        assert_eq!(
            added(&edges[0]).unwrap(),
            "user.go::User calls a.go::C::Add exact"
        );
        assert_eq!(
            added(&edges[1]).unwrap(),
            "user.go::User calls a.go::D::Add exact"
        );
    }
}
