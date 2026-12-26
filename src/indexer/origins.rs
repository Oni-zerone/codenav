//! Where the names a JS/TS file imports are declared, followed by name through the files
//! that pass them on (barrels: `export { a } from`, `export * from`, or an import exported
//! again).

use std::rc::Rc;

use super::{Builder, FastMap, FastSet, Target};
use crate::extract::IndexFacts;
use crate::js_modules::{DEFAULT, ExportSource, ImportedName};
use crate::lang::Lang;

/// The places an imported name may come from: usually one, none when nothing exports it.
pub(super) struct Origins<'a>(Vec<Origin<'a>>);

struct Origin<'a> {
    /// The file (node) declaring it; `None` when it is not in the repository, or its path
    /// leads nowhere we can tell.
    file: Option<usize>,
    /// The name it has there; `None` for a default export that does not tell one.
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

impl Origins<'_> {
    /// Whether `file` declares it, as `name`.
    pub(super) fn are_in(&self, file: usize, name: &str) -> bool {
        self.has(Some(file), name)
    }

    /// Whether it comes from a source that is no file we know, where it is called `name`.
    pub(super) fn are_outside(&self, name: &str) -> bool {
        self.has(None, name)
    }

    fn has(&self, file: Option<usize>, name: &str) -> bool {
        let mut origins = self.0.iter();
        origins.any(|o| o.file == file && o.name.is_none_or(|n| n == name))
    }
}

/// A name of a module: what an `import { name }` of that file asks for.
type ModuleName<'a> = (usize, &'a str);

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
            for import in &f.js_module.imports {
                let found = match self.imported_file(f, &import.path) {
                    Some(file) => Rc::clone(
                        known
                            .entry((file, &import.name))
                            .or_insert_with(|| self.origins_of(&modules, (file, &import.name))),
                    ),
                    None => Rc::new(Origins(vec![Origin::outside(&import.name)])),
                };
                of_file.insert(import.local.as_str(), found);
            }
            origins.push(of_file);
        }
        self.origins = origins;
    }

    /// The repository file that `path` is in an import of the JS/TS file `f`.
    fn imported_file(&self, f: &'a IndexFacts, path: &'a str) -> Option<usize> {
        let targets = self.resolve_js_import(&f.path, path);
        targets.iter().find_map(|t| match *t {
            Target::File(n) => Some(n),
            Target::External(_) => None,
        })
    }

    /// Follows `start` to the files declaring it. Modules exporting each other are visited
    /// once.
    fn origins_of(
        &self,
        modules: &FastMap<usize, Module<'a>>,
        start: ModuleName<'a>,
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
                    Step::From { path, name } => match self.imported_file(module.facts, path) {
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

/// The name of what a file or package exports as `name`, as far as that tells it: a default
/// export has any.
fn known_name(name: &str) -> Option<&str> {
    (name != DEFAULT).then_some(name)
}
