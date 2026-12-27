//! The Go packages of the repository: the files of each, and what the imports of a file and
//! its names mean.

use super::{Builder, FastMap, join};
use crate::graph::{Confidence, SymKind};
use crate::lang::Lang;

#[derive(Default)]
pub(super) struct GoPackages<'a> {
    /// directory -> its files (nodes) and the package each is of
    files: FastMap<&'a str, Vec<(usize, &'a str)>>,
}

/// A package of the repository: a directory and the name its files give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct GoPackage<'a> {
    dir: &'a str,
    name: &'a str,
}

impl<'a> Builder<'a> {
    pub(super) fn find_go_packages(&mut self) {
        for (fi, f) in self.facts.iter().enumerate() {
            if f.lang == Lang::Go {
                let package = f.go_names.package.as_str();
                let files = self.go.files.entry(dir_of(&f.path)).or_default();
                files.push((self.file_nodes[fi], package));
            }
        }
    }

    /// The package of the Go file `fi`.
    pub(super) fn go_package_of(&self, fi: usize) -> GoPackage<'a> {
        let f = self.facts[fi];
        GoPackage {
            dir: dir_of(&f.path),
            name: &f.go_names.package,
        }
    }

    /// The package that file `fi` calls `name`, and how sure that is.
    pub(super) fn go_package_named(
        &self,
        fi: usize,
        name: &str,
    ) -> Option<(GoPackage<'a>, Confidence)> {
        let imports = self.facts[fi].go_names.imports.iter();
        let mut found = imports.filter_map(|import| {
            let given = import.name.as_deref();
            if given.is_some_and(|given| given != name) {
                return None;
            }
            let (package, confidence) = self.go_import(&import.path)?;
            (given.is_some() || package.name == name).then_some((package, confidence))
        });
        found.next()
    }

    /// The package at the import `path`. Surely that one when a `go.mod` tells the path of
    /// the repository; else the only one whose directory ends the path.
    fn go_import(&self, path: &str) -> Option<(GoPackage<'a>, Confidence)> {
        let (dir, confidence) = if self.go_modules.is_empty() {
            let segments: Vec<&str> = path.split('/').collect();
            // Not for the whole path: `log` is that of the standard library.
            let mut suffixes = (1..segments.len()).map(|k| segments[k..].join("/"));
            let dir = suffixes.find(|dir| self.go.files.contains_key(dir.as_str()))?;
            (dir, Confidence::Inferred)
        } else {
            let mut modules = self.go_modules.iter().filter_map(|(module, dir)| {
                let rest = path.strip_prefix(module.as_str())?;
                let is_whole = rest.is_empty() || rest.starts_with('/');
                is_whole.then(|| (module.len(), join(dir, rest.trim_start_matches('/'))))
            });
            let first = modules.next()?;
            let (_, dir) = modules.fold(first, |a, b| if b.0 > a.0 { b } else { a });
            (dir.trim_end_matches('/').to_string(), Confidence::Exact)
        };
        let (&dir, files) = self.go.files.get_key_value(dir.as_str())?;
        // Next to it there may be its tests, of another package, and a generator that is a
        // program of its own (`//go:build ignore`).
        let names = files.iter().map(|&(_, name)| name);
        let mut names = names.filter(|name| !name.ends_with("_test"));
        let first = names.next()?;
        let name = match first {
            "main" => names.find(|&name| name != "main").unwrap_or(first),
            _ => first,
        };
        Some((GoPackage { dir, name }, confidence))
    }

    /// The definitions called `name` at the top level of `package`.
    pub(super) fn go_members(&self, package: GoPackage, name: &str) -> Vec<usize> {
        let files = self
            .go
            .files
            .get(package.dir)
            .map_or(&[][..], Vec::as_slice);
        let named = self.names.get(name).into_iter().flatten().copied();
        named
            .filter(|&n| {
                let parent = self.graph.nodes[n].parent;
                parent.is_some_and(|p| files.contains(&(p, package.name)))
            })
            .collect()
    }

    /// The definitions that `accept` takes among those the Go name `path` in file `fi` means:
    /// constants, variables and functions of a package.
    pub(super) fn go_value(
        &self,
        fi: usize,
        path: &[&str],
        accept: impl Fn(SymKind) -> bool,
    ) -> (Vec<usize>, Confidence) {
        let accepted = |package, name| -> Vec<usize> {
            let mut members = self.go_members(package, name);
            members.retain(|&n| accept(self.graph.nodes[n].kind));
            members
        };
        if let [package, name] = path
            && let Some((package, confidence)) = self.go_package_named(fi, package)
        {
            return (accepted(package, name), confidence);
        }
        let own = accepted(self.go_package_of(fi), path[0]);
        if !own.is_empty() {
            // One per system, each in a file of its own: here it is that of this file.
            let file = self.file_nodes[fi];
            let here = own.iter().find(|&&n| self.node_file[n] == file);
            return (here.map_or(own.clone(), |&n| vec![n]), Confidence::Exact);
        }
        let imports = self.facts[fi].go_names.imports.iter();
        let mut dotted = imports.filter(|i| i.name.as_deref() == Some("."));
        let found = dotted.find_map(|import| {
            let (package, confidence) = self.go_import(&import.path)?;
            let found = accepted(package, path[0]);
            (!found.is_empty()).then_some((found, confidence))
        });
        found.unwrap_or((Vec::new(), Confidence::Exact))
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}
