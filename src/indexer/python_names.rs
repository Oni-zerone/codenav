//! What an imported name stands for in Python, followed by name through the modules that
//! import it from another one (`from .impl import far` in an `__init__.py`).

use super::{Builder, FastMap, FastSet, join, parent_dir};
use crate::graph::SymKind;
use crate::lang::Lang;
use crate::python_scopes::{Imported, PythonImport};

#[derive(Default)]
pub(super) struct PythonModules<'a> {
    /// file -> its index in the facts and what it imports outside functions and classes
    imports: FastMap<usize, (usize, Vec<&'a PythonImport>)>,
    /// Every name given to something with another one.
    aliases: FastSet<&'a str>,
}

impl<'a> Builder<'a> {
    pub(super) fn find_python_modules(&mut self) {
        let mut modules = PythonModules::default();
        for (fi, f) in self.facts.iter().enumerate() {
            if f.lang != Lang::Python {
                continue;
            }
            let imports = &f.python_names.imports;
            let aliases = imports.iter().filter(|i| i.is_alias());
            modules.aliases.extend(aliases.map(|i| i.name.as_str()));
            let of_module = imports.iter().filter(|i| i.of_module).collect();
            modules.imports.insert(self.file_nodes[fi], (fi, of_module));
        }
        self.python = modules;
    }

    /// Whether some import of the repository gives this name to something with another one.
    pub(super) fn is_python_alias(&self, name: &str) -> bool {
        self.python.aliases.contains(name)
    }

    /// The file of the module `path`, as imported by file `fi`.
    fn python_module(&self, fi: usize, path: &str) -> Option<usize> {
        let file = &self.facts[fi].path;
        let dots = path.chars().take_while(|&c| c == '.').count();
        let name = path[dots..].replace('.', "/");
        let found = if dots == 0 {
            let whole = self.stems.get(&name).copied();
            whole.or_else(|| self.best_suffix_match(&name, file))
        } else {
            let mut dir = parent_dir(file);
            for _ in 1..dots {
                dir = parent_dir(&dir);
            }
            let path = if name.is_empty() {
                dir
            } else {
                join(&dir, &name)
            };
            self.stems.get(&path).copied()
        };
        found.filter(|&n| self.lang_of_node[n] == Lang::Python)
    }

    /// The nodes that `import` of file `fi` brings: the file of a module, a definition.
    /// None when they are not in the repository.
    pub(super) fn python_import(&self, fi: usize, import: &'a PythonImport) -> Vec<usize> {
        self.follow_python_import(fi, import, &mut FastSet::default())
    }

    fn follow_python_import(
        &self,
        fi: usize,
        import: &'a PythonImport,
        seen: &mut FastSet<(usize, &'a str)>,
    ) -> Vec<usize> {
        let module = self.python_module(fi, &import.module);
        let Imported::Member(member) = &import.what else {
            return module.into_iter().collect();
        };
        let found = module.map_or(Vec::new(), |m| self.python_members(m, member, seen));
        if !found.is_empty() {
            return found;
        }
        // `from pkg import mod`
        let separator = if import.module.ends_with('.') {
            ""
        } else {
            "."
        };
        let submodule = format!("{}{separator}{member}", import.module);
        self.python_module(fi, &submodule).into_iter().collect()
    }

    /// What the module `file` calls `name`: its own definitions and what it imports so, else
    /// a module of the package it is.
    pub(super) fn python_member(&self, file: usize, name: &'a str) -> Vec<usize> {
        self.python_members(file, name, &mut FastSet::default())
    }

    fn python_members(
        &self,
        file: usize,
        name: &'a str,
        seen: &mut FastSet<(usize, &'a str)>,
    ) -> Vec<usize> {
        if !seen.insert((file, name)) {
            return Vec::new();
        }
        let named = self.names.get(name).into_iter().flatten().copied();
        let mut found: Vec<usize> = named
            .filter(|&n| self.graph.nodes[n].parent == Some(file))
            .collect();
        let Some((fi, imports)) = self.python.imports.get(&file) else {
            return found;
        };
        for import in imports.iter().filter(|i| i.name == name) {
            found.extend(self.follow_python_import(*fi, import, seen));
        }
        if found.is_empty() {
            for import in imports.iter().filter(|i| i.what == Imported::All) {
                if let Some(module) = self.python_module(*fi, &import.module) {
                    found.extend(self.python_members(module, name, seen));
                }
            }
        }
        if found.is_empty() && self.graph.nodes[file].name == "__init__.py" {
            found.extend(self.python_module(*fi, &format!(".{name}")));
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The members called `name` of `owner`, a module or a class.
    pub(super) fn python_member_of(&self, owner: usize, name: &'a str) -> Vec<usize> {
        let kind = self.graph.nodes[owner].kind;
        if kind == SymKind::File {
            return self.python_member(owner, name);
        }
        let named = self.names.get(name).into_iter().flatten().copied();
        named
            .filter(|&n| kind.is_type() && self.graph.nodes[n].parent == Some(owner))
            .collect()
    }
}
