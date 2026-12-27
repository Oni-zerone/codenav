//! What a name used as a value stands for in JS/TS: something of its own file, an import
//! followed by name through the files that pass it on, or a method of a value with a known
//! type. Unlike a call, never a namesake that the file does not import.

use super::{Builder, FastMap, FastSet};
use crate::graph::{Confidence, SymKind};
use crate::js_modules::{DEFAULT, ImportedName};
use crate::js_values::{JsRoot, JsValue};

/// The definitions a name may be (a file, for a namespace), and how sure that is.
type Found = (Vec<usize>, Confidence);

/// What tells the names of a file: those it imports, those only a part of it sees.
#[derive(Default)]
pub(super) struct JsImports<'a> {
    /// file index -> name -> the import, or the `require`, giving it.
    by_name: Vec<FastMap<&'a str, (&'a ImportedName, bool)>>,
    /// The definitions in a function or a block (see `IndexFacts::inner_defs`).
    inner_defs: FastSet<usize>,
    /// The files with a syntax error, or in a dialect we do not read (Flow).
    broken_files: FastSet<usize>,
}

impl<'a> Builder<'a> {
    pub(super) fn find_js_imports(&mut self) {
        let of_file = |module: &'a crate::js_modules::JsModule| {
            let required = module.required.iter().map(|i| (i, true));
            // An `import type` is not of a value.
            let imports = module.imports.iter().filter(|i| !i.is_type);
            required
                .chain(imports.map(|i| (i, false)))
                .map(|(i, is_required)| (i.local.as_str(), (i, is_required)))
                .collect()
        };
        let by_name = self.facts.iter().map(|f| of_file(&f.js_module));
        self.js_imports_by_name.by_name = by_name.collect();
        let names = &mut self.js_imports_by_name;
        for (fi, f) in self.facts.iter().enumerate() {
            let defs = f.defs.iter().zip(&self.def_nodes[fi]);
            let inner = defs.filter(|(d, _)| f.inner_defs.contains(&d.start_byte));
            names.inner_defs.extend(inner.map(|(_, &node)| node));
            if f.has_errors {
                names.broken_files.insert(self.file_nodes[fi]);
            }
        }
    }

    /// Whether file `fi` imports something as `name`.
    pub(super) fn is_js_import(&self, fi: usize, name: &str) -> bool {
        self.js_imports_by_name.by_name[fi].contains_key(name)
    }

    /// The functions, methods, classes and enums that `value`, in `scope` of file `fi`, may
    /// be, and how sure that is. None for what it calls; in `far.bind` it is `far`.
    pub(super) fn js_value(&self, fi: usize, scope: usize, value: &'a JsValue) -> Found {
        let mut path = value.used.path.iter().map(String::as_str);
        let Some(root) = path.next() else {
            return (Vec::new(), Confidence::Exact);
        };
        let (mut found, mut confidence) = match &value.root {
            JsRoot::Local(start) => {
                let defs = &self.facts[fi].defs;
                let at = defs.binary_search_by_key(start, |d| d.start_byte).ok();
                let defined = at.map(|di| self.def_nodes[fi][di]);
                (defined.into_iter().collect(), Confidence::Exact)
            }
            JsRoot::Typed(types) => {
                let method = path.next().unwrap_or("");
                return self.js_method_of(fi, scope, types, method);
            }
            JsRoot::Module => self.js_named(fi, scope, root),
        };
        let kind = |n: usize| self.graph.nodes[n].kind;
        let mut is_whole = true;
        for name in path {
            if found
                .iter()
                .any(|&n| kind(n).is_callable() && !kind(n).is_type())
            {
                is_whole = false;
                break;
            }
            let mut members = Vec::new();
            for owner in found {
                let (more, known) = self.js_member(owner, name);
                members.extend(more);
                confidence = confidence.min(known);
            }
            found = members;
        }
        let is_called = is_whole && value.used.is_called;
        found.retain(|&n| match kind(n) {
            SymKind::Function | SymKind::Method => !is_called,
            // Not an interface or a type of that name.
            SymKind::Class | SymKind::Enum => !is_called && is_whole,
            _ => false,
        });
        found.sort_unstable();
        found.dedup();
        (found, confidence)
    }

    /// What `name` is in `scope` of file `fi`, where nothing defined in a function or a block
    /// around has it: something of a namespace around, an import, a definition of the top level.
    fn js_named(&self, fi: usize, scope: usize, name: &'a str) -> Found {
        let file = self.file_nodes[fi];
        let nodes = &self.graph.nodes;
        let own = self.names.get(name).into_iter().flatten().copied();
        let own: Vec<usize> = own
            .filter(|&n| self.node_file[n] == file && is_js_value(nodes[n].kind))
            .collect();
        let start = |n: usize| self.def_ranges.get(&n).map_or(0, |&(start, _)| start);
        // Those of a function or a block have their own binding: this is not in it.
        let around = |n: &usize| {
            let parent = nodes[*n].parent;
            parent.filter(|&p| nodes[p].kind == SymKind::Module && self.is_within(scope, p))
        };
        if let Some(innermost) = own.iter().filter_map(around).max_by_key(|&p| start(p)) {
            let of_it = |n: &usize| nodes[*n].parent == Some(innermost);
            return (own.into_iter().filter(of_it).collect(), Confidence::Exact);
        }
        if let Some(&(import, is_required)) = self.js_imports_by_name.by_name[fi].get(name) {
            return self.js_import(fi, import, is_required);
        }
        self.js_top_level(own.into_iter(), file)
    }

    /// Those of `named` defined at the top level of `file`: not in a callback without a name,
    /// which leaves them the file as parent. With a syntax error the blocks may end too early
    /// or too late: failing others they may be meant.
    fn js_top_level(&self, named: impl Iterator<Item = usize>, file: usize) -> Found {
        let names = &self.js_imports_by_name;
        let nodes = &self.graph.nodes;
        let named = named.filter(|&n| nodes[n].parent == Some(file) && is_js_value(nodes[n].kind));
        let (inner, top): (Vec<usize>, Vec<usize>) =
            named.partition(|n| names.inner_defs.contains(n));
        if top.is_empty() && names.broken_files.contains(&file) {
            return (inner, Confidence::Inferred);
        }
        (top, Confidence::Exact)
    }

    fn js_import(&self, fi: usize, import: &'a ImportedName, is_required: bool) -> Found {
        let Some(file) = self.imported_code(self.facts[fi], &import.path) else {
            return (Vec::new(), Confidence::Exact);
        };
        let (mut found, mut confidence) = self.js_export(file, &import.name, &import.local);
        if is_required {
            // The facts do not tell what a CommonJS module exports: `module.exports = far`
            // or an object with some of its functions.
            confidence = confidence.min(Confidence::Inferred);
            if import.name == DEFAULT {
                found.push(file);
            }
        }
        (found, confidence)
    }

    /// What `file` exports as `name`, and the importing one calls `local`.
    fn js_export(&self, file: usize, name: &'a str, local: &str) -> Found {
        let mut found = Vec::new();
        let mut confidence = Confidence::Exact;
        let origins = self.js_exports.get(&(file, name));
        for (file, original) in origins.iter().flat_map(|o| o.places()) {
            if original == Some(crate::js_modules::NAMESPACE) {
                found.push(file);
                continue;
            }
            if original.is_none() {
                // A default export that may be another thing than what is called so there.
                confidence = Confidence::Inferred;
            }
            let named = self.names.get(original.unwrap_or(local));
            let (named, known) = self.js_top_level(named.into_iter().flatten().copied(), file);
            confidence = confidence.min(known);
            found.extend(named);
        }
        (found, confidence)
    }

    /// The member `name` of `owner`: an export of a file, what a namespace declares, a static
    /// method of a class.
    fn js_member(&self, owner: usize, name: &'a str) -> Found {
        match self.graph.nodes[owner].kind {
            SymKind::File => self.js_export(owner, name, name),
            SymKind::Module => {
                let named = self.names.get(name).into_iter().flatten().copied();
                let members = named.filter(|&n| {
                    let node = &self.graph.nodes[n];
                    node.parent == Some(owner) && is_js_value(node.kind)
                });
                (members.collect(), Confidence::Exact)
            }
            SymKind::Class => self.js_method(&[owner], name, true),
            _ => (Vec::new(), Confidence::Exact),
        }
    }

    /// The method `name` of a value of one of the `types`, as called in `scope`.
    fn js_method_of(&self, fi: usize, scope: usize, types: &[String], name: &'a str) -> Found {
        let named = types.iter();
        let mut types: Vec<usize> = named
            .flat_map(|t| self.types_called(fi, scope, t))
            .collect();
        types.sort_unstable();
        types.dedup();
        let (found, confidence) = self.js_method(&types, name, false);
        (found, confidence.min(Confidence::Inferred))
    }

    /// The methods called `name` declared in `owner` that reading that member gives: not
    /// what sets it.
    pub(super) fn js_methods_in(&self, owner: usize, name: &str, is_static: bool) -> Vec<usize> {
        let named = self.names.get(name).into_iter().flatten().copied();
        let is_meant = |n: usize| {
            let node = &self.graph.nodes[n];
            node.kind == SymKind::Method && node.parent == Some(owner) && {
                let modifiers = modifiers(&node.signature);
                modifiers.contains(&"static") == is_static && !modifiers.contains(&"set")
            }
        };
        named.filter(|&n| is_meant(n)).collect()
    }
}

/// Whether a definition of this kind can be the value of a name, or what a path goes through.
fn is_js_value(kind: SymKind) -> bool {
    matches!(
        kind,
        SymKind::Function | SymKind::Class | SymKind::Enum | SymKind::Module
    )
}

/// The words before the name of a method: `["static", "async"]` of `static async far()`.
fn modifiers(signature: &str) -> Vec<&str> {
    let head = signature.split(['(', '<', '[', ':']).next().unwrap_or("");
    let mut words: Vec<&str> = head.split_whitespace().collect();
    words.pop();
    words
}

#[cfg(test)]
mod tests {
    use super::modifiers;

    #[test]
    fn the_words_before_the_name_of_a_method() {
        assert_eq!(modifiers("static async far(a: B)"), ["static", "async"]);
        assert_eq!(modifiers("set far(v)"), ["set"]);
        assert_eq!(modifiers("set(k, v)"), Vec::<&str>::new());
        assert_eq!(modifiers("static<T>(a: T)"), Vec::<&str>::new());
    }
}
