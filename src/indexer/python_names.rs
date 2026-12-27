//! What an imported name stands for in Python, followed by name through the modules that
//! import it from another one (`from .impl import far` in an `__init__.py`).

use super::{Builder, FastMap, FastSet, join, parent_dir};
use crate::graph::{Confidence, SymKind};
use crate::lang::Lang;
use crate::python_scopes::{Imported, PythonImport};
use crate::python_values::{PythonRoot, PythonValue};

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

    /// The functions, methods and classes that `value`, in `scope` of file `fi`, may be, and
    /// how sure that is. None for what it calls; in `far.cache` it is `far`.
    pub(super) fn python_value(
        &self,
        fi: usize,
        scope: usize,
        value: &'a PythonValue,
    ) -> (Vec<usize>, Confidence) {
        let mut confidence = match value.is_sure {
            true => Confidence::Exact,
            false => Confidence::Inferred,
        };
        let mut path = value.used.path.iter().map(String::as_str);
        let Some(root) = path.next() else {
            return (Vec::new(), confidence);
        };
        let mut found: Vec<usize> = match &value.root {
            PythonRoot::Instance => {
                let method = path.next().unwrap_or("");
                let (methods, known) = self.python_method_of_self(scope, method);
                confidence = confidence.min(known);
                methods
            }
            PythonRoot::Defined(starts) => {
                let defs = &self.facts[fi].defs;
                let at = |start| defs.binary_search_by_key(start, |d| d.start_byte).ok();
                let defined = starts.iter().filter_map(at);
                defined.map(|di| self.def_nodes[fi][di]).collect()
            }
            PythonRoot::Imported(imports) => {
                let imports = imports
                    .iter()
                    .map(|&i| &self.facts[fi].python_names.imports[i]);
                let ours = imports.filter(|i| self.is_python_module_ours(fi, &i.module));
                ours.flat_map(|i| self.python_import(fi, i)).collect()
            }
            PythonRoot::Module => self.python_member(self.file_nodes[fi], root),
        };
        let kind = |n: usize| self.graph.nodes[n].kind;
        let is_function = |n: usize| matches!(kind(n), SymKind::Function | SymKind::Method);
        let mut is_whole = true;
        for name in path {
            if found.iter().any(|&n| is_function(n)) {
                is_whole = false;
                break;
            }
            let members = found.iter();
            found = members
                .flat_map(|&n| self.python_attribute_of(n, name))
                .collect();
        }
        let is_called = is_whole && value.used.is_called;
        found.retain(|&n| !is_called && (is_function(n) || (is_whole && kind(n).is_type())));
        found.sort_unstable();
        found.dedup();
        (found, confidence)
    }

    /// Whether the module `path`, as imported by file `fi`, can be the file of the repository
    /// that `python_module` finds for it: `logging` is not `pkg/utils/logging.py`, which is
    /// `pkg.utils.logging` for whoever imports it.
    fn is_python_module_ours(&self, fi: usize, path: &str) -> bool {
        // A directory without an `__init__.py` is not a file.
        let Some(module) = self.python_module(fi, path) else {
            return true;
        };
        let file = &self.graph.nodes[module].file;
        let mut root = parent_dir(file);
        if self.graph.nodes[module].name == "__init__.py" {
            root = parent_dir(&root);
        }
        for _ in path.matches('.') {
            root = parent_dir(&root);
        }
        path.starts_with('.')
            || root.is_empty()
            || !self.file_by_path.contains_key(&join(&root, "__init__.py"))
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

    /// `python_member_of` for reading `name`: of a property, only what gets it.
    pub(super) fn python_attribute_of(&self, owner: usize, name: &'a str) -> Vec<usize> {
        let mut members = self.python_member_of(owner, name);
        members.retain(|n| {
            let file = self.file_nodes.binary_search(&self.node_file[*n]);
            let accessors = file.map(|fi| &self.facts[fi].python_names.accessors);
            let start = self.def_ranges.get(n).map(|&(start, _)| start);
            !accessors.is_ok_and(|a| start.is_some_and(|start| a.contains(&start)))
        });
        members
    }
}
