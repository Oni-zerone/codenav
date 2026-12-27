//! Where the names a JS/TS file imports are declared, followed by name through the files
//! that pass them on (barrels: `export { a } from`, `export * from`, or an import exported
//! again). Those of the aliases in Rust and Python come from `aliases`.

use std::borrow::Cow;
use std::rc::Rc;

use super::aliases::Alias;
use super::{Builder, FastMap, FastSet, Target};
use crate::extract::{IndexFacts, Ref};
use crate::js_modules::{DEFAULT, ExportSource, ImportedName, NAMESPACE};
use crate::js_values::JsRoot;
use crate::lang::Lang;

/// The places an imported name may come from: usually one, none when nothing exports it.
pub(super) struct Origins<'a>(Vec<Origin<'a>>);

struct Origin<'a> {
    /// The file (node) declaring it; `None` when it is not in the repository, or its path
    /// leads nowhere we can tell.
    file: Option<usize>,
    /// The name it has there, `NAMESPACE` for that file as a whole; `None` for a default
    /// export that does not tell one: it is taken to be the one the importing file gives it.
    name: Option<&'a str>,
}

impl<'a> Origin<'a> {
    fn outside(name: &'a str) -> Self {
        Origin {
            file: None,
            name: known_name(name),
        }
    }
}

impl<'a> Origins<'a> {
    /// Those of a name that stands for the definitions at `places`: their file and name.
    pub(super) fn declared_in(places: Vec<(usize, &'a str)>) -> Rc<Self> {
        let origins = places.into_iter().map(|(file, name)| Origin {
            file: Some(file),
            name: Some(name),
        });
        Rc::new(Origins(origins.collect()))
    }
}

impl<'a> Origins<'a> {
    /// The files declaring it, each with its name there (see `Origin::name`).
    pub(super) fn places(&self) -> impl Iterator<Item = (usize, Option<&'a str>)> {
        self.0.iter().filter_map(|o| Some((o.file?, o.name)))
    }
}

/// `local` is the name the importing file gives it.
impl Origins<'_> {
    /// Whether `file` declares it, as `name`.
    pub(super) fn are_in(&self, file: usize, name: &str, local: &str) -> bool {
        self.has(Some(file), name, local)
    }

    /// Whether what `file` calls `name` may be it: declared there, or coming from a source
    /// that is no file we know, where it has that name.
    pub(super) fn may_be(&self, file: usize, name: &str, local: &str) -> bool {
        self.are_in(file, name, local) || self.has(None, name, local)
    }

    /// Whether `file` declares it, whatever its name.
    fn include_file(&self, file: usize) -> bool {
        self.0.iter().any(|o| o.file == Some(file))
    }

    /// The names it has where it is declared.
    pub(super) fn names<'s>(&'s self, local: &'s str) -> impl Iterator<Item = &'s str> {
        self.0.iter().map(move |o| o.name.unwrap_or(local))
    }

    fn has(&self, file: Option<usize>, name: &str, local: &str) -> bool {
        let mut origins = self.0.iter();
        origins.any(|o| o.file == file && o.name.unwrap_or(local) == name)
    }
}

/// A name of a module: what an `import { name }` of that file asks for.
pub(super) type ModuleName<'a> = (usize, &'a str);

/// The statements of a file, by name.
struct Module<'a> {
    facts: &'a IndexFacts,
    imports: FastMap<&'a str, &'a ImportedName>,
    exports: FastMap<&'a str, Vec<&'a ExportSource>>,
}

/// What a module says of a name it exports.
enum Step<'a> {
    /// It is declared there, with this name (`None`: it does not tell).
    Declared(Option<&'a str>),
    /// It is `name` of the module at `path`.
    From { path: &'a str, name: &'a str },
}

impl<'a> Module<'a> {
    fn new(facts: &'a IndexFacts) -> Self {
        let mut exports: FastMap<&str, Vec<_>> = FastMap::default();
        for export in &facts.js_module.exports {
            exports
                .entry(&export.name)
                .or_default()
                .push(&export.source);
        }
        let imports = facts.js_module.imports.iter();
        Module {
            facts,
            imports: imports.map(|i| (i.local.as_str(), i)).collect(),
            exports,
        }
    }

    /// Where to look for the export `name`. As in ES modules, what a file exports by name
    /// hides what its `export *` pass on, and those never pass the default export on.
    fn steps(&self, name: &'a str) -> Vec<Step<'a>> {
        if name == NAMESPACE {
            return vec![Step::Declared(Some(name))];
        }
        if !self.facts.has_exports {
            // CommonJS or a script: the facts do not tell what it exports.
            return vec![Step::Declared(known_name(name))];
        }
        if let Some(exports) = self.exports.get(name) {
            return exports.iter().map(|source| self.step(source)).collect();
        }
        let stars = self.facts.js_module.stars.iter();
        let stars = stars.filter(|_| name != DEFAULT);
        stars.map(|path| Step::From { path, name }).collect()
    }

    fn step(&self, source: &'a ExportSource) -> Step<'a> {
        match source {
            ExportSource::From { name, path } => Step::From { path, name },
            ExportSource::Own(own) => {
                let own = own.as_deref();
                match own.and_then(|n| self.imports.get(n)) {
                    Some(import) => Step::From {
                        path: &import.path,
                        name: &import.name,
                    },
                    None => Step::Declared(own),
                }
            }
        }
    }
}

impl<'a> Builder<'a> {
    /// Fills `origins`. A name is followed once for each file it is imported from, however
    /// many files import it there.
    pub(super) fn find_origins(&mut self) {
        let files = self.facts.iter().zip(&self.file_nodes);
        let modules: FastMap<usize, Module> = files
            .filter(|(f, _)| f.lang.family() == Lang::JavaScript.family())
            .map(|(f, &node)| (node, Module::new(f)))
            .collect();
        let mut known: FastMap<ModuleName, Rc<Origins>> = FastMap::default();
        let mut origins = Vec::with_capacity(self.facts.len());
        for f in self.facts {
            let mut of_file = FastMap::default();
            // The file of `import * as ns` is the one its import edge goes to.
            let imports = f.js_module.imports.iter();
            for import in imports.filter(|i| i.name != NAMESPACE) {
                let found = match self.imported_file(f, &import.path) {
                    Some(file) => {
                        let start = (file, import.name.as_str());
                        let file_of = |f, path| self.imported_file(f, path);
                        let origins = known.entry(start);
                        Rc::clone(
                            origins.or_insert_with(|| self.origins_of(&modules, start, file_of)),
                        )
                    }
                    None => Rc::new(Origins(vec![Origin::outside(&import.name)])),
                };
                of_file.insert(import.local.as_str(), found);
            }
            origins.push(of_file);
        }
        let mut exports_used = FastMap::default();
        for f in self.facts {
            self.find_exports_used(f, &modules, &mut exports_used);
        }
        self.origins = origins;
        self.js_exports = exports_used;
    }

    /// Adds to `known` what the values of `f` need of the modules it uses as a whole or
    /// requires: `far` of `utils` for `utils.far`.
    fn find_exports_used(
        &self,
        f: &'a IndexFacts,
        modules: &FastMap<usize, Module<'a>>,
        known: &mut FastMap<ModuleName<'a>, Rc<Origins<'a>>>,
    ) {
        let module = &f.js_module;
        let imports = module.imports.iter().chain(&module.required);
        let imports: FastMap<&str, &ImportedName> =
            imports.map(|i| (i.local.as_str(), i)).collect();
        if imports.is_empty() {
            return;
        }
        let mut follow = |file: usize, name: &'a str| {
            let file_of = |f, path| self.imported_code(f, path);
            let origins = known
                .entry((file, name))
                .or_insert_with(|| self.origins_of(modules, (file, name), file_of));
            Rc::clone(origins)
        };
        for value in f.js_values.iter().filter(|v| v.root == JsRoot::Module) {
            let mut path = value.used.path.iter();
            let Some(import) = path.next().and_then(|root| imports.get(root.as_str())) else {
                continue;
            };
            let Some(file) = self.imported_code(f, &import.path) else {
                continue;
            };
            // `const a = require('./a')` is the module too.
            let as_whole = (import.name == DEFAULT).then_some((file, NAMESPACE));
            let mut names: Vec<ModuleName> = vec![(file, &import.name)];
            names.extend(as_whole);
            for next in path.map(Some).chain([None]) {
                let origins = names.iter().map(|&(file, name)| follow(file, name));
                let origins: Vec<Rc<Origins>> = origins.collect();
                let Some(next) = next else {
                    break;
                };
                let places = origins.iter().flat_map(|o| o.places());
                let wholes = places.filter(|&(_, name)| name == Some(NAMESPACE));
                names = wholes.map(|(file, _)| (file, next.as_str())).collect();
            }
        }
    }

    /// Where the import `name` of file `fi` is declared, when it has another name there:
    /// one imported with an alias, renamed by a barrel, a default export.
    pub(super) fn renamed(&self, fi: usize, name: &str) -> Option<&Origins<'a>> {
        let origins = self.origins[fi].get(name)?;
        let is_renamed = origins.names(name).any(|n| n != name);
        is_renamed.then_some(&**origins)
    }

    /// The definitions `name` may mean in file `fi`, going by names: those called so or,
    /// for a renamed import, those of the file itself and what it stands for.
    pub(super) fn defs_named(&self, fi: usize, name: &str) -> Cow<'_, [usize]> {
        let called = |name: &str| self.names.get(name).map_or(&[][..], Vec::as_slice);
        let Some(origins) = self.renamed(fi, name) else {
            return Cow::Borrowed(called(name));
        };
        let file = self.file_nodes[fi];
        let own = called(name).iter().filter(|&&n| self.node_file[n] == file);
        let mut defs: Vec<usize> = own.copied().collect();
        for original in origins.names(name) {
            defs.extend(
                called(original)
                    .iter()
                    .filter(|&&n| match self.node_file[n] {
                        f if f == file => origins.are_in(f, original, name),
                        f => origins.may_be(f, original, name),
                    }),
            );
        }
        defs.sort_unstable();
        defs.dedup();
        Cow::Owned(defs)
    }

    /// Whether `name`, the first of `r`, is a local one that hides an import called so: it
    /// is some value, not that module, class or object. An `import type` has no value to hide.
    pub(super) fn hides_import(&self, fi: usize, r: &Ref, name: &str) -> bool {
        let f = self.facts[fi];
        let mut imports = f.js_module.imports.iter();
        f.is_local(r) && imports.any(|i| i.local == name && !i.is_type)
    }

    /// `defs_named` for the reference `r`: a member (`x.f()`) or a local binding with the
    /// name of an import is not that import. `alias` is the one it starts with, in
    /// Rust and Python.
    pub(super) fn defs_meant(
        &self,
        fi: usize,
        r: &'a Ref,
        alias: Option<&Alias>,
    ) -> Cow<'_, [usize]> {
        let is_js = self.facts[fi].lang.family() == Lang::JavaScript.family();
        match alias {
            Some(alias) if r.qualifier.is_none() => {
                return Cow::Owned(self.defs_of_alias(fi, &r.name, alias));
            }
            _ if r.qualifier.is_some() || !is_js => {
                return Cow::Borrowed(self.names.get(&r.name).map_or(&[][..], Vec::as_slice));
            }
            _ => {}
        }
        let defs = self.defs_named(fi, &r.name);
        let is_other = match &defs {
            Cow::Owned(_) => self.facts[fi].is_shadowed(r),
            Cow::Borrowed(_) => self.hides_import(fi, r, &r.name),
        };
        if !is_other {
            return defs;
        }
        let mut own = defs.into_owned();
        own.retain(|&n| self.node_file[n] == self.file_nodes[fi]);
        Cow::Owned(own)
    }

    /// Whether `name`, the one of `r` or its qualifier, is that of a type in file `fi`.
    pub(super) fn names_a_type(&self, fi: usize, r: &Ref, name: &str) -> bool {
        match self.renamed(fi, name) {
            Some(_) if self.facts[fi].is_shadowed(r) => false,
            Some(origins) => origins.names(name).any(|n| self.type_names.contains(n)),
            None => self.type_names.contains(name),
        }
    }

    /// Those of `candidates` that are members of the import `name` with these `origins`.
    /// `members_of` gives those of a type or module, by its name.
    pub(super) fn members_of_import(
        &self,
        name: &str,
        origins: &Origins,
        candidates: &[usize],
        members_of: impl Fn(&str) -> Vec<usize>,
    ) -> Vec<usize> {
        let of_module = |&n: &usize| {
            let file = self.node_file[n];
            self.graph.nodes[n].parent == Some(file) && origins.are_in(file, NAMESPACE, name)
        };
        let mut members: Vec<usize> = candidates.iter().copied().filter(of_module).collect();
        if !members.is_empty() {
            return members;
        }
        // The name given here may be that of the module it is from, or a type of its own.
        // Of any module when we cannot tell what it is: a namespace passing names on.
        members = members_of(name);
        if self.are_defined(origins, name) {
            members.retain(|&n| origins.include_file(self.node_file[n]));
        }
        members.extend(origins.names(name).flat_map(members_of));
        members.sort_unstable();
        members.dedup();
        members
    }

    /// Whether the import `name` with these `origins` only stands for symbols of the graph.
    fn are_defined(&self, origins: &Origins, name: &str) -> bool {
        origins.0.iter().all(|o| {
            let defs = self.names.get(o.name.unwrap_or(name));
            let mut defs = defs.into_iter().flatten();
            defs.any(|&n| Some(self.node_file[n]) == o.file)
        })
    }

    /// Whether file `fi` imports what `file` calls `original` from that file itself, under
    /// the alias `name`.
    pub(super) fn imports_alias_from(
        &self,
        fi: usize,
        name: &str,
        file: usize,
        original: &str,
    ) -> bool {
        let f = self.facts[fi];
        let mut imports = f.js_module.imports.iter();
        imports.any(|i| {
            i.local == name
                && i.name == original
                && name != original
                && self.imported_file(f, &i.path) == Some(file)
        })
    }

    /// The repository file that `path` is in an import of the JS/TS file `f`.
    pub(super) fn imported_file(&self, f: &'a IndexFacts, path: &'a str) -> Option<usize> {
        let targets = self.resolve_js_import(&f.path, path);
        targets.iter().find_map(|t| match *t {
            Target::File(n) => Some(n),
            Target::External(_) => None,
        })
    }

    /// `imported_file`, but not the `Logo.js` next to the `Logo.svg` that `path` names: in
    /// `./Logo.svg` the extension is that of the file, in `./a.js` and `./a.service` not.
    /// `styles.css.ts` does stand for `./styles.css`.
    pub(super) fn imported_code(&self, f: &'a IndexFacts, path: &'a str) -> Option<usize> {
        let file = self.imported_file(f, path)?;
        // `./Logo.svg?react`
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let name = path.rsplit('/').next().unwrap_or(path);
        let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
        let is_other = OTHER_FILES
            .iter()
            .any(|e| e.eq_ignore_ascii_case(extension));
        let mut found = self.graph.nodes[file].file.split('/');
        (!is_other || found.any(|part| part.starts_with(name))).then_some(file)
    }

    /// Follows `start` to the files declaring it, through the paths as `file_of` reads them.
    /// Modules exporting each other are visited once.
    fn origins_of(
        &self,
        modules: &FastMap<usize, Module<'a>>,
        start: ModuleName<'a>,
        file_of: impl Fn(&'a IndexFacts, &'a str) -> Option<usize>,
    ) -> Rc<Origins<'a>> {
        let mut found = Vec::new();
        let mut seen: FastSet<ModuleName> = FastSet::default();
        let mut todo = vec![start];
        while let Some((file, name)) = todo.pop() {
            if !seen.insert((file, name)) {
                continue;
            }
            let Some(module) = modules.get(&file) else {
                continue;
            };
            for step in module.steps(name) {
                match step {
                    Step::Declared(name) => found.push(Origin {
                        file: Some(file),
                        name,
                    }),
                    Step::From { path, name } => match file_of(module.facts, path) {
                        Some(file) => todo.push((file, name)),
                        None => found.push(Origin::outside(name)),
                    },
                }
            }
        }
        // One of several `export *` may lead outside: it says nothing of a name found here.
        if found.iter().any(|o| o.file.is_some()) {
            found.retain(|o| o.file.is_some());
        }
        Rc::new(Origins(found))
    }
}

/// Extensions of files, imported through a bundler or not, that are not JS/TS: they are not
/// in the graph.
const OTHER_FILES: &[&str] = &[
    "css", "scss", "sass", "less", "styl", "pcss", "svg", "png", "jpg", "jpeg", "gif", "webp",
    "avif", "ico", "bmp", "woff", "woff2", "ttf", "otf", "eot", "mp3", "mp4", "webm", "ogg", "wav",
    "pdf", "json", "json5", "jsonc", "yaml", "yml", "toml", "csv", "xml", "html", "md", "mdx",
    "txt", "graphql", "gql", "wasm", "glsl", "wgsl", "vue", "svelte", "astro",
];

/// The name of what a file or package exports as `name`, as far as that tells it: a default
/// export has any.
fn known_name(name: &str) -> Option<&str> {
    (name != DEFAULT).then_some(name)
}
