---
name: codenav
description: Navigate a repository as a code graph (files, symbols, calls, imports, inheritance) through the codenav MCP server. Use for architecture questions, "who calls X", "how are A and B connected", "who reads this field or object key", the impact of a change, which tests to run after it, and dependency cycles, in Rust, Python, TypeScript/JavaScript, Go and Swift repositories. Also use when the user asks to install or set up codenav.
license: MIT
---

# codenav

codenav indexes a repository into a graph and serves it over MCP. One graph query replaces
many rounds of grep and file reads when the question is about how code relates. Answers are
compact and cut to a token budget.

Prefer it for questions about **structure**. In TypeScript/JavaScript, Python and Rust the fields
of types and the keys of constants are nodes too (`<file>::<Owner>::<field>`), and `find_usages`
says which symbols use a field, an object key or a string literal. Keep using grep and plain reads
for comments, partial strings, config files, languages it does not parse, and the fields of Go and
Swift types.

## Setup

Skip this if the `codenav` MCP tools are already available.

1. Check for the binary: `codenav --version`.
2. If it is missing, install it with one of:
   - `cargo install codenav --locked` (needs Rust 1.88 or later);
   - a prebuilt binary from <https://github.com/Oni-zerone/codenav/releases/latest>, placed
     on the `PATH`.
3. Register the server for the repository. Ask before changing a config file the user shares
   with a team.

   **Claude Code**, for the current repository:

   ```sh
   claude mcp add codenav -- codenav serve "$(pwd)"
   ```

   **Claude Code**, shared with the team, in `.mcp.json` at the root of the project:

   ```json
   { "mcpServers": { "codenav": { "command": "codenav", "args": ["serve", "."] } } }
   ```

   **Claude Desktop**, in `claude_desktop_config.json` (use absolute paths):

   ```json
   { "mcpServers": { "codenav": { "command": "/absolute/path/to/codenav", "args": ["serve", "/path/to/repo"] } } }
   ```

   **Codex CLI**, in `~/.codex/config.toml`:

   ```toml
   [mcp_servers.codenav]
   command = "codenav"
   args = ["serve", "/path/to/repo"]
   ```

4. MCP clients load servers at startup, so tell the user to restart the session.

`serve` builds the index on first use and keeps it up to date while it runs. The index lives
in `.codenav/`, which ignores itself in Git, so there is nothing to commit.

**Without MCP**, every tool also runs from the shell, which works straight after installing:

```sh
codenav tool explore '{"question":"how are users created"}' /path/to/repo
```

**From the shell, instead of `grep -rn "a\|b"`** for the uses of symbols and fields:

```sh
codenav uses UserService createUser Machine::still --no-tests
```

One line per use (`file:line: code`), grouped by name with the definition first; `[inferred]` and
`[ambiguous]` mark the uses that are not certain. It takes names, ids and fields; an ambiguous name
lists its ids. `--path` is the repository, `--limit N` lists more than 50 uses per name. It fails
only when no name was resolved. `no uses found` is not proof: see "no result" below.

## Which tool to use

| Question | Tool |
|---|---|
| What is this repository? Where do I start? | `graph_overview`, then `module_graph` |
| How does X work? (start here for specific code) | `explore` with `question` |
| Where is X defined? What is its node id? | `search_symbols` |
| What is this symbol: signature, doc, relations, source? | `get_symbol` |
| Who calls X? | `get_neighbors` with `id`, `direction: "in"`, `edge_kinds: ["calls"]` |
| Who reads or writes this field? Where is this object key or string used? | `find_usages` with `name` and `of` (the type or constant declaring it), or just `name` for every use |
| What does X depend on? | `get_neighbors` with `direction: "out"`, `depth: 2` |
| How are A and B connected? | `find_paths` |
| What is in this file? | `file_outline` (`detail: "names"` for less, `"full"` for docs) |
| What breaks if I change X? | `impact_analysis` (X can be a field, `<file>::<Owner>::<field>`: only then its `ambiguous` uses count too) |
| What does my current diff affect? | `diff_impact` (`base: "main"` for a branch, `staged: true` for the index, `path` for one directory, its tests included wherever they are); for a changed field it lists the field, and as affected also what depends on its type or constant; a large diff starts with changed and affected directories and the tests to run |
| Which tests should I run? | `tests_for` |
| Are there dependency cycles? | `find_cycles` (`level: "module"` for directories) |
| Which parts form a real component? | `get_community` |
| What deserves a closer look? | `insights` |
| Can I trust these links? | `audit_edges` |
| Show me these lines | `read_code` |

Wherever a tool takes an `id`, a unique name (`Graph::load`, `UserService`) or a file path also
works. When the name is ambiguous the tool answers with the candidate ids. `file_outline` names
symbols relative to the file: the id of `name` is `<file>::<name>`. When it says `read_code is
cheaper`, the file is smaller than its outline: read it instead. Over the budget it keeps the
importers and names the symbols without signatures (`cut: symbol details`).

Tools about one symbol or file take it as `id`, `path`, `file`, `symbol` or `name` alike; elsewhere
these names mean what the tool documents (`path` is a filter in `search_symbols`). An answer starting
with ``note: unknown and ignored: `x` `` did not use the argument `x`: check its name and call again.

A `<file>::<name>` with the wrong file still answers when one symbol has that name, or that file
uses only one of those that do: the result starts with `note: resolved to <id> (not in <file>)`,
so check the note before trusting the file you assumed. When the symbol is in that file after
all (a path given by its tail, a member given without its owner) the note is just `resolved to
<id>`; it says so when the name found differs in case. With several namesakes left the error
lists them (`did you mean:`, nearest file first); when the file exists but the name is defined
nowhere, it lists the closest names in that file.
Only a wrong file is replaced: `Client::run` is never answered with `Server::run`, just suggested.

## Working well with the results

- **Start broad, then narrow.** Use `explore` before chaining `search_symbols`, `get_symbol`
  and `get_neighbors`: it often answers in one call. If it returns `low_confidence: true`, the
  question barely matched the code, so retry with names from the code, or pass `seeds`.
- **Respect the budget.** Output defaults to about 2000 tokens; a result up to 25% over the
  budget still comes back whole. When it is cut, the first line gives the `token_budget` needed
  to see everything, the sections left out (`; cut: indirect, tests`) and a hint to narrow the
  request. Narrow first, and raise `token_budget` (up to 100000) only if you need the rest.
  `format: "json"` returns the full structured result with no budget, except in `explore` and
  `read_code`.
- **`limit` is not the budget.** In `impact_analysis` and `tests_for`, a `beyond_limit` line says
  what `limit` left out and the `limit` that brings it back; `token_budget` does not. The test
  files are all named anyway in `tests_by_directory`, unless the answer is cut or has no
  `tests_by_directory`: then raise `token_budget`.
- **No tests found is not "untested".** `tests_for` does not see tests that launch the program or
  read files as text: with `test_files: 0`, look for those before writing new ones.
- **Check the confidence.** Calls are resolved by name, without a type checker, so an edge can
  be wrong. Answers label edges that are not `exact`:
  - `inferred`: one candidate, found by proximity or unique in the repository;
  - `ambiguous`: one of several same-named candidates, possibly a false positive.

  Pass `min_confidence: "exact"` or `"inferred"` to `get_neighbors`, `find_paths`,
  `impact_analysis`, `explore` or `diff_impact` to follow only surer edges. `tests_for` and
  `find_cycles` already default to `inferred`. Before stating an `ambiguous` link as fact, check
  it with `read_code`.
- **Members instead of grep.** For a field, key or string, call `find_usages` rather than
  grep followed by reading the files: each use comes with its enclosing symbol, `kind` and lines.
  - With `of` (`Machine`, or the field `src/types.ts::Machine::still`): `usages` are linked to that
    field; `unattributed` are uses of the name with no known owner in the files that reference it
    (a cut answer loses them first: raise `token_budget`).
  - Without `of`: every use of the name, whatever declares it, strings included; `of` in a use says
    whose field it is, when known. For a common name (`id`, `status`) start with `of`.
  - `symbols`, when present: the functions, types and constants with that name, each with its id and
    its own uses (calls, references, imports). An empty `usages` does not mean they are unused, nor
    does `uses: []`: see "no result" below.
  - Before renaming or removing a field, check the `unattributed` uses with `read_code`, then call
    again without `of` and check the uses with no `of`: only there are those in other files through
    a Python or Rust import alias, `module.SHEETS.x`, a JSX attribute or a value of unknown type.
  - `impact_analysis` on the field's id instead tells what breaks: also who calls the code using it.

  `file_outline` and `get_symbol` list the fields of a type by name (`fields: [a, b, …(+5)]`;
  `file_outline` with `detail: "full"` gives all of them with their signatures).
- **Treat "no result" with care.** Dynamic dispatch, reflection and generated code can hide
  callers. A function passed as a value (`xs.map(far)`) is `referenced_by`, not `called_by`, in Rust,
  Go, Python and JS/TS (`onClick={far}`, `{ far }`); in Swift the graph does not link it, nor does it
  link what a JS/TS function takes from a module it loads, types named inside Rust macros (calls
  there are `inferred`), the variables of a Python module, and calls through `ns.far()` or a Go
  import alias.
  Before you delete code on the strength of an empty answer, confirm with grep.
- **Several repositories.** With `codenav serve repo-a repo-b`, call `list_projects` and pass
  `project` to any tool. Without it, tools answer about the first repository.
- **Stale results.** The graph refreshes by itself. `graph_overview` shows the state of the
  index, and `reindex` rebuilds it from scratch if something looks wrong.
