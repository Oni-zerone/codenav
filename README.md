# codenav

A command-line tool written in Rust that indexes a repository, builds a **graph of the codebase**
and serves it over **MCP** (Model Context Protocol), so that an LLM (Claude, ChatGPT/Codex, etc.)
can navigate it to understand how the components relate to each other.

## How it works

```
repo ──walk (.gitignore)──▶ tree-sitter parse (parallel) ──▶ facts per file ──▶ name resolution ──▶ graph ──▶ .codenav/graph.cnav
                                                                                                       │
                                                       LLM ◀── MCP stdio (JSON-RPC) ◀── codenav serve ◀┘
```

- **Nodes**: files, symbols (`class`, `struct`, `enum`, `interface` = trait/protocol, `type`,
  `function`, `method`, `module`, `constant`, `macro`), `field`s (fields of types and keys of
  constants, in TypeScript/JavaScript, Python and Rust), external packages (`ext:requests`) and, in
  JS/TS, the runtime global APIs the code uses (`global:localStorage`, `global:fetch`,
  `document`, `window`, `navigator`, `sessionStorage`, `indexedDB`, `globalThis`, `process`), so
  that "who uses localStorage" has an answer (`get_neighbors`, `explore`).
- **Edges**: `contains`, `imports`, `calls`, `inherits` (extends/implements/conformance),
  `references` (use of a type, a constant, or a function without calling it), and to a field
  `reads` and `writes`. Every edge has an occurrence count, the lines where it occurs
  (`call_sites` for calls, shown by `get_symbol`, `get_neighbors` and `explore`) and a confidence
  (`exact`, `inferred`, `ambiguous`).
- **Stable, readable ids**: `src/graph.rs::Graph::load`, `py/app/models.py::User`,
  `src/types.ts::Machine::still` (a field; nested keys follow: `src/theme.ts::COLORS::dark::ink`).

Supported languages: **Rust, Python, TypeScript/TSX, JavaScript/JSX, Go, Swift**.

### Reference resolution

The analysis is syntactic (no type checker), so references are linked by name, in order of
priority: same file → imported files → same directory → same crate (Rust) → global candidates
(at most 3). A few heuristics reduce false positives:

- `Vec::new()`, `Math.max()`: a static qualifier that is not in the repository → dropped;
- `x.foo()`: can only target methods; very common names (`get`, `len`, `push`…) are not resolved
  globally;
- `self.foo()` / `this.foo()`: members of the current type come first;
- `foo()` never goes to a method, even inside a method called `foo`, except in Swift, where
  `self` is implicit;
- `foo!(…)` (Rust) only goes to a `macro_rules! foo`; the calls, functions, constants and variants
  among its arguments (`assert_eq!(far(), 1)`) are linked too, at most as `inferred` since a macro may do
  anything with them; not in the body of `macro_rules!`, nor in `quote!` and `stringify!`;
- `store.New()` (Go), `utils.helper()` (Python): the qualifier may be a package/module;
- JS/TS respect module scope: a symbol from another file is a candidate only if it is top-level
  and exported (`export`, `export { … }`, `export default`) and, for a bare name (`f()`,
  `new C()`, `x: T`), if it is imported: from its file, through barrel files passing that name on
  (`export { f } from`, `export * from`, an import exported again) and under the name given by an
  alias (`import { f as g }`, `export { f as g }`) or a default import, or with
  `import { f } from '…'` from a source the resolver cannot map to a file (an external package, a
  tsconfig alias; the edge stays `inferred`, also when a barrel is what imports from there). Members of classes and
  namespaces are reachable through an instance or a qualifier, even when the class is not
  exported. A nested function is visible only inside the function that contains it. A parameter, a
  local variable or an inner function hides the import with its name, in its scope, unless it comes
  from a module loaded there (`import('./a').then(({ far }) => far())`) or the import is an
  `import type`. Files with no
  `import`, `export` or `module.exports` are scripts: their top-level definitions are global; a
  CommonJS file without `export` exposes everything to whoever imports it;
- an alias in Rust and Python (`use m::far as f`, `from m import far as f`, `import m as n`) stands
  for what it imports, followed through re-exports (`pub use`, `__init__.py`), in calls, types and
  base classes, and never for a symbol of another file called like it;
- a variant of a Rust enum (`Kind::B`, or `B` after `use Kind::B`), also in a `match`, is a
  `references` to the enum;
- constants and statics of Rust, constants and package variables of Go: their uses are `references`,
  by name or path (`LIMIT`, `limits::MAX`, `S::TOP`, `limits.Max`), only where the name is that of the
  constant: not a variable or parameter called so, nor a constant that is not imported. The package
  of a Go import is found by the module path in `go.mod`; without one the link is `inferred`;
- a function of Rust, Go or Python named without calling it (`xs.map(far)`, `return Far`,
  `{"/": far}`) is a `references`, since the code does not say when it runs: by name, path or alias
  (`m::far`, `m.far`), only where the name is that of the function, never a parameter, a local
  variable or a namesake that is not imported. Methods too when their type is known: `Type::far`,
  `Class.far` and `self.far` (Python; reading a `@property` counts), `T.Far` and `s.Far` with `s` of
  a known type (Go). In Python also a decorator without arguments (`@far`) and a class used as a
  value (`isinstance(x, Far)`); `inferred` if the module gives that name another value as well;
- a function, class or enum of JS/TS used without calling it is a `references` in the same way:
  passed, returned or assigned, in an array or an object (`{ onPick: far }`, `{ far }`), in JSX
  (`onClick={far}`), in `far.bind(x)`; through aliases, barrels, default exports and modules
  (`ns.far` after `import * as ns`), and, `inferred`, from a `require(…)` at the top level. An
  `import`, an `export` or `module.exports = { far }` is no use. A method counts when its type is
  known: `this.far`, `Class.far` of a static one and, `inferred`, `s.far` with `s: Store` or
  `s = new Store()`, and `onPick` with `{ onPick }: Props`; also reading a getter;
- a Go method called on the result of a function (`New().Add(1)`, `store.New().Add(1)`), a literal,
  a conversion or a type assertion is that of the type written there, also along a chain and through
  embedded structs, unless a nearer field has the name; with an unknown type, or a method of an
  interface, it goes by name, like any method;
- monorepos: imports of local packages (npm workspaces with their `package.json`, Cargo crates
  with their `Cargo.toml`) are linked to the package's files (its entry point, or the file of a
  subpath such as `@acme/utils/strings`) instead of staying external packages;
- JS/TS: a call to a method taken from a value by destructuring (`onPick()` with
  `{ onPick }: Props`, `{ onPick: pick }: Props` or `const { onPick } = props` where `props: Props`)
  goes to the one of the annotated type, `inferred` like `props.onPick()`; without an annotation
  there is no edge;
- JS/TS: `e instanceof Oops` is a `references` edge to the class, also through an alias or a barrel;
- JSX: only tags starting with an uppercase letter (`<Card>`, `<ui.Card>`) are components; `<p>`,
  `<summary>` are HTML elements and do not become calls;
- JS/TS: top-level `const`s that are not functions (objects, `Set`s, Zod schemas…) are `constant`
  nodes, and the identifiers using them become `references` edges (except those shadowed by a
  parameter or a local variable with the same name, and names inside `import`/`export`).

A field is linked to the code using it, `reads` (accesses, destructuring, calls of a function in a
field) or `writes` (assignments, object, dict and struct literal keys, Python keyword arguments),
when the code says whose field it is:

- `this.still` / `self.still`: the field of the type around, or of one it inherits from;
- `SHEETS.pullup_bar`, `Color.Red`: the field of the type or constant with that name, unless a
  parameter or local variable has it there (in JS/TS also one of a block outside functions);
- `m.still`, `{ still: true }`: the type of the value is not known, so the field of the types
  named by the code around (its annotations, constructors, and the fields of its class) that
  declare `still`: `inferred` if there is one, `ambiguous` if they are two or three.

With no such type there is no edge, and only `find_usages` lists the use: always without `of`,
with `of` (as `unattributed`) only when the file references the owner.

Fields are details of their owner, so the other tools keep them in second place: a field is in its
owner's community, does not count in `module_graph`, in the rankings or in `insights`, comes
after the symbols that match a search as well, and a bare name shared with a symbol means the
symbol. `impact_analysis` and `tests_for` follow the `ambiguous` uses of a field only when asked
about the field itself, not about its type or file.

When the way the graph is extracted or resolved changes, indexes built by earlier versions are
considered out of date and rebuilt automatically.

Every edge says how sure the link is (`confidence`):

| Confidence | When |
|---|---|
| `exact` | containment and imports; a single candidate in the same file, in an imported file, or named by a qualifier (`self.foo()`, `Store::new()`, `store.New()`, `SHEETS.bench`) |
| `inferred` | a single candidate found by proximity (same directory or crate) or unique in the repository, or a unique method or field used on a value of unknown type (`x.save()`, `x.still`), or an inherited field, or one whose owner is reached through a file re-exporting it, a default import, or a name the module also binds in another way |
| `ambiguous` | one of several same-named candidates, or a common method on a value of unknown type: it may be a false positive |

When the same relation occurs several times, one sure occurrence is enough to make it sure.
`graph_overview` reports the share of each level; `get_neighbors`, `find_paths`,
`impact_analysis` and `explore` accept `min_confidence` (`exact` or `inferred`) to follow only the
surer edges; `audit_edges` lists the edges of one level with file and line, to check them.
Answers show the confidence only when it is not `exact`.

Imports are resolved to files of the repository (relative paths, `crate::`/`super::`, Python
modules, `@/` and `~/` aliases, Go packages) or to `ext:*` nodes.

## Installation

```sh
cargo install codenav --locked
```

Or download a prebuilt binary for macOS, Linux or Windows from the
[latest release](https://github.com/Oni-zerone/codenav/releases/latest) and put it on your `PATH`.
To build from a clone, use `cargo install --path .`.

## Command line

```sh
codenav index [PATH]              # create/update PATH/.codenav/graph.cnav
codenav serve [PATH]...           # MCP server on stdio (several repositories: the first is the default)
codenav tool <name> '<json>' [PATH]  # call an MCP tool from the terminal (also --path PATH)
codenav uses <name>... [--path PATH]  # where symbols or fields are used, one line per use
codenav export [PATH]             # print the saved graph as JSON (PATH: a repository or a .cnav file)
codenav ast <file>                # tree-sitter syntax tree (to write new queries)
```

Examples:

```sh
codenav tool explore '{"question":"how UserService creates users"}'
codenav tool search_symbols '{"query":"UserService"}'
codenav tool find_paths '{"from":"Server::run","to":"extract","directed":true}'
codenav tool module_graph '{"depth":2}'
codenav tool graph_overview ../other-repo   # positional path, as for index and serve
codenav tool get_community '{"id":"UserService"}'
```

### Where names are used: `codenav uses`

`codenav uses` answers "where is this used" for one or more names, in place of
`grep -rn "a\|b"`: a block per name, with the line of the definition first, then one line per use
with its code.

```
codenav uses isFixed SHEETS::bench nowhere

src/use.ts::isFixed: 2 uses in 1 file
src/use.ts:2: export function isFixed(m: Machine) { return m.still === true; }  [definition]
src/list.ts:1: import { isFixed } from "./use";
src/list.ts:4: return machines.filter((m) => isFixed(m) || m.name === "bench");

src/types.ts::SHEETS::bench: 1 use in 1 file
src/types.ts:2: export const SHEETS = { pullup_bar: "bar.png", bench: "bench.png" };  [definition]
src/list.ts:9: return SHEETS.bench;
note: 1 use of "bench" with no known owner, maybe of this field: codenav tool find_usages '{"of":"src/types.ts::SHEETS::bench"}'

no node matches `nowhere`; use search_symbols to find valid ids
```

- A name is what `get_symbol` accepts: a name, a `<file>::<name>` id, a field (`Machine::still`), a
  file or a package. An ambiguous name lists the ids to choose from, an unknown one is said, and the
  others are answered anyway. The exit code is 0 when at least one name was resolved, 1 when none was.
- The uses are the calls, references, inheritance and imports of a symbol, or the reads and writes of
  a field, from the graph: comments, re-exports and symbols of other files with the same name are not
  among them. Those that are not certain end with `[inferred]` or `[ambiguous]`. A name in an import
  is listed also through the files that re-export it; an import in a Python `__init__.py` counts as a
  re-export. A default import is listed under what the module exports as default; when that cannot be
  told, it is `[inferred]`: with `export default memo(far)` it is listed under `far`, but with
  `const Far = memo(far)` and `export default Far` only under `Far`. For a field, a note counts the
  uses of its name whose owner is not known.
- What the graph does not link is missing, as in every other answer (see
  [Known limits](#known-limits-and-roadmap)): before deleting code, check with grep too. With no
  uses at all, a note says so.
- In a chain of calls over several lines, each call with the name has its line. The graph only knows
  where the chain starts: when methods of different types with the same name are in one chain, the
  lines of all of them are listed for each. For a function, a method with its name called on a result
  (`run().then().run()`) is not listed.
- `--no-tests` leaves out the uses in tests, and counts them. At most 50 uses per name are listed, and
  the last line says how many more there are and in how many files: `--limit N` raises it.
- Several uses on one line are one line, and long lines are shortened around the name. The index is
  updated first if the sources changed.

### Excluding paths: `.codenavignore`

Besides `.gitignore` and the directories excluded by default (`node_modules`, `target`,
`vendor`, `Pods`, `build`, `dist`…), codenav reads `.codenavignore` files, which use the same
syntax as `.gitignore`. A file at the root applies to the whole repository, one in a
subdirectory only there. Use it to leave test fixtures, generated or vendored code out of the
graph:

```gitignore
tests/fixtures/
**/*.generated.ts
```

The rules can only **narrow** the index: a `!pattern` makes an exception to `.codenavignore`
rules, but never re-includes files excluded by `.gitignore`, hidden directories or the
directories excluded by default. Only the `.codenavignore` files of the root and its
subdirectories are read, so an excluded directory can always be indexed by passing it directly as
the root. On macOS and Windows patterns are case-insensitive, as in git.

The index is saved in `.codenav/` (which holds its own `.gitignore`, so it stays out of version
control): `graph.cnav`, in a binary format that loads in a few milliseconds. To read it or process
it with other tools, `codenav export` prints it as JSON. Indexes from earlier versions (JSON, or
binary since format v4) are read as they are and rewritten in the new format by the next save.
`codenav tool` checks for sources newer than the index and re-indexes if there are any;
`--no-refresh` (or the `CODENAV_NO_REFRESH` variable) skips the check, which helps scripts making
many calls in a row. Even then, an index written by an earlier version is rebuilt, once, if the way
codenav analyzes the code has changed since.

`serve` starts right away from the saved index and, while it runs, keeps it up to date by itself
(turn it off with `--no-refresh`): a background thread checks every few seconds whether the
sources changed or HEAD moved, reads only the modified files again (the facts extracted from the
others stay in memory), recomputes the links and swaps the graph in. Queries always answer from
the latest graph without waiting for scans or re-indexing; `graph_overview` reports `reindexing`
while one is running. The graph is identical to the one a full `codenav index` builds, which
remains the way to start from scratch, like the `reindex` tool. `diff_impact` and `find_usages`
update the graph before answering, because it must match the current files.

## VS Code extension

[`vscode/`](vscode/README.md) holds an extension that shows `.codenav/graph.cnav` inside VS Code
(just open the file): module, file and symbol-focus views, opening the source on click and
refreshing by itself when the index changes. It reads the binary file with codenav's own Rust
code, compiled to WebAssembly (the `wasm/` crate).

## MCP tools

| Tool | What it is for |
|---|---|
| `explore` | A natural-language question → the relevant subgraph in one call (BFS/DFS, explicit seeds, `token_budget`). Starting nodes are picked from names and doc comments (word variants included); when the question barely matches the code, the answer says so (`low_confidence: true`). A field the question names is a starting node unless a symbol matches that name as well (then pass the field's id in `seeds`); the others are drawn only with `edge_kinds` |
| `graph_overview` | State of the index (the Git commit and branch it was built from, uncommitted changes, warnings when HEAD moved or sources changed), languages, counts, most depended-on symbols/files, main external dependencies, largest communities |
| `module_graph` | Architecture: dependencies aggregated between directories/components |
| `insights` | What deserves a look: surprising connections between files (low confidence, few links between communities, peripheral code reaching a hub), bridge nodes between communities (approximate betweenness) and suggested questions |
| `diff_impact` | Impact of a set of Git changes (uncommitted, staged, or `base...HEAD`): changed symbols, new/deleted files, everything that depends on them, communities and modules touched. A changed field is listed alone, but what depends on its owner (the type, the constant, or the file of a constant without a node) is affected as well as who uses the field; an added or removed one counts as a change to its owner, and the removed ones are listed. `path` limits both sides to a directory, but keeps the tests depending on it wherever they are. When the text exceeds the budget it starts with a summary (changed files per directory, test files to run, direct first, affected symbols per directory) and the per-file lists of affected and then changed symbols are cut first |
| `tests_for` | Tests to run after a change: test files (by path convention, never by name similarity) that depend on the symbol or file, direct and indirect, with distance and path. `limit` (default 50) cuts only that detail: when it does, `tests_by_directory` names every test file and `beyond_limit` says how many have no detail and which `limit` gives it. A text over the budget starts with `tests_by_directory` too, and the detail is what gets cut. With no test found, a `note` says what is not seen (tests that launch the program or read files as text), how many dependents `min_confidence` left out, and which paths count as tests |
| `find_cycles` | Dependency cycles between files or modules: strongly connected components and shortest cycles (default: imports, edges at least `inferred`) |
| `get_community` | The structural community of a node (or by number): files, most connected members, communities it depends on and that use it |
| `search_symbols` | Search by name, id fragment or doc text; filters by kind and path. Each result says how it matched (`exact`, `prefix`, `fragment`, `id`, `doc`), and a note warns when no symbol has the name searched for (and points to `find_usages` when the name is used as a member, key or string). Fields take at most half of the results when other things match too, unless `kinds` asks for them |
| `find_usages` | Who reads or writes a field, where a key or string is used: the uses by enclosing symbol, with kind and lines, then what declares the name (`declared_in`). With `of` (the owner, or the field itself) the uses linked to that field in the graph, then apart (`unattributed`) those with no known owner in the files that reference it; without, every use of the name in the files. Functions, types and constants with the name are listed apart (`symbols`), each with its uses. See [Member usages](#member-usages-find_usages) |
| `get_symbol` | Details of a node: signature, doc, names of its `fields`, incoming/outgoing relations by kind, source code |
| `get_neighbors` | BFS around a node (e.g. who calls X: `direction=in`, `edge_kinds=[calls]`) |
| `find_paths` | Shortest chains of relations between two nodes ("how are A and B connected?") |
| `file_outline` | Symbols of a file (nested, named relative to the file: the id is `<file>::<name>`), imports, importers, other files it interacts with most (`related_files`, up to 25). `detail`: `names` (name, kind, lines), `signatures` (default: signatures without the body of one-line definitions, and the field names of a type or constant on one line, `fields: [name, "two words", …(+5)]`, quoted when they are not plain names), `full` (whole signatures, docs, and every field with its signature). Except with `full`, `related_files` leaves out the files already in `imports` and `imported_by`. When the outline would be larger than the file, a `note` says `read_code` is cheaper and the default answer keeps only what fits within the file's size: `imported_by` first, which reading the file does not tell, then the symbol names. An outline over the budget keeps `imported_by` first too (as `imported_by_count` and `imported_by_directory` when the list is long) and, with the default detail, goes down to the symbol names before cutting them; a `detail` asked for is kept |
| `audit_edges` | Checking the resolver: edges by kind and confidence, then those of one level (default `ambiguous`) with file and line |
| `impact_analysis` | Everything that transitively depends on a symbol/file: what breaks if it changes. For a type, also who reads or writes its fields. For a method it also counts callers of the methods it overrides (interfaces, base classes). When the text exceeds the budget it starts with a summary (counts per directory, test files, every direct dependent) and only the detail of indirect dependents is cut. When `limit` (default 200) leaves dependents out, `beyond_limit` says how many and which `limit` lists them, and `tests_by_directory` still names every test file, as far as the budget has room for them besides the direct dependents |
| `read_code` | Reads a range of lines of a file of the repository |
| `list_projects` | The repositories served (the name to pass as `project` to any tool), which one is the default and which are loaded |
| `reindex` | Rebuilds the graph from scratch (reads every file again) |

Every tool returning structured data answers by default in **compact text** (YAML-like, without
quotes or braces) cut to `token_budget` (default 2000, from 200 to 100000). The budget is soft: an
output up to 25% over it is returned whole, since asking again for the last few lines would cost
more than the cut saves (the 100000 maximum stays a hard limit). When the output is cut, the first
line says so and gives the `token_budget` needed to see everything, plus a hint to narrow the
request. A cut drops whole trailing sections of the result where it can, and the notice names what
was left out (`; cut: indirect, tests`). With `format: "json"` you get the full JSON result
instead, with no budget.

More about some of them:

- `diff_impact` gives a changed line to the innermost symbol around it, or to the file for top-level
  code, and follows the dependents as `impact_analysis` does, callers through overridden methods
  included. In a Git hook it is about the repository asked for, not the one of the hook when they
  differ; in a pre-commit of the same one, `staged` is what is being committed, also with
  `git commit -a`. For a Git directory kept elsewhere, give the full path of the work tree in
  `GIT_WORK_TREE` or `core.worktree`. With a relative one, as in hooks, or `GIT_DIR` alone and no
  other repository around, the work tree is the current directory or the path asked for: the first
  that has most of the files of the index.
- `tests_for` also counts the tests depending on the members of the target, or on the interface
  methods they implement. Tests are `*.test.*`, `*.spec.*`, the files under `tests/`, `test/`,
  `__tests__/` or `Tests/`, `tests.*` and `test.*` (Rust `mod tests;` in `tests.rs`, Django
  `tests.py`), `test_*.py`, `*_test.py`, `*_test.go`, `*Tests.swift`, and the symbols inside a Rust
  `mod tests`; `fixtures`, `testdata`, `__mocks__` and `conftest.py` are support, not tests.
  `min_confidence: "ambiguous"` adds the tests reached through name guesses.
- `find_cycles` gives, for each member it searches, one shortest cycle through it
  (`a --imports--> b --imports--> a`). Guessed edges are left out by default because they would add
  spurious cycles.
- `insights` is deterministic: the same code gives the same answer.

### Member usages (`find_usages`)

`find_usages` answers "who reads this field" or "where is this key used" with the enclosing
symbols instead of raw lines. With `of`, the type or constant declaring the field, it lists first the
uses the graph links to that field (`{"of":"src/types.ts::Machine::still"}`, the field itself, does
the same without `name`):

```
codenav tool find_usages '{"name":"still","of":"Machine"}'

name: still
of: src/types.ts::Machine
note: files that do not reference src/types.ts::Machine were not searched: call without `of` for the uses there; `unattributed` uses have no known owner, some may be of this field; 1 use of other owners left out
usages:
  - in: src/use.ts::isFixed; kind: read; lines: 2; confidence: inferred
  - in: src/use.ts::build; kind: write; lines: 4; confidence: inferred
declared_in:
  - in: src/types.ts::Machine; lines: 1
unattributed:
  - in: src/use.ts::guess; kind: read; lines: 7
```

`usages` are the `reads` and `writes` edges, with the confidence of the relation when it is not
`exact`. `unattributed` are the uses of the name with no edge, because their code does not tell
whose field it is, in the file of the owner and those that reference it: before renaming or
removing the field, check them and call without `of` too, for the other files. The uses linked to
another owner are only counted, in the note. The files are read for this part alone: when they
cannot be, the note says so and the rest of the answer stands. `impact_analysis` from the same field
also follows who calls the code using it.

Without `of`, every use of the name counts, whatever `x` is in `x.still`: the files containing the
name are parsed when the tool is called. `kind` is then more precise (`call`,
`read (destructuring)`, `write (object literal)`, `string`…), and a use with an edge says whose
field it is in `of` (several owners when it is `ambiguous`), in a form to pass as `of`.

```
codenav tool find_usages '{"name":"still"}'

name: still
usages:
  - in: src/use.ts::isFixed; kind: read; lines: 2; of: Machine; confidence: inferred
  - in: src/use.ts::build; kind: write (object literal); lines: 4; of: Machine; confidence: inferred
  - in: src/water.ts::calm; kind: read (destructuring); lines: 2
…
```

When functions, classes, types or constants have the name too, `symbols` lists each of them (only
those inside `of`, when given) with its own uses: the calls, references, inheritance and imports
linked to it, labelled when not `exact`. Without such symbols the section is not there. An empty
`uses` does not prove that nobody uses the symbol, and the note says so: see the
[known limits](#known-limits-and-roadmap).

```
codenav tool find_usages '{"name":"isFixed"}'

name: isFixed
note: "isFixed" is not used as a member, key or string in JS/TS, Python and Rust files; the uses of the symbol called "isFixed" are in `symbols`
usages: []
symbols:
  - id: src/use.ts::isFixed
    kind: function
    uses:
      - in: src/list.ts; kind: import; lines: 1
      - in: src/list.ts::fixedOnes; kind: call; lines: 4
```

When the name is not a field of `of` in the graph, a note says so and the uses are searched the
same way, only in the file of `of` and those that reference it.

The search covers TypeScript/JavaScript (member accesses, object keys, destructuring, class fields,
constructor parameter properties, interface and type-literal properties, enum members, JSX
attributes, strings), Python (attributes, dict keys and `d["key"]`, keyword arguments, class
attributes, strings) and Rust (fields, `.field` also inside macro arguments, struct literals and
patterns, strings); Go and Swift files are not searched. A string literal counts only when it is
exactly the name. `limit` caps each list, and the uses of all the `symbols` together (`more_uses`
says how many of one are missing). A cut answer loses `unattributed` first, then
`declared_in`, so a name many types declare (`id`) still shows its usages. When `search_symbols` or
`explore` find no node for a name used as a member or key, they point to `find_usages`.

### Synonyms in `explore` (optional)

`codenav serve --embeddings words.vec` (or `codenav tool … --embeddings words.vec`) loads a table
of static word embeddings in the word2vec, fastText and GloVe text format (`token v1 … vN`, with
or without a `count dimensions` header line). `explore` then also uses synonyms: a word of the
question matches a word of a name or of a doc comment with a similar meaning (cosine similarity
≥ 0.6), so it finds the code even when the question does not use its terms (other words, or
another language if the model is multilingual). Without the file everything works as before.
Small models are enough (the vocabulary of the code's and comments' language); the file must be
downloaded separately, codenav does not ship one.

### Several repositories

`codenav serve repo-a repo-b …` serves several repositories from one server: every tool accepts
`project` (the name shown by `list_projects`, or the path), and without `project` it answers
about the first. Graphs load on first use; at most `--max-loaded` (default 4) stay in memory, the
least recently used are dropped and reloaded from their index when needed. Each loaded project
is kept up to date only while it is the active one. `list_projects` also lists the packages each
project declares, and `get_symbol` on an external package says which served project provides it
(`provided_by_project`). With `--any-project` tools can also open other repositories by absolute
path (only directories with `.git` or a codenav index). `--fresh` and `--hub-percentile` apply to
every repository.

### MCP resources and prompts

Besides tools, the server exposes read-only **resources**, useful as initial context (compact
text, 8000-token budget): `codenav://overview`, `codenav://modules`, `codenav://insights`,
`codenav://cycles` and `codenav://audit`. The **`architecture-review`** prompt (optional
argument `focus`: a directory, a file or a symbol) guides the LLM through an architecture review
with codenav's tools: components, cycles, hot spots and links to verify.

### Communities

While indexing, the graph is split into **communities**: groups of files and symbols that depend
on each other more than on the rest of the repository (the Louvain algorithm on `calls`,
`references`, `inherits`, `imports` and `contains` edges). They show the actual components even
when the directory layout does not. Each community has a number (0 is the largest) and an
automatic label: the dominant directory, or the dominant file or symbol when the directory is
shared. The computation is deterministic, so the same code always gives the same numbers.

The dependency edges of *hubs* (the most connected nodes, above the 99th percentile) do not
count, so utilities used everywhere do not glue unrelated parts together. Change the threshold
with `codenav index --hub-percentile N` (or `serve --hub-percentile N`); `100` turns the exclusion
off. The value is saved in the index and reused by later re-indexing (including `serve`'s
automatic one) until another is passed. External packages have no community, and `ambiguous`
edges weigh half; `get_community` counts them separately (`ambiguous_edges`).

Wherever an id is expected you can also pass a unique name (`Graph::load`, `UserService`) or a
path: when it is ambiguous the tool answers with the list of candidate ids.

Tools with a single target (`get_symbol`, `get_neighbors`, `get_community`, `impact_analysis`,
`tests_for`, `file_outline`, `read_code`) take it as `id`, `path`, `file`, `symbol` or `name`,
whichever of these they document. The documented one wins, with a note when another differs; without
it, two different values are an error.

An argument a tool does not know is ignored, and the answer starts with
``note: unknown and ignored: `dept` ``; the error about a missing argument names it too.

An id that names the wrong file (`src/types.ts::isFixed` when `isFixed` is in `src/use.ts`) does
not need a search and a second call. `get_symbol`, `get_neighbors`, `find_paths` (both ends),
`impact_analysis`, `tests_for` and `get_community`:

- answer for the only symbol with that name, starting with
  `note: resolved to src/use.ts::isFixed (not in src/types.ts)`; the case given wins over another
  one (but a symbol of the named file in another case wins over those elsewhere that the file does
  not use), and the note says when the name found differs in case;
- with several symbols of that name, answer the same way for the only one the named file calls,
  references, imports, inherits, reads or writes (`ambiguous` edges do not count), else fail with
  `did you mean:` and their ids, nearest file first;
- when the file exists and the name is defined nowhere, fail with the closest names in that file.

Only a file is replaced: when the first segment is the owner of a member (`Client::run` when the
only `run` is `Server::run`), the same name under another owner is another symbol, and the error
suggests it with `did you mean:`. `explore` seeds and `file_outline` do not redirect either: their
error names the symbol found.

## Client configuration

**Claude Code** (for the current repository):

```sh
claude mcp add codenav -- codenav serve "$(pwd)"
```

or, shared with the team, a `.mcp.json` at the root of the project:

```json
{ "mcpServers": { "codenav": { "command": "codenav", "args": ["serve", "."] } } }
```

**Claude Desktop** (`~/Library/Application Support/Claude/claude_desktop_config.json`):

```json
{ "mcpServers": { "codenav": { "command": "/Users/<you>/.cargo/bin/codenav", "args": ["serve", "/path/to/repo"] } } }
```

**OpenAI Codex CLI** (`~/.codex/config.toml`):

```toml
[mcp_servers.codenav]
command = "codenav"
args = ["serve", "/path/to/repo"]
```

Any other MCP client supporting the **stdio** transport works the same way. ChatGPT on the web
accepts only remote (HTTP) MCP servers: that needs an HTTP transport (see the roadmap) or a
stdio→HTTP bridge.

## Agent skill

[`skills/codenav/SKILL.md`](skills/codenav/SKILL.md) is an agent skill: it tells an agent how to
install and register codenav, when to use it and which tool fits each question. To use it with
Claude Code, copy `skills/codenav/` to `~/.claude/skills/` (or `.claude/skills/` in a project).

## Code layout

| File | Role |
|---|---|
| `src/lang.rs` | Supported languages, tree-sitter grammars and queries (the capture convention is documented at the top) |
| `src/extract.rs` | Parsing a file → definitions, impl/extension blocks, calls, imports, types; member and key uses of a name |
| `src/members.rs` | The members in a file's facts: declared fields and constant keys with their owner, uses with their qualifier |
| `src/js_modules.rs` | The names a JS/TS file imports and exports |
| `src/js_scopes.rs` | The names bound by the functions and blocks of a JS/TS file, and how they are looked up (in Rust too) |
| `src/js_values.rs` | The names and paths a JS/TS file uses as values, with what binds their first name |
| `src/python_scopes.rs` | The names bound by the functions, classes and comprehensions of a Python file, and those it imports |
| `src/python_values.rs` | The names and paths a Python file uses as values, with what binds their first name |
| `src/rust_names.rs` | The `use` declarations and modules of a Rust file, the names bound by its functions and patterns, the variants of its enums and the names used as values |
| `src/go_names.rs` | The package and imports of a Go file, the names used as values, and the types of results and local names |
| `src/indexer.rs` | Repository walk, parallel extraction (rayon), cross-file resolution, graph construction, facts cache for incremental updates |
| `src/indexer/fields.rs` | Field nodes and the `reads`/`writes` edges to them |
| `src/indexer/aliases.rs` | What the names given by an import alias stand for in Rust and Python |
| `src/rust_macros.rs` | The calls, functions, constants and variants among the arguments of Rust macros |
| `src/indexer/macro_calls.rs` | The `calls` edges from the arguments of Rust macros |
| `src/indexer/rust_paths.rs` | What a Rust path means, followed through modules, `use` declarations and re-exports |
| `src/indexer/python_names.rs` | What an imported name stands for in Python, followed through packages |
| `src/indexer/go_packages.rs` | The Go packages of the repository, and what imports and names mean in them |
| `src/indexer/go_types.rs` | Whose method a Go call is, when the type of the value before it is known |
| `src/indexer/values.rs` | The `references` edges to the functions of Rust, Go, Python and JS/TS used as values, to the constants of Rust and Go, and to a Rust enum from its variants |
| `src/indexer/origins.rs` | The file declaring each name a JS/TS file imports, followed through barrels |
| `src/indexer/js_names.rs` | What a name used as a value stands for in JS/TS |
| `src/graph.rs` | Data model (nodes, edges), the `graph.cnav` format, in-memory indexes |
| `src/query.rs` | Graph analyses: search, neighbours, paths, outline, impact, module graph |
| `src/usages.rs` | `find_usages`: the uses of a field from its edges and those that may be its own, or every member and key use of a name (parsed on demand), grouped by enclosing symbol |
| `src/uses.rs` | `codenav uses`: the lines using some symbols or fields, with their code |
| `src/resolve.rs` | Node references (id, name, path) → a node; names found under another file, candidates for the errors |
| `src/import_uses.rs` | Where a symbol is imported by name, read from the statements behind the import edges |
| `src/git.rs` | The `git` commands, on the repository of a directory whatever the `GIT_*` variables of a hook say |
| `src/live.rs` | The served graph kept up to date in the background |
| `src/arguments.rs` | The names of a tool's arguments: the target under another name, unknown ones |
| `src/mcp.rs` | MCP JSON-RPC server on stdio and tool definitions |
| `src/test_git.rs` | Git for the tests, unit and integration: ignores the repository of a hook they run from |
| `src/lib.rs` | The library: the graph format always, everything else with the default `indexer` feature |
| `wasm/` | `graph.cnav` decoder in WebAssembly, built from the same code (for the VS Code extension) |

Adding a language: the grammar in `Cargo.toml`, a variant in `Lang`, a query following the
capture convention in `lang.rs` (optionally a member query, for fields and `find_usages`), and possibly
import resolution in `indexer.rs`.
`codenav ast file.ext` helps to find the node names.

## Known limits and roadmap

- Resolution by name: with very common names some calls stay unresolved or `ambiguous`. An
  optional integration with language servers (LSP/SCIP) would give compiler precision.
- An update re-parses only the modified files, but recomputes the links and communities of the
  whole repository (about 17 ms for one file in a 360-file repository, 50 ms with 13k symbols, in
  the background); resolving only what a change affects would make it faster on large
  repositories.
- Fields have nodes and `reads`/`writes` edges in TypeScript/JavaScript, Python and Rust, not in
  Go or Swift; not for Python attributes only set in methods (`self.x = …` in `__init__`), Rust enum
  variants and inline parameter types.
- Some uses of a field get no edge: constants reached through a module (`module.SHEETS.x`) or, in
  Python and Rust, imported with an alias (`import SHEETS as S`), `cls.x` in Python, JSX
  attributes (`<Card title="…">` does not write `Props.title`), and values whose type the code
  around does not name. `find_usages` without `of` lists them; with `of`, as `unattributed`, only
  those in files that reference the owner, which these often do not.
- Some uses of a function, type or constant get no edge, so `get_neighbors`, `impact_analysis` and
  the `symbols` of `find_usages` and `codenav uses` miss them: a function passed as a value in Swift
  (`list.map(far)`) or, in JS/TS, taken from a module loaded in a function (`await import('./a')`),
  from another script that shares its globals or from an object (`api.far`), a tuple struct used as
  a function in Rust (`map(Far)`), a method taken from a field or a result in Go (`s.inner.Far`,
  `New().Far`), from `super()` in Python or by destructuring `this` in JS/TS, a type named inside a
  Rust macro (`vec![Far { x: 1 }]`), the variables of a Python module, and calls
  through another name: a Go import alias (`s.Far()` after `s "app/store"`), a module (`ns.far()`
  after `import * as ns`), a default import with a name of its own when the module exports an
  expression (`export default memo(Card)`), and a destructured method whose type is only in the type
  of the function (`const Card: FC<Props> = ({ onPick }) => …`) or that comes from a nested pattern.
  The imports listed are those naming the symbol, or the name a re-export gives it: `export … from`,
  `export { far as f }` of an imported `far`, `pub use` and `__init__.py`, not `module.exports` or
  other Python modules.
- In a file with a syntax error some definitions can be missing or under the wrong parent. In JS/TS
  the `export`s after a function without its closing brace stay at the top level, but not those after
  a class method without it; a function of a block may be linked, as `inferred`, to uses outside it.
- A use may be linked to the wrong constant as `exact` when a class declared in a block has its name,
  or when a later `from x import *` covers the name imported from it; to a Python method, when only
  the instances cover it (`self.far = …`).
- A JS/TS name that a file both imports and takes from a module loaded in a function gets no edge
  there when it is assigned later (`let far; ({ far } = await import('./a'))`) or comes from a
  `Promise.all`.
- In JS/TS the methods called on a parameter with the name of its own type, `f(Store: Store)`, get
  no edge when `Store` is imported as a value, without `type`.
- HTTP (streamable) MCP transport for remote clients such as ChatGPT.
- Semantic search over symbols and docs beyond word synonyms.
- More languages: Java/Kotlin, C#, C/C++, Ruby, PHP.

## Tests

```sh
cargo test --workspace
```

The integration tests (`tests/graph.rs`) index the multi-language fixture in
`tests/fixtures/poly` and check the expected edges and the MCP handshake. The extension's tests
run with `npm test` in `vscode/` (see its README).

## License

[MIT](LICENSE)
