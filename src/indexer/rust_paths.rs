//! What a path means in Rust code (`limits::MAX`, `Kind::B`, `f` after `use m::far as f`),
//! followed through the modules, the `use` declarations and the re-exports of the
//! repository. Nothing is guessed: a path that leads nowhere we can tell means nothing.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::{Builder, FastMap, FastSet, crate_root, join, normalize, parent_dir};
use crate::graph::SymKind;
use crate::lang::Lang;
use crate::rust_names::RustUse;

/// `use` declarations followed one inside the other, or steps of one search, after which it
/// is given up.
const MAX_DEPTH: usize = 16;
const MAX_STEPS: usize = 2_000;

type Asked<'a> = (usize, &'a str, bool);

/// What a path may mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Item {
    /// A definition, or the file of a module.
    Node(usize),
    /// A variant of the enum at this node.
    Variant(usize),
}

impl Item {
    fn node(self) -> Option<usize> {
        match self {
            Item::Node(node) => Some(node),
            Item::Variant(_) => None,
        }
    }
}

#[derive(Default)]
pub(super) struct RustModules<'a> {
    /// module (a file, or the definition of an inline `mod`) -> its `use` declarations
    uses: FastMap<usize, Vec<&'a RustUse>>,
    /// file -> the modules with a `mod name;` for it
    parents: FastMap<usize, Vec<usize>>,
    /// definition of a `mod name;` -> its file, if it is in the repository
    files: FastMap<usize, Option<usize>>,
    /// The members of `impl` blocks and traits: not names of the module around.
    members: FastSet<usize>,
    /// enum -> its variants
    variants: FastMap<usize, &'a [String]>,
    /// The names of all of them.
    variant_names: FastSet<&'a str>,
    /// Every name given by a `use … as name`.
    aliases: FastSet<&'a str>,
    /// (module, name, also its private ones) -> `module_items`
    known: RefCell<FastMap<Asked<'a>, Rc<Vec<Item>>>>,
}

/// One search: what it is following, and how much it has done.
#[derive(Default)]
struct Search<'a> {
    following: RefCell<Vec<*const RustUse>>,
    globs: RefCell<FastSet<(*const RustUse, &'a str)>>,
    steps: Cell<usize>,
}

impl<'a> Builder<'a> {
    pub(super) fn find_rust_modules(&mut self) {
        let mut modules = RustModules::default();
        for (fi, f) in self.facts.iter().enumerate() {
            if f.lang != Lang::Rust {
                continue;
            }
            for (di, d) in f.defs.iter().enumerate() {
                let node = self.def_nodes[fi][di];
                if let Some(variants) = f.rust_names.variants.get(&d.start_byte) {
                    modules.variants.insert(node, variants);
                    modules
                        .variant_names
                        .extend(variants.iter().map(String::as_str));
                }
                if let Some(path) = f.rust_names.mod_files.get(&d.start_byte) {
                    let file = self.module_file(fi, di, path.as_deref());
                    modules.files.insert(node, file);
                    if let Some(file) = file {
                        let around = self.outer_module(node);
                        modules.parents.entry(file).or_default().push(around);
                    }
                }
                let around = self.def_parents[fi][di].map_or(0, |p| f.defs[p].start_byte);
                let in_impl = f.impls.iter().any(|i| {
                    around <= i.start_byte
                        && i.start_byte <= d.start_byte
                        && d.end_byte <= i.end_byte
                });
                if in_impl {
                    modules.members.insert(node);
                }
            }
            for u in &f.rust_names.uses {
                modules.aliases.extend(u.alias());
                if !u.in_block {
                    let module = self.module_of_use(fi, u);
                    modules.uses.entry(module).or_default().push(u);
                }
            }
        }
        self.rust = modules;
    }

    /// The index of the file containing the definition `node` (or that is `node`).
    pub(super) fn file_index(&self, node: usize) -> usize {
        self.file_nodes.partition_point(|&f| f <= node) - 1
    }

    /// The definitions of file `fi` containing `byte`, innermost first.
    fn defs_around(&self, fi: usize, byte: usize) -> impl Iterator<Item = usize> {
        let defs = &self.facts[fi].defs;
        let parents = &self.def_parents[fi];
        let last = defs
            .partition_point(|d| d.start_byte <= byte)
            .checked_sub(1);
        std::iter::successors(last, |&i| parents[i]).filter(move |&i| byte < defs[i].end_byte)
    }

    /// The innermost module containing `byte`: an inline `mod` or the file.
    fn module_at(&self, fi: usize, byte: usize) -> usize {
        let mut around = self.defs_around(fi, byte);
        let module = around.find(|&i| self.facts[fi].defs[i].kind == SymKind::Module);
        module.map_or(self.file_nodes[fi], |i| self.def_nodes[fi][i])
    }

    /// The module containing the inline module `node`.
    fn outer_module(&self, node: usize) -> usize {
        let fi = self.file_index(node);
        let di = node - self.def_nodes[fi][0];
        let around = std::iter::successors(self.def_parents[fi][di], |&i| self.def_parents[fi][i]);
        let mut modules = around.filter(|&i| self.facts[fi].defs[i].kind == SymKind::Module);
        modules
            .next()
            .map_or(self.file_nodes[fi], |i| self.def_nodes[fi][i])
    }

    /// The directories where the files of the modules declared in `module` may be.
    fn module_dirs(&self, module: usize) -> Vec<String> {
        let node = &self.graph.nodes[module];
        if node.kind != SymKind::File {
            let outer = self.module_dirs(self.outer_module(module));
            return outer.iter().map(|d| join(d, &node.name)).collect();
        }
        let dir = parent_dir(&node.file);
        let stem = node.file.trim_end_matches(".rs");
        match node.name.as_str() {
            "mod.rs" | "lib.rs" | "main.rs" => vec![dir],
            // The root of a test or of another program has them next to it.
            _ if self.is_target_root(&node.file) => vec![stem.to_string(), dir],
            _ => vec![stem.to_string()],
        }
    }

    /// Whether `file` is by its place the root of a crate (`tests/a.rs`, `src/bin/b.rs`).
    fn is_target_root(&self, file: &str) -> bool {
        let dir = parent_dir(file);
        let dir = dir.rsplit('/').next().unwrap_or("");
        let name = file.rsplit('/').next().unwrap_or(file);
        matches!(dir, "tests" | "examples" | "benches" | "bin")
            || matches!(name, "main.rs" | "lib.rs" | "build.rs")
    }

    /// The file of the `mod name;` that is the definition `di` of file `fi`; `path` is the
    /// one in its `#[path]`.
    fn module_file(&self, fi: usize, di: usize, path: Option<&str>) -> Option<usize> {
        let d = &self.facts[fi].defs[di];
        if let Some(path) = path {
            let path = normalize(&join(&parent_dir(&self.facts[fi].path), path));
            return self.file_by_path.get(&path).copied();
        }
        self.child_file(self.outer_module(self.def_nodes[fi][di]), &d.name)
    }

    fn child_file(&self, module: usize, name: &str) -> Option<usize> {
        self.module_dirs(module).iter().find_map(|dir| {
            let path = join(dir, name);
            let file = self.file_by_path.get(&format!("{path}.rs"));
            file.or_else(|| self.file_by_path.get(&format!("{path}/mod.rs")))
                .copied()
        })
    }

    /// The modules containing `module`: several for a file that several crates share.
    fn parent_modules(&self, module: usize) -> Vec<usize> {
        if self.graph.nodes[module].kind != SymKind::File {
            return vec![self.outer_module(module)];
        }
        if let Some(parents) = self.rust.parents.get(&module) {
            return parents.clone();
        }
        // Declared in a way we do not see, as inside a macro: the place tells.
        let file = &self.graph.nodes[module].file;
        if self.is_target_root(file) {
            return Vec::new();
        }
        let dir = match file.rsplit_once('/') {
            Some((dir, "mod.rs")) => parent_dir(dir),
            Some((dir, _)) => dir.to_string(),
            None => return Vec::new(),
        };
        let named = ["lib.rs", "main.rs", "mod.rs"].map(|name| join(&dir, name));
        let mut files: Vec<usize> = named
            .iter()
            .chain([&format!("{dir}.rs")])
            .filter_map(|path| self.file_by_path.get(path).copied())
            .collect();
        files.retain(|&f| f != module);
        files
    }

    /// The root modules of the crates that `module` is in.
    fn crate_roots(&self, module: usize) -> Vec<usize> {
        let mut roots = Vec::new();
        let mut seen: FastSet<usize> = FastSet::default();
        let mut todo = vec![module];
        while let Some(module) = todo.pop() {
            if !seen.insert(module) {
                continue;
            }
            let parents = self.parent_modules(module);
            if parents.is_empty() {
                roots.push(module);
            }
            todo.extend(parents);
        }
        let file = &self.graph.nodes[module].file;
        if roots
            .iter()
            .all(|&r| !self.is_target_root(&self.graph.nodes[r].file))
        {
            let root = crate_root(file);
            let named = ["lib.rs", "main.rs"].map(|name| join(&root, name));
            let named = named.iter().filter_map(|p| self.file_by_path.get(p));
            roots.extend(named.copied());
        }
        roots
    }

    fn is_inside(&self, module: usize, ancestor: usize) -> bool {
        let mut seen: FastSet<usize> = FastSet::default();
        let mut todo = vec![module];
        while let Some(module) = todo.pop() {
            if module == ancestor {
                return true;
            }
            if seen.insert(module) {
                todo.extend(self.parent_modules(module));
            }
        }
        false
    }

    /// Whether some enum of the repository has a variant called so.
    pub(super) fn is_rust_variant(&self, name: &str) -> bool {
        self.rust.variant_names.contains(name)
    }

    /// Whether some `use` of the repository gives this name to something with another one.
    pub(super) fn is_rust_alias(&self, name: &str) -> bool {
        self.rust.aliases.contains(name)
    }

    /// Whether at `byte` of file `fi` a `use … as name` is in scope.
    pub(super) fn has_rust_alias_at(&self, fi: usize, byte: usize, name: &str) -> bool {
        let mut uses = self.facts[fi].rust_names.uses.iter();
        uses.any(|u| {
            u.alias() == Some(name)
                && u.scope.contains(&byte)
                && (u.in_block || self.module_of_use(fi, u) == self.module_at(fi, byte))
        })
    }

    /// The module around `u`, a `use` in file `fi`.
    fn module_of_use(&self, fi: usize, u: &RustUse) -> usize {
        // The scope of the whole file starts where its first definition may.
        if u.scope.end == usize::MAX {
            return self.file_nodes[fi];
        }
        self.module_at(fi, u.scope.start)
    }

    /// The nodes that `u`, a `use` in file `fi`, brings.
    pub(super) fn rust_use(&self, fi: usize, u: &'a RustUse) -> Vec<usize> {
        let items = self.used(self.module_of_use(fi, u), u, &Search::default());
        items.into_iter().filter_map(Item::node).collect()
    }

    /// The nodes that `path` may be at `byte` of file `fi`, in `scope`: modules (as their
    /// file, when they have one) and definitions.
    pub(super) fn rust_path(
        &self,
        fi: usize,
        byte: usize,
        scope: usize,
        path: &[&'a str],
    ) -> Vec<usize> {
        let items = self.rust_items(fi, byte, scope, path).into_iter();
        items.filter_map(Item::node).collect()
    }

    /// What `path` may mean at `byte` of file `fi`, in `scope`.
    pub(super) fn rust_items(
        &self,
        fi: usize,
        byte: usize,
        scope: usize,
        path: &[&'a str],
    ) -> Vec<Item> {
        let search = Search::default();
        let module = self.module_at(fi, byte);
        let Some((&first, rest)) = path.split_first() else {
            return Vec::new();
        };
        let start = match first {
            "Self" => {
                let around = self.enclosing_type(scope).into_iter();
                around.map(Item::Node).collect()
            }
            "crate" | "self" | "super" => return self.follow(module, path, &search),
            _ => {
                let local = self.block_items(fi, byte, module, first, &search);
                if !local.is_empty() {
                    local
                } else {
                    return self.follow(module, path, &search);
                }
            }
        };
        self.members_at(start, rest, &search)
    }

    /// What `name` means at `byte` of file `fi` for the functions around it: an item or a
    /// `use` in their body.
    fn block_items(
        &self,
        fi: usize,
        byte: usize,
        module: usize,
        name: &'a str,
        search: &Search<'a>,
    ) -> Vec<Item> {
        let f = self.facts[fi];
        let functions: Vec<usize> = self
            .defs_around(fi, byte)
            .take_while(|&i| f.defs[i].kind != SymKind::Module)
            .map(|i| self.def_nodes[fi][i])
            .collect();
        let named = self.names.get(name).into_iter().flatten().copied();
        let mut found: Vec<Item> = named
            .filter(|&n| {
                let parent = self.graph.nodes[n].parent;
                parent
                    .is_some_and(|p| functions.contains(&p) && !self.graph.nodes[p].kind.is_type())
                    && !self.rust.members.contains(&n)
            })
            .map(Item::Node)
            .collect();
        if !found.is_empty() {
            return found;
        }
        let uses = f.rust_names.uses.iter();
        let mut uses: Vec<&RustUse> = uses
            .filter(|u| u.in_block && u.scope.contains(&byte))
            .collect();
        // The innermost block first, its globs last.
        uses.sort_by_key(|u| (std::cmp::Reverse(u.scope.start), u.name.is_none()));
        for u in uses {
            found = match &u.name {
                Some(own) if own == name => self.used(module, u, search),
                Some(_) => continue,
                None => self.used_from_glob(module, u, name, search),
            };
            if !found.is_empty() {
                return found;
            }
        }
        found
    }

    /// What `path`, written in `module`, means.
    fn follow(&self, module: usize, path: &[&'a str], search: &Search<'a>) -> Vec<Item> {
        let Some((&first, mut rest)) = path.split_first() else {
            return Vec::new();
        };
        let start = match first {
            "crate" => nodes(self.crate_roots(module)),
            "self" => vec![Item::Node(module)],
            "super" => {
                let mut modules = self.parent_modules(module);
                while let Some((&"super", after)) = rest.split_first() {
                    rest = after;
                    modules = modules
                        .into_iter()
                        .flat_map(|m| self.parent_modules(m))
                        .collect();
                }
                nodes(modules)
            }
            _ => self.first_name(module, first, search),
        };
        self.members_at(start, rest, search)
    }

    /// The first name of a path: one of the module, else a crate.
    fn first_name(&self, module: usize, name: &'a str, search: &Search<'a>) -> Vec<Item> {
        let found = self.module_items(module, name, true, search);
        if !found.is_empty() {
            return found.to_vec();
        }
        let lib = self.crates.get(name).map(|&(_, lib)| lib);
        lib.into_iter().map(Item::Node).collect()
    }

    /// What `path` means after `start`.
    fn members_at(&self, start: Vec<Item>, path: &[&'a str], search: &Search<'a>) -> Vec<Item> {
        let mut found = path.iter().fold(start, |around, name| {
            let members = around
                .into_iter()
                .flat_map(|n| self.members_named(n, name, search));
            members.collect()
        });
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The members of the module or type `owner` called `name`: also the variants of an enum.
    fn members_named(&self, owner: Item, name: &'a str, search: &Search<'a>) -> Vec<Item> {
        let Item::Node(owner) = owner else {
            return Vec::new();
        };
        let kind = self.graph.nodes[owner].kind;
        if matches!(kind, SymKind::File | SymKind::Module) {
            // A private item cannot be named from outside: there is no other to confuse it
            // with.
            return self.module_items(owner, name, true, search).to_vec();
        }
        if !kind.is_type() {
            return Vec::new();
        }
        let named = self.names.get(name).into_iter().flatten().copied();
        named
            .filter(|&n| self.graph.nodes[n].parent == Some(owner))
            .map(Item::Node)
            .chain(self.variant_of(owner, name))
            .collect()
    }

    fn variant_of(&self, owner: usize, name: &str) -> Option<Item> {
        let variants = self.rust.variants.get(&owner)?;
        let has_it = variants.iter().any(|v| v == name);
        has_it.then_some(Item::Variant(owner))
    }

    /// What `name` means in `module`: its own items, what its `use` declarations bring, else
    /// what its globs do. Only what other modules see when not `with_private`.
    fn module_items(
        &self,
        module: usize,
        name: &'a str,
        with_private: bool,
        search: &Search<'a>,
    ) -> Rc<Vec<Item>> {
        let key = (module, name, with_private);
        if let Some(known) = self.rust.known.borrow().get(&key) {
            return Rc::clone(known);
        }
        // What is found while following a `use` may lack what that `use` brings.
        let is_first = search.following.borrow().is_empty() && search.globs.borrow().is_empty();
        let found = Rc::new(self.module_items_uncached(module, name, with_private, search));
        if is_first {
            self.rust.known.borrow_mut().insert(key, Rc::clone(&found));
        }
        found
    }

    fn module_items_uncached(
        &self,
        module: usize,
        name: &'a str,
        with_private: bool,
        search: &Search<'a>,
    ) -> Vec<Item> {
        search.steps.set(search.steps.get() + 1);
        if search.steps.get() > MAX_STEPS {
            return Vec::new();
        }
        let nodes = &self.graph.nodes;
        let named = self.names.get(name).into_iter().flatten().copied();
        let own = named.filter(|&n| {
            nodes[n].parent == Some(module)
                && !self.rust.members.contains(&n)
                && (with_private || nodes[n].signature.starts_with("pub"))
        });
        let mut found: Vec<Item> = own
            .filter_map(|n| self.rust.files.get(&n).copied().unwrap_or(Some(n)))
            .map(Item::Node)
            .collect();
        let uses = self.rust.uses.get(&module).map_or(&[][..], Vec::as_slice);
        let uses = uses.iter().filter(|u| with_private || u.is_pub);
        for u in uses.clone().filter(|u| u.name.as_deref() == Some(name)) {
            found.extend(self.used(module, u, search));
        }
        if found.is_empty() {
            for u in uses.filter(|u| u.name.is_none()) {
                found.extend(self.used_from_glob(module, u, name, search));
            }
        }
        if found.is_empty() {
            // Declared inside a macro.
            found.extend(self.child_file(module, name).map(Item::Node));
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// What `u`, a `use` in `module`, brings.
    fn used(&self, module: usize, u: &'a RustUse, search: &Search<'a>) -> Vec<Item> {
        let is_known = search.following.borrow().contains(&std::ptr::from_ref(u));
        if is_known || search.following.borrow().len() >= MAX_DEPTH {
            return Vec::new();
        }
        search.following.borrow_mut().push(u);
        let path: Vec<&'a str> = u.path.iter().map(String::as_str).collect();
        let found = self.follow(module, &path, search);
        search.following.borrow_mut().pop();
        found
    }

    /// What `u`, a `use path::*` in `module`, brings with the name `name`.
    fn used_from_glob(
        &self,
        module: usize,
        u: &'a RustUse,
        name: &'a str,
        search: &Search<'a>,
    ) -> Vec<Item> {
        if !search.globs.borrow_mut().insert((u, name)) {
            return Vec::new();
        }
        let mut found = Vec::new();
        for around in self.used(module, u, search) {
            let Item::Node(node) = around else { continue };
            if matches!(self.graph.nodes[node].kind, SymKind::File | SymKind::Module) {
                let with_private = self.is_inside(module, node);
                found.extend_from_slice(&self.module_items(node, name, with_private, search));
            } else {
                found.extend(self.variant_of(node, name));
            }
        }
        found
    }
}

fn nodes(nodes: Vec<usize>) -> Vec<Item> {
    nodes.into_iter().map(Item::Node).collect()
}
