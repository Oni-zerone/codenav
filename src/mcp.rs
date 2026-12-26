//! Minimal MCP server over stdio (newline-delimited JSON-RPC 2.0), exposing the code
//! graph as tools. Logs go to stderr: stdout is reserved for protocol messages.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use crate::arguments::{self, Missing};
use crate::cycles;
use crate::diff_impact::{self, DiffSource};
use crate::embeddings::Embeddings;
use crate::explore;
use crate::graph::{Confidence, EdgeKind, Graph, SymKind};
use crate::indexer::{self, IndexOptions};
use crate::insights;
use crate::live::Live;
use crate::output;
use crate::packages;
use crate::query::{self, Direction, EdgeFilter};
use crate::resolve;
use crate::tests_for;
use crate::usages;
use crate::vcs;
use std::sync::Arc;

const PROTOCOL_VERSION: &str = "2025-06-18";

const INSTRUCTIONS: &str = "codenav exposes a pre-built graph of this repository. \
Nodes are files, symbols (classes, structs, interfaces/traits/protocols, functions, methods, ...) \
with their fields (of types, and keys of constants: `<file>::<Owner>::<field>`), \
external packages and JS/TS runtime globals (global:localStorage, global:fetch, ...: who uses them); \
edges are contains, imports, calls, inherits, references, and reads and writes of a field. \
Start with graph_overview or module_graph for the big picture (get_community for structural clusters); for a question about specific code \
call explore first, which returns the relevant subgraph in one call. Use search_symbols to get node ids, \
then get_symbol, get_neighbors, find_paths and impact_analysis to explore relations. \
For who uses a field, key or string call find_usages: with `of` (its owner) the uses linked to that field, then \
as `unattributed` those with no known owner in the files that reference it; without, every use of the name. \
An id naming the wrong file (`<file>::<name>`) still resolves when one symbol has that name, with a `note` \
saying where it is; otherwise the error lists the candidate ids. \
Call resolution is name-based, so each edge has a confidence: exact (same file, resolved import, \
self/type qualifier), inferred (found by proximity or unique in the repository) or ambiguous (one of \
several same-named candidates: may be a false positive, verify with read_code). Only non-exact edges \
are labelled. Pass min_confidence to get_neighbors, find_paths, impact_analysis or explore to follow \
only surer edges; audit_edges lists the guesses. \
When several repositories are served, pass `project` (a name from list_projects) to any tool; \
without it, tools answer about the first one.";

/// Graphs kept in memory at once by default (least recently used are dropped).
pub const DEFAULT_MAX_LOADED: usize = 4;

/// One repository's loaded state: the active project's is `Server::cur`, the others'
/// are parked in their `Project`.
struct State {
    /// The graph, kept up to date in the background when the server refreshes.
    live: Live,
    /// The graph this tool call answers from (the latest when the call started).
    graph: Arc<Graph>,
    /// insights for (graph build time in ms, top): costly, changes only on reindex.
    insights_cache: Option<((u64, usize), Value)>,
}

impl State {
    /// `watch`: refresh the graph in the background as sources change.
    fn new(root: PathBuf, graph: Graph, index_options: IndexOptions, watch: bool) -> State {
        let live = Live::new(root, graph, index_options, watch);
        State {
            graph: live.graph(),
            live,
            insights_cache: None,
        }
    }

    fn root(&self) -> &Path {
        self.live.root()
    }

    /// Answers from the latest graph from now on.
    fn sync(&mut self) {
        self.graph = self.live.graph();
    }
}

/// A served repository.
struct Project {
    name: String,
    root: PathBuf,
    /// Its state while another project is active; None when not loaded (or dropped).
    parked: Option<State>,
    last_used: u64,
}

/// How graphs are loaded: `--fresh` and `--hub-percentile` apply to every repository.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadOptions {
    pub fresh: bool,
    pub hub_percentile: Option<f64>,
}

/// What to show in place of an answer over its budget, and what of the answer it leaves
/// out even when it is not cut.
struct Shorter {
    view: Value,
    left_out: Vec<&'static str>,
}

/// A view that says by itself how it differs from the answer.
impl From<Value> for Shorter {
    fn from(view: Value) -> Shorter {
        Shorter {
            view,
            left_out: Vec::new(),
        }
    }
}

pub struct Server {
    /// The active project.
    cur: State,
    auto_refresh: bool,
    /// `graph_overview` warns about sources changed since the index (without
    /// auto-refresh, unless told not to look).
    source_check: bool,
    /// Served repositories; the first is the default, `active` the one in `cur`.
    projects: Vec<Project>,
    active: usize,
    /// Open repositories by path on demand, not only the ones given at startup.
    any_project: bool,
    max_loaded: usize,
    load_options: LoadOptions,
    clock: u64,
    /// Static word embeddings for explore's synonym matching (`--embeddings`).
    embeddings: Option<Embeddings>,
    /// A shorter view of the last tool's result, for a text answer over its budget.
    summary: Option<Shorter>,
    /// The section of `summary` that must not be cut when one of these other views can be
    /// shown whole instead.
    instead: Option<(&'static str, Vec<Value>)>,
    /// What the last tool did otherwise than the caller said (a node found somewhere else,
    /// an argument ignored): shown first in its answer.
    notes: Vec<String>,
}

impl Server {
    pub fn new(
        root: PathBuf,
        graph: Graph,
        auto_refresh: bool,
        index_options: IndexOptions,
    ) -> Self {
        let projects = vec![Project {
            name: project_name(&root, &[]),
            root: root.clone(),
            parked: None,
            last_used: 0,
        }];
        Server {
            cur: State::new(root, graph, index_options, auto_refresh),
            auto_refresh,
            source_check: !auto_refresh,
            projects,
            active: 0,
            any_project: false,
            max_loaded: DEFAULT_MAX_LOADED,
            load_options: LoadOptions::default(),
            clock: 0,
            embeddings: None,
            summary: None,
            instead: None,
            notes: Vec::new(),
        }
    }

    /// Serves another repository too; its graph is loaded on first use.
    pub fn add_project(&mut self, root: PathBuf) {
        if self.projects.iter().any(|p| p.root == root) {
            return;
        }
        let names: Vec<&str> = self.projects.iter().map(|p| p.name.as_str()).collect();
        let name = project_name(&root, &names);
        self.projects.push(Project {
            name,
            root,
            parked: None,
            last_used: 0,
        });
    }

    /// Lets `project` name any repository by path, not only the served ones.
    pub fn allow_any_project(&mut self, yes: bool) {
        self.any_project = yes;
    }

    /// Skips the walk of the repository `graph_overview` makes to warn about changed
    /// sources (`tool --no-refresh`).
    pub fn set_source_check(&mut self, check: bool) {
        self.source_check = check && !self.auto_refresh;
    }

    pub fn set_max_loaded(&mut self, n: usize) {
        self.max_loaded = n.max(1);
    }

    pub fn set_embeddings(&mut self, embeddings: Option<Embeddings>) {
        self.embeddings = embeddings;
    }

    /// Applies `--fresh` / `--hub-percentile` to the repositories loaded later.
    pub fn set_load_options(&mut self, opts: LoadOptions) {
        self.load_options = opts;
    }

    /// Makes the project named by the `project` argument (default: the first) active.
    fn select_project(&mut self, a: &Value) -> Result<()> {
        let idx = match opt_str(a, "project")? {
            None => 0,
            Some(p) => self.find_project(p)?,
        };
        self.switch_to(idx)
    }

    /// A served project by name or absolute path; with `--any-project`, a repository at an
    /// absolute path is added once its graph loads.
    fn find_project(&mut self, p: &str) -> Result<usize> {
        if let Some(i) = self.projects.iter().position(|x| x.name == p) {
            return Ok(i);
        }
        let names = || {
            let n: Vec<&str> = self.projects.iter().map(|x| x.name.as_str()).collect();
            n.join(", ")
        };
        // Relative paths would depend on where the client started the server.
        if !Path::new(p).is_absolute() {
            return Err(anyhow!(
                "unknown project `{p}`; pass a name ({}) or an absolute path",
                names()
            ));
        }
        let path = std::fs::canonicalize(p).ok();
        if let Some(i) = path
            .as_ref()
            .and_then(|c| self.projects.iter().position(|x| &x.root == c))
        {
            return Ok(i);
        }
        if !self.any_project {
            return Err(anyhow!(
                "unknown project `{p}`; served: {} (start the server with --any-project to \
                 open other repositories by path)",
                names()
            ));
        }
        // Only repositories: never index a whole home directory or filesystem.
        let root = path
            .filter(|c| c.join(".git").exists() || Graph::index_path(c).exists())
            .ok_or_else(|| anyhow!("`{p}` is not a repository (no .git and no codenav index)"))?;
        let state = self.load(root.clone())?;
        state.live.set_active(false);
        let taken: Vec<&str> = self.projects.iter().map(|x| x.name.as_str()).collect();
        let name = project_name(&root, &taken);
        self.projects.push(Project {
            name,
            root,
            parked: Some(state),
            last_used: 0,
        });
        Ok(self.projects.len() - 1)
    }

    fn load(&self, root: PathBuf) -> Result<State> {
        let opts = self.load_options;
        let (graph, index_options) =
            indexer::load_or_index(&root, opts.fresh, opts.hub_percentile, true)?;
        Ok(State::new(root, graph, index_options, self.auto_refresh))
    }

    /// Parks the active project and activates `idx`, loading its graph if needed. Graphs
    /// beyond `max_loaded` are dropped, least recently used first, before a new one loads
    /// (while it loads, the previously active one is still held).
    fn switch_to(&mut self, idx: usize) -> Result<()> {
        self.clock += 1;
        self.projects[idx].last_used = self.clock;
        if idx == self.active {
            return Ok(());
        }
        let loading = self.projects[idx].parked.is_none();
        // After the switch: the parked ones, plus the old active (parked), plus the new.
        let budget = self.max_loaded.saturating_sub(if loading { 1 } else { 0 });
        while 1 + self.projects.iter().filter(|p| p.parked.is_some()).count() > budget.max(1) {
            let Some(lru) = (0..self.projects.len())
                .filter(|&i| i != idx && self.projects[i].parked.is_some())
                .min_by_key(|&i| self.projects[i].last_used)
            else {
                break;
            };
            self.projects[lru].parked = None;
        }
        let next = match self.projects[idx].parked.take() {
            Some(state) => state,
            None => self.load(self.projects[idx].root.clone())?,
        };
        next.live.set_active(true);
        let old = std::mem::replace(&mut self.cur, next);
        old.live.set_active(false);
        let keep_old =
            1 + self.projects.iter().filter(|p| p.parked.is_some()).count() < self.max_loaded;
        self.projects[self.active].parked = keep_old.then_some(old);
        self.active = idx;
        Ok(())
    }

    /// Packages a project declares, from its graph (loaded, or its saved index).
    fn project_packages(&self, i: usize) -> Vec<packages::PackageRef> {
        if i == self.active {
            return self.cur.live.graph().packages.clone();
        }
        match &self.projects[i].parked {
            Some(state) => state.live.graph().packages.clone(),
            None => Graph::saved_packages(&self.projects[i].root),
        }
    }

    fn list_projects(&self) -> Value {
        json!(
            self.projects
                .iter()
                .enumerate()
                .map(|(i, p)| json!({
                    "name": p.name,
                    "root": p.root.display().to_string(),
                    "default": i == 0,
                    "active": i == self.active,
                    "loaded": i == self.active || p.parked.is_some(),
                    "packages": self
                        .project_packages(i)
                        .into_iter()
                        .map(|p| p.name)
                        .collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>()
        )
    }

    pub fn run(mut self) -> Result<()> {
        let stdin = io::stdin();
        let mut stdout = io::stdout().lock();
        for line in stdin.lock().lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let responses = match serde_json::from_str::<Value>(&line) {
                Ok(Value::Array(batch)) => {
                    batch.into_iter().filter_map(|m| self.handle(m)).collect()
                }
                Ok(msg) => self.handle(msg).into_iter().collect(),
                Err(e) => vec![error_response(
                    Value::Null,
                    -32700,
                    &format!("parse error: {e}"),
                )],
            };
            for r in responses {
                writeln!(stdout, "{}", serde_json::to_string(&r)?)?;
            }
            stdout.flush()?;
        }
        Ok(())
    }

    /// Returns `None` for notifications.
    fn handle(&mut self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let id = id?; // notifications (initialized, cancelled, ...) need no reply

        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL_VERSION),
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "listChanged": false, "subscribe": false },
                    "prompts": { "listChanged": false },
                },
                "serverInfo": { "name": "codenav", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                Ok(match self.call_tool(name, &args) {
                    Ok(text) => json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false,
                    }),
                    Err(e) => json!({
                        "content": [{ "type": "text", "text": format!("{e:#}") }],
                        "isError": true,
                    }),
                })
            }
            "resources/list" => Ok(json!({ "resources": resource_list() })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "resources/read" => match params.get("uri").and_then(Value::as_str) {
                None => Err((-32602, "resources/read needs a `uri` string".to_string())),
                Some(uri) => match RESOURCES.iter().find(|r| r.uri == uri) {
                    None => Err((-32002, format!("resource not found: {uri}"))),
                    Some(r) => {
                        // The tool's defaults, with a larger budget; a reader cannot narrow
                        // a resource, so a cut points to the tool instead.
                        let args = json!({ "token_budget": RESOURCE_TOKEN_BUDGET });
                        let hint = format!("call the {} tool with narrower arguments", r.tool);
                        match self.render_tool(r.tool, &args, &hint) {
                            Ok(text) => Ok(json!({ "contents": [{
                                "uri": r.uri,
                                "mimeType": "text/plain",
                                "text": text,
                            }] })),
                            Err(e) => Err((-32603, format!("{e:#}"))),
                        }
                    }
                },
            },
            "prompts/list" => Ok(json!({ "prompts": [architecture_review_definition()] })),
            "prompts/get" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                if name != "architecture-review" {
                    Err((-32602, format!("unknown prompt: {name}")))
                } else {
                    match params.get("arguments").and_then(|a| a.get("focus")) {
                        None | Some(Value::Null) => Ok(architecture_review(None)),
                        Some(Value::String(f)) => {
                            // Backticks would break the inline code it is quoted in.
                            let f = f.replace('`', "").trim().to_string();
                            Ok(architecture_review((!f.is_empty()).then_some(f.as_str())))
                        }
                        Some(v) => Err((-32602, format!("`focus` must be a string, got {v}"))),
                    }
                }
            }
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, m)) => error_response(id, code, &m),
        })
    }

    fn reindex(&mut self) -> Result<Value> {
        let stats = self.cur.live.reindex_full()?;
        self.cur.sync();
        Ok(json!({
            "files": stats.files,
            "symbols": stats.symbols,
            "edges": stats.edges,
            "communities": stats.communities,
            "parse_errors": stats.errors,
            "elapsed_ms": stats.elapsed.as_millis(),
        }))
    }

    /// Runs a tool and renders its result: plain text tools as is, structured ones as
    /// compact text cut to `token_budget`, or as full JSON with `format: "json"`.
    pub fn call_tool(&mut self, name: &str, a: &Value) -> Result<String> {
        let hint = match name {
            "find_usages" => usages::shorter_hint(matches!(opt_str(a, "of"), Ok(Some(_)))),
            // The default outline is cut to the names already.
            "file_outline" if !matches!(opt_str(a, "detail"), Ok(Some("signatures" | "full"))) => {
                "use get_symbol on the members you need"
            }
            _ => narrow_hint(name),
        };
        self.render_tool(name, a, hint)
    }

    /// A tool's answer as text (or JSON); `hint` says how to get a smaller one when cut.
    fn render_tool(&mut self, name: &str, a: &Value, hint: &str) -> Result<String> {
        // Listing projects must not switch to (and maybe load) the default one.
        if name != "list_projects" {
            self.select_project(a)?;
        }
        let format = opt_str(a, "format")?.unwrap_or("text").to_lowercase();
        anyhow::ensure!(
            format == "text" || format == "json",
            "format must be text or json, got `{format}`"
        );
        if format == "json" && matches!(name, "explore" | "read_code") {
            anyhow::bail!("`{name}` always returns text; format=json is not supported");
        }
        let budget = token_budget(a)?;
        let (a, ignored) = arguments::with_target(name, a)?;
        self.summary = None;
        self.instead = None;
        self.notes.clear();
        let unknown = unknown_arguments(name, &a);
        let v = self
            .run_tool(name, &a)
            .map_err(|e| name_unknown(e, &unknown))?;
        let mut notes = std::mem::take(&mut self.notes);
        notes.extend(ignored);
        if !unknown.is_empty() {
            notes.push(format!(
                "unknown and ignored: {}",
                arguments::quoted(&unknown)
            ));
        }
        let summary = self.summary.take();
        let instead = self.instead.take();
        Ok(match v {
            Value::String(text) => noted_text(text, &notes),
            v if format == "json" => serde_json::to_string(&with_notes(v, &notes))?,
            v => {
                let text = noted_lines(&v, &notes).join("\n");
                if output::fits_whole(text.len(), budget) {
                    text
                } else {
                    // Too long: the tool's summary, if it has one, so what gets cut matters least.
                    let shorter = summary.unwrap_or_else(|| Shorter::from(v));
                    let view = &shorter.view;
                    let whole = output::Whole {
                        bytes: text.len(),
                        left_out: &shorter.left_out,
                    };
                    instead
                        .and_then(|(kept, views)| whole_instead(view, kept, &views, &notes, budget))
                        .unwrap_or_else(|| fit_noted(view, &notes, whole, budget, hint))
                }
            }
        })
    }

    fn run_tool(&mut self, name: &str, a: &Value) -> Result<Value> {
        if name == "reindex" {
            return self.reindex();
        }
        if name == "list_projects" {
            return Ok(json!({ "projects": self.list_projects() }));
        }
        // diff_impact and find_usages match lines of the current files to the graph's: it
        // must reflect them. Other tools answer from the latest graph, refreshed in the
        // background.
        if matches!(name, "diff_impact" | "find_usages") {
            self.cur.live.refresh()?;
        }
        self.cur.sync();
        if name == "insights" {
            let key = (
                self.cur.graph.indexed_at_ms,
                uint(a, "top", 10)?.clamp(1, 50),
            );
            if let Some((k, v)) = &self.cur.insights_cache
                && *k == key
            {
                return Ok(v.clone());
            }
            let v = insights::insights(&self.cur.graph, key.1);
            self.cur.insights_cache = Some((key, v.clone()));
            return Ok(v);
        }
        let g = &self.cur.graph;
        match name {
            "graph_overview" => {
                let mut v = query::overview(g, uint(a, "top", 15)?);
                // With auto-refresh, stale sources are re-indexed on their own.
                v["index"] = vcs::index_state(g, self.cur.root(), self.source_check);
                if self.cur.live.reindexing() {
                    v["index"]["reindexing"] = json!(true);
                }
                Ok(v)
            }
            "get_community" => {
                let (c, from) = match a.get("community").filter(|v| !v.is_null()) {
                    Some(_) => (uint(a, "community", 0)?, None),
                    None => {
                        anyhow::ensure!(
                            a.get("id").is_some_and(Value::is_string),
                            Missing::other(
                                "pass `id` (a node in the community) or `community` (its number)"
                            )
                        );
                        let i = node_arg(g, a, "id", &mut self.notes)?;
                        let c = g.nodes[i].community.ok_or_else(|| {
                            anyhow!(
                                "`{}` has no community (external packages are not clustered)",
                                g.nodes[i].id
                            )
                        })?;
                        (c as usize, Some(i))
                    }
                };
                anyhow::ensure!(
                    c < g.communities.len(),
                    "no community {c}: there are {} (0-{})",
                    g.communities.len(),
                    g.communities.len().saturating_sub(1)
                );
                Ok(query::community(
                    g,
                    c as u32,
                    from,
                    uint(a, "limit", 30)?.max(1),
                ))
            }
            "module_graph" => Ok(query::module_graph(
                g,
                uint(a, "depth", 2)?.max(1),
                uint(a, "min_weight", 1)? as u32,
            )),
            "explore" => {
                let mode = match opt_str(a, "mode")?.unwrap_or("bfs").to_lowercase().as_str() {
                    "bfs" => explore::Mode::Bfs,
                    "dfs" => explore::Mode::Dfs,
                    m => return Err(anyhow!("mode must be bfs or dfs, got `{m}`")),
                };
                let direction = match opt_str(a, "direction")? {
                    Some(d) => Direction::parse(&d.to_lowercase())
                        .ok_or_else(|| anyhow!("direction must be in/out/both"))?,
                    // DFS follows dependency chains forward by default.
                    None if mode == explore::Mode::Dfs => Direction::Out,
                    None => Direction::Both,
                };
                let kinds = edge_kinds(a)?;
                let seeds = list(a, "seeds")?;
                let question = match opt_str(a, "question")? {
                    Some(question) => question,
                    None if seeds.is_empty() => {
                        anyhow::bail!(Missing::required("question"))
                    }
                    None => "",
                };
                let text = explore::explore(
                    g,
                    question,
                    &seeds,
                    &explore::Options {
                        mode,
                        depth: uint(a, "depth", 2)?.clamp(1, 6) as u32,
                        direction,
                        kinds: &kinds,
                        min_confidence: min_confidence(a)?,
                        token_budget: token_budget(a)?,
                        embeddings: self.embeddings.as_ref(),
                    },
                )
                .map_err(|e| {
                    // No node matches: the question may name a member nothing indexed declares.
                    if !e.is::<explore::NoMatch>() {
                        return e;
                    }
                    let words = explore::member_words(question);
                    match usages::pointer(g, self.cur.root(), &words) {
                        Some(pointer) => anyhow!("{e}; {pointer}"),
                        None => e,
                    }
                })?;
                Ok(Value::String(text))
            }
            "search_symbols" => {
                let kinds = list(a, "kinds")?
                    .iter()
                    .map(|k| SymKind::parse(k).ok_or_else(|| anyhow!("unknown kind `{k}`")))
                    .collect::<Result<Vec<_>>>()?;
                let q = a.get("query").and_then(Value::as_str).unwrap_or("");
                let mut v = query::search(
                    g,
                    q,
                    &kinds,
                    a.get("path").and_then(Value::as_str),
                    uint(a, "limit", 20)?,
                );
                // No node has the name: it may be a member nothing indexed declares.
                if let Some(note) = v["note"].as_str()
                    && let Some(pointer) = usages::pointer(g, self.cur.root(), &[q.trim()])
                {
                    v["note"] = json!(format!("{note}; {pointer}"));
                }
                if v["results"] == json!([])
                    && let Some(hint) = alternatives_hint(q)
                {
                    let note = v["note"].as_str().map(|n| format!("{n}; "));
                    v["note"] = json!(note.unwrap_or_default() + &hint);
                }
                Ok(v)
            }
            "find_usages" => {
                let of = match opt_str(a, "of")? {
                    Some(_) => Some(node_arg(g, a, "of", &mut self.notes)?),
                    None => None,
                };
                let name = match (opt_str(a, "name")?, of) {
                    (Some(name), _) => name.trim(),
                    (None, Some(field)) if g.is_field(field) => &g.nodes[field].name,
                    _ => anyhow::bail!(Missing::other("pass `name`, or a field as `of`")),
                };
                anyhow::ensure!(!name.is_empty(), "`name` must not be empty");
                Ok(usages::find_usages(
                    g,
                    self.cur.root(),
                    name,
                    of,
                    uint(a, "limit", 100)?.max(1),
                ))
            }
            "get_symbol" => {
                let i = node_arg(g, a, "id", &mut self.notes)?;
                let code = opt_bool(a, "include_code")?.unwrap_or(true);
                let mut v = query::symbol_details(g, self.cur.root(), i, code);
                // An external package that another served project declares (same
                // ecosystem as the files importing it): say which.
                if g.nodes[i].kind == SymKind::External
                    && let Some(kind) = external_ecosystem(g, i)
                {
                    let name = g.nodes[i].name.clone();
                    let provider =
                        (0..self.projects.len())
                            .filter(|&k| k != self.active)
                            .find(|&k| {
                                self.project_packages(k)
                                    .iter()
                                    .any(|p| p.kind == kind && p.name == name)
                            });
                    if let Some(k) = provider {
                        v["provided_by_project"] = json!(self.projects[k].name);
                    }
                }
                Ok(v)
            }
            "get_neighbors" => {
                let i = node_arg(g, a, "id", &mut self.notes)?;
                let dir = a
                    .get("direction")
                    .and_then(Value::as_str)
                    .map(|d| {
                        Direction::parse(d).ok_or_else(|| anyhow!("direction must be in/out/both"))
                    })
                    .transpose()?
                    .unwrap_or(Direction::Both);
                Ok(query::neighbors(
                    g,
                    i,
                    dir,
                    EdgeFilter {
                        kinds: &edge_kinds(a)?,
                        min: min_confidence(a)?,
                    },
                    uint(a, "depth", 1)?.clamp(1, 5) as u32,
                    uint(a, "limit", 60)?,
                ))
            }
            "find_paths" => {
                let from = node_arg(g, a, "from", &mut self.notes)?;
                let to = node_arg(g, a, "to", &mut self.notes)?;
                Ok(query::find_paths(
                    g,
                    from,
                    to,
                    EdgeFilter {
                        kinds: &edge_kinds(a)?,
                        min: min_confidence(a)?,
                    },
                    opt_bool(a, "directed")?.unwrap_or(false),
                    uint(a, "max_depth", 6)?.clamp(1, 12) as u32,
                    uint(a, "max_paths", 3)?.clamp(1, 20),
                ))
            }
            "file_outline" => {
                let i = resolve::strict(g, &string(a, "path")?)?;
                let file = if g.nodes[i].kind == SymKind::File {
                    i
                } else {
                    g.file_of(i).ok_or_else(|| anyhow!("node has no file"))?
                };
                let detail = match opt_str(a, "detail")? {
                    None => None,
                    Some(s) => Some(query::Detail::parse(s).ok_or_else(|| {
                        anyhow!("detail must be names, signatures or full, got `{s}`")
                    })?),
                };
                let path = self.cur.root().join(&g.nodes[file].id);
                let bytes = std::fs::metadata(path).ok().map(|m| m.len() as usize);
                let outline = query::file_outline(g, file, detail, bytes);
                let budget = token_budget(a)? * output::CHARS_PER_TOKEN;
                let (view, left_out) =
                    query::outline_over_budget(g, file, detail, &outline, budget);
                self.summary = Some(Shorter { view, left_out });
                Ok(outline)
            }
            "impact_analysis" => {
                let i = node_arg(g, a, "id", &mut self.notes)?;
                let depth = uint(a, "depth", 3)?.clamp(1, 8) as u32;
                let limit = uint(a, "limit", 200)?;
                let impact = query::impact_of(g, i, depth, min_confidence(a)?);
                self.summary = Some(impact.summary(g, limit).into());
                self.instead = Some((query::DIRECT, impact.within_limit(g, limit)));
                Ok(impact.full(g, limit))
            }
            "diff_impact" => {
                let staged = opt_bool(a, "staged")?.unwrap_or(false);
                let source = match opt_str(a, "base")? {
                    Some(_) if staged => {
                        return Err(anyhow!("pass either `base` or `staged`, not both"));
                    }
                    Some(b) => DiffSource::Base(b.to_string()),
                    None if staged => DiffSource::Staged,
                    None => DiffSource::WorkingTree,
                };
                let opts = diff_impact::Options {
                    depth: uint(a, "depth", 3)?.clamp(1, 8) as u32,
                    limit: uint(a, "limit", 200)?.max(1),
                    min: min_confidence(a)?,
                    path: opt_str(a, "path")?,
                };
                let impact = diff_impact::diff_impact(g, self.cur.root(), &source, &opts)?;
                self.summary = Some(impact.summary(g).into());
                Ok(impact.full(g))
            }
            "tests_for" => {
                let i = node_arg(g, a, "id", &mut self.notes)?;
                // Guesses among same-named candidates would list unrelated tests.
                let min = match opt_str(a, "min_confidence")? {
                    Some(c) => parse_confidence(c)?,
                    None => Confidence::Inferred,
                };
                let depth = uint(a, "depth", 4)?.clamp(1, 8) as u32;
                let limit = uint(a, "limit", 50)?.max(1);
                let tests = tests_for::find_tests(g, i, depth, min);
                self.summary = Some(tests.summary(g, limit).into());
                Ok(tests.full(g, limit))
            }
            "find_cycles" => {
                let level = match opt_str(a, "level")?.unwrap_or("file") {
                    "file" => cycles::Level::File,
                    "module" => cycles::Level::Module(uint(a, "depth", 2)?.max(1)),
                    l => return Err(anyhow!("level must be file or module, got `{l}`")),
                };
                let kinds = match edge_kinds(a)? {
                    k if k.is_empty() => vec![EdgeKind::Imports],
                    k if k.contains(&EdgeKind::Contains) => {
                        return Err(anyhow!(
                            "find_cycles follows dependencies: contains is not one"
                        ));
                    }
                    k => k,
                };
                let max_length = uint(a, "max_length", 6)?;
                anyhow::ensure!(
                    (2..=20).contains(&max_length),
                    "max_length must be between 2 and 20"
                );
                let limit = uint(a, "limit", 20)?;
                anyhow::ensure!(limit >= 1, "limit must be at least 1");
                let min = match opt_str(a, "min_confidence")? {
                    Some(c) => parse_confidence(c)?,
                    None => Confidence::Inferred,
                };
                Ok(cycles::find_cycles(
                    g,
                    level,
                    EdgeFilter { kinds: &kinds, min },
                    max_length,
                    limit,
                ))
            }
            "audit_edges" => {
                let level = match opt_str(a, "confidence")? {
                    Some(c) => parse_confidence(c)?,
                    None => Confidence::Ambiguous,
                };
                Ok(query::audit_edges(
                    g,
                    level,
                    opt_str(a, "path")?,
                    &edge_kinds(a)?,
                    uint(a, "limit", 100)?,
                ))
            }
            "read_code" => {
                let file = string(a, "file")?;
                let start = uint(a, "start_line", 1)? as u32;
                let end = uint(a, "end_line", start as usize + 80)? as u32;
                let path = self
                    .cur
                    .root()
                    .join(&file)
                    .canonicalize()
                    .with_context(|| format!("cannot read `{file}`"))?;
                anyhow::ensure!(
                    path.starts_with(self.cur.root().canonicalize()?),
                    "path outside repository"
                );
                let code = query::read_lines(self.cur.root(), &file, start, end)
                    .ok_or_else(|| anyhow!("cannot read {file}"))?;
                let lines: Vec<Vec<String>> = code.lines().map(|l| vec![l.to_string()]).collect();
                Ok(Value::String(output::fit_blocks(
                    &file,
                    &lines,
                    token_budget(a)?,
                    "lines",
                    "request a smaller line range",
                )))
            }
            _ => Err(anyhow!("unknown tool `{name}`")),
        }
    }
}

/// The node a tool's argument names. One found somewhere else than the reference said
/// (`resolve::resolve`) leaves a note in `notes`, for the answer.
fn node_arg(g: &Graph, a: &Value, key: &str, notes: &mut Vec<String>) -> Result<usize> {
    let found = resolve::resolve(g, &string(a, key)?)?;
    notes.extend(found.note);
    Ok(found.node)
}

/// For a search that found nothing: how to look for each name of a `a|b` query, written as
/// for grep.
fn alternatives_hint(query: &str) -> Option<String> {
    let names: Vec<&str> = query
        .split('|')
        .map(|n| n.trim_end_matches('\\').trim())
        .filter(|n| !n.is_empty())
        .collect();
    (query.contains('|') && !names.is_empty()).then(|| {
        format!(
            "`|` does not separate names: search for one at a time, or list the uses of all with `codenav uses {}` in a shell",
            names.join(" ")
        )
    })
}

/// The arguments of a call that the schema of the tool does not have.
fn unknown_arguments<'a>(tool: &str, a: &'a Value) -> Vec<&'a str> {
    let tools = tool_definitions();
    tools
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["name"] == tool)
        .map(|t| arguments::unknown(tool, a, &t["inputSchema"]["properties"]))
        .unwrap_or_default()
}

/// Adds the unknown arguments to the error about a missing one: one of them is probably
/// that argument under a wrong name.
fn name_unknown(e: anyhow::Error, unknown: &[&str]) -> anyhow::Error {
    if unknown.is_empty() || !e.is::<Missing>() {
        return e;
    }
    anyhow!("{e} (got {})", arguments::quoted(unknown))
}

/// A plain text answer, after one `note:` line for `notes`.
fn noted_text(text: String, notes: &[String]) -> String {
    if notes.is_empty() {
        return text;
    }
    format!("note: {}\n{text}", notes.join("; "))
}

/// A tool's answer as lines of text, after one `note:` line for `notes`. A note of the
/// answer itself stays where it is, on its own line.
fn noted_lines(v: &Value, notes: &[String]) -> Vec<String> {
    noted_sections(v, notes)
        .into_iter()
        .flat_map(|s| s.lines)
        .collect()
}

/// A view of a tool's `whole` answer cut to `budget` by sections (`output::fit_view`),
/// with the `note:` line for `notes` as the first one, so it stays first under the notice.
fn fit_noted(
    v: &Value,
    notes: &[String],
    whole: output::Whole,
    budget: usize,
    hint: &str,
) -> String {
    output::fit_view("", &noted_sections(v, notes), Some(whole), budget, hint)
}

/// The first of `views` that `budget` shows whole, if it would cut the section `kept` of
/// `view`.
fn whole_instead(
    view: &Value,
    kept: &str,
    views: &[Value],
    notes: &[String],
    budget: usize,
) -> Option<String> {
    if output::keeps_whole(&noted_sections(view, notes), kept, budget) {
        return None;
    }
    let mut texts = views.iter().map(|v| noted_lines(v, notes).join("\n"));
    texts.find(|text| output::fits_whole(text.len(), budget))
}

/// The sections of a tool's answer: one `resolution` section with the `note:` line for
/// `notes`, if any, then a section per top-level field (or the whole answer if it is
/// not an object).
fn noted_sections(v: &Value, notes: &[String]) -> Vec<output::Section> {
    let mut sections = Vec::new();
    if !notes.is_empty() {
        sections.push(output::Section {
            name: "resolution".into(),
            lines: output::to_lines(&json!({ "note": notes.join("; ") })),
        });
    }
    match v {
        Value::Object(m) => sections.extend(output::sections(m)),
        v => sections.push(output::Section {
            name: "result".into(),
            lines: output::to_lines(v),
        }),
    }
    sections
}

/// A tool's JSON answer with `notes` as its first field. An object has one `note`: a
/// note of the answer itself follows them in that field.
fn with_notes(v: Value, notes: &[String]) -> Value {
    let mut fields = match v {
        Value::Object(fields) if !notes.is_empty() => fields,
        v => return v,
    };
    let own = fields.shift_remove("note");
    let note: Vec<&str> = notes
        .iter()
        .map(String::as_str)
        .chain(own.as_ref().and_then(Value::as_str))
        .collect();
    let mut out = serde_json::Map::new();
    out.insert("note".into(), json!(note.join("; ")));
    out.extend(fields);
    Value::Object(out)
}

fn token_budget(a: &Value) -> Result<usize> {
    Ok(uint(a, "token_budget", output::DEFAULT_TOKEN_BUDGET)?
        .clamp(output::MIN_TOKEN_BUDGET, output::MAX_TOKEN_BUDGET))
}

/// How to get a smaller answer from each tool, shown when its output is cut.
fn narrow_hint(tool: &str) -> &'static str {
    match tool {
        "get_symbol" => "pass include_code=false, or use get_neighbors with edge_kinds",
        "get_neighbors" => "narrow with direction, edge_kinds, depth or limit",
        "search_symbols" => "narrow with kinds, path or limit",
        "file_outline" => "pass detail=names, or use get_symbol on the members you need",
        "impact_analysis" => "lower depth or limit",
        "module_graph" => "lower depth or raise min_weight",
        "get_community" => "lower limit",
        "audit_edges" => "narrow with path or edge_kinds, or lower limit",
        "find_cycles" => "lower limit or max_length",
        "tests_for" => "lower depth or limit, or raise min_confidence",
        "insights" => "lower top",
        "diff_impact" => "narrow with path, lower depth or limit, or raise min_confidence",
        "find_paths" => "lower max_paths or restrict edge_kinds",
        _ => "narrow the request",
    }
}

/// A resource: a fixed read-only view, one tool's answer with its default arguments.
struct Resource {
    uri: &'static str,
    name: &'static str,
    description: &'static str,
    tool: &'static str,
}

/// Resources are larger than a default tool answer: they are read once, as context.
const RESOURCE_TOKEN_BUDGET: usize = 8000;

const RESOURCES: &[Resource] = &[
    Resource {
        uri: "codenav://overview",
        name: "Repository overview",
        description: "Index state, languages, counts, most depended-on symbols and files, external dependencies, largest communities (graph_overview).",
        tool: "graph_overview",
    },
    Resource {
        uri: "codenav://modules",
        name: "Module graph",
        description: "Directories as components and the dependencies between them (module_graph, depth 2).",
        tool: "module_graph",
    },
    Resource {
        uri: "codenav://insights",
        name: "Insights",
        description: "Surprising connections, bridge nodes between communities and suggested questions (insights).",
        tool: "insights",
    },
    Resource {
        uri: "codenav://cycles",
        name: "Import cycles",
        description: "Import cycles between files (find_cycles).",
        tool: "find_cycles",
    },
    Resource {
        uri: "codenav://audit",
        name: "Resolver audit",
        description: "Edge counts by confidence and the edges guessed by name, to verify (audit_edges).",
        tool: "audit_edges",
    },
];

fn resource_list() -> Value {
    json!(
        RESOURCES
            .iter()
            .map(|r| json!({
                "uri": r.uri,
                "name": r.name,
                "description": r.description,
                "mimeType": "text/plain",
            }))
            .collect::<Vec<_>>()
    )
}

fn architecture_review_definition() -> Value {
    json!({
        "name": "architecture-review",
        "description": "Review the architecture of this repository (or of one area) with codenav's tools: components, dependencies, cycles, hotspots, risky guesses.",
        "arguments": [{
            "name": "focus",
            "description": "Optional area to concentrate on: a directory, file or symbol.",
            "required": false,
        }],
    })
}

fn architecture_review(focus: Option<&str>) -> Value {
    let scope = match focus {
        Some(f) => format!(
            "Concentrate on `{f}`: locate it with search_symbols or file_outline, and read the rest \
             of the repository only as far as it explains `{f}`.\n\n"
        ),
        None => String::new(),
    };
    let text = format!(
        "Review the architecture of this repository using the codenav tools.\n\n{scope}\
         1. Call graph_overview (also offered as the codenav://overview resource): languages, size, central symbols, \
         largest communities, and whether the index matches the current commit.\n\
         2. Call module_graph, then get_community on the largest communities: what the real \
         components are, and where they differ from the directory layout.\n\
         3. Call find_cycles (level file, then module) and say which cycles look accidental.\n\
         4. Call insights: explain the bridge nodes and the surprising connections. Verify every \
         edge marked ambiguous or inferred with read_code before relying on it.\n\
         5. For the most central symbols, call impact_analysis and tests_for to judge how risky \
         and how covered a change there would be.\n\n\
         Report: the components and their responsibilities, dependency problems (cycles, \
         unexpected couplings, overloaded hubs), and concrete suggestions, each citing the files \
         and symbols involved."
    );
    let description = match focus {
        Some(f) => format!("Architecture review of {f}"),
        None => "Architecture review".to_string(),
    };
    json!({
        "description": description,
        "messages": [{ "role": "user", "content": { "type": "text", "text": text } }],
    })
}

/// The ecosystem of an external package, from the files importing it.
fn external_ecosystem(g: &Graph, ext: usize) -> Option<packages::PackageKind> {
    // A runtime global (`localStorage`) is no package.
    if g.nodes[ext].id.starts_with("global:") {
        return None;
    }
    g.in_edges[ext].iter().find_map(|&e| {
        let edge = &g.edges[e];
        let lang = g.nodes[edge.from].lang?;
        match lang.family() {
            "js" => Some(packages::PackageKind::Npm),
            "rust" => Some(packages::PackageKind::Crate),
            _ => None,
        }
    })
}

/// A short unique name for a repository: its directory name, or more of its path when
/// that is taken.
fn project_name(root: &Path, taken: &[&str]) -> String {
    // Directory names only: no root or drive prefix (`/`, `C:`, `\`).
    let parts: Vec<String> = root
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    for n in 1..=parts.len() {
        let name = parts[parts.len() - n..].join("/");
        if !taken.contains(&name.as_str()) {
            return name;
        }
    }
    root.display().to_string()
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn string(a: &Value, key: &str) -> Result<String> {
    a.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Missing::required(key).into())
}

/// An optional non-negative integer argument; a wrong type is an error, not a default.
fn uint(a: &Value, key: &str, default: usize) -> Result<usize> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .map(|v| v as usize)
            .ok_or_else(|| anyhow!("argument `{key}` must be a non-negative integer, got {v}")),
    }
}

fn opt_bool(a: &Value, key: &str) -> Result<Option<bool>> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(v) => Err(anyhow!("argument `{key}` must be true or false, got {v}")),
    }
}

fn parse_confidence(s: &str) -> Result<Confidence> {
    Confidence::parse(&s.to_lowercase())
        .ok_or_else(|| anyhow!("confidence must be exact, inferred or ambiguous, got `{s}`"))
}

/// `min_confidence`: follow only edges at least this sure (default: all).
fn min_confidence(a: &Value) -> Result<Confidence> {
    opt_str(a, "min_confidence")?
        .map(parse_confidence)
        .transpose()
        .map(|c| c.unwrap_or(Confidence::Ambiguous))
}

fn opt_str<'a>(a: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(v) => Err(anyhow!("argument `{key}` must be a string, got {v}")),
    }
}

/// A list argument given as a JSON array of strings or a comma-separated string.
/// Blank entries are dropped.
fn list(a: &Value, key: &str) -> Result<Vec<String>> {
    let items: Vec<String> = match a.get(key) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(v)) => v
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow!("argument `{key}` must contain strings, got {x}"))
            })
            .collect::<Result<_>>()?,
        Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
        Some(v) => {
            return Err(anyhow!(
                "argument `{key}` must be an array of strings, got {v}"
            ));
        }
    };
    Ok(items
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

fn edge_kinds(a: &Value) -> Result<Vec<EdgeKind>> {
    list(a, "edge_kinds")?
        .iter()
        .map(|k| EdgeKind::parse(k).ok_or_else(|| anyhow!("unknown edge kind `{k}`")))
        .collect()
}

fn tool_definitions() -> Value {
    let mut tools = base_tool_definitions();
    let budget = json!({ "type": "integer", "description": "Approximate max output tokens, 200-100000, default 2000. Output up to 25% over it is returned whole; a longer one is cut, with a notice at the top that names the sections left out." });
    let format = json!({ "type": "string", "enum": ["text", "json"], "description": "text (default): compact, cut to token_budget. json: the full structured result, no budget." });
    let project = json!({ "type": "string", "description": "Repository to answer about, by name (see list_projects) or path; default: the first served." });
    let min_confidence = json!({ "type": "string", "enum": ["exact", "inferred", "ambiguous"], "description": "Follow only edges at least this sure: exact, inferred (exact + inferred) or ambiguous (all, default)." });
    for tool in tools.as_array_mut().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or("").to_string();
        let Some(props) = tool["inputSchema"]["properties"].as_object_mut() else {
            continue;
        };
        if name != "list_projects" {
            props.insert("project".into(), project.clone());
        }
        if name == "reindex" {
            continue;
        }
        props.entry("token_budget").or_insert(budget.clone());
        if matches!(
            name.as_str(),
            "get_neighbors" | "find_paths" | "impact_analysis" | "explore" | "diff_impact"
        ) {
            props.insert("min_confidence".into(), min_confidence.clone());
        }
        if !matches!(name.as_str(), "explore" | "read_code") {
            props.insert("format".into(), format.clone());
        }
    }
    tools
}

fn tests_for_description() -> String {
    format!(
        "Tests to run after changing a symbol or file: tests that depend on it (or on its \
         members, or on the interface methods they implement), split into direct (the test \
         calls, references or imports it) and indirect (through other code, with distance and \
         the shortest path), closest first. Tests are recognised by path only: {}. No matching \
         by name similarity; edges at least inferred by default.",
        tests_for::CONVENTIONS
    )
}

fn base_tool_definitions() -> Value {
    let edge_kinds = json!({
        "type": "array",
        "items": { "type": "string", "enum": ["contains", "imports", "calls", "inherits", "references", "reads", "writes"] },
        "description": "Edge kinds to follow (default: all)."
    });
    json!([
        {
            "name": "graph_overview",
            "description": "Summary of the indexed repository: languages, counts, the most depended-on symbols and files, top external dependencies. Good first call.",
            "inputSchema": { "type": "object", "properties": {
                "top": { "type": "integer", "description": "Entries per ranking (default 15)." }
            } }
        },
        {
            "name": "module_graph",
            "description": "Component-level architecture: dependencies (calls/imports/inherits/references) aggregated between directories, plus each component's external packages.",
            "inputSchema": { "type": "object", "properties": {
                "depth": { "type": "integer", "description": "Directory depth defining a component (default 2)." },
                "min_weight": { "type": "integer", "description": "Hide dependencies weaker than this (default 1)." }
            } }
        },
        {
            "name": "get_community",
            "description": "Structural community (cluster of files and symbols that depend on each other more than on the rest, found by Louvain at index time) of a node, or by number: label, size, files, most connected members, and the communities it depends on / is used by. Shows real components when the directory layout doesn't.",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string", "description": "A node in the community (id, unique name or file path)." },
                "community": { "type": "integer", "description": "Community number instead of id (0 is the largest; see graph_overview)." },
                "limit": { "type": "integer", "description": "Members listed, most connected first (default 30)." }
            } }
        },
        {
            "name": "explore",
            "description": "Answer a question about the code in one call: picks the most relevant symbols for the question (or the given seeds), expands their neighborhood and returns the subgraph as text, cut to a token budget. Use mode=dfs to follow a dependency chain, bfs (default) for broad context. Fields are shown when the question names them and no symbol matches as well (else pass the field's id in seeds), or with edge_kinds. When no symbol matches but a word of the question is used as a member or key, the error points to find_usages.",
            "inputSchema": { "type": "object", "properties": {
                "question": { "type": "string", "description": "Natural-language question or keywords, e.g. `how does UserService create users`." },
                "seeds": { "type": "array", "items": { "type": "string" }, "description": "Explicit start nodes (ids, unique names or file paths) instead of matching the question." },
                "mode": { "type": "string", "enum": ["bfs", "dfs"], "description": "Default bfs." },
                "depth": { "type": "integer", "description": "1-6, default 2." },
                "direction": { "type": "string", "enum": ["out", "in", "both"], "description": "Default both (bfs) / out (dfs)." },
                "edge_kinds": edge_kinds.clone(),
                "token_budget": { "type": "integer", "description": "Approximate max output tokens, 200-100000, default 2000. Output up to 25% over it is returned whole; a longer one is cut with a notice at the top." }
            }, "required": ["question"] }
        },
        {
            "name": "search_symbols",
            "description": "Find files, symbols or external packages by name, qualified id fragment or doc text. Returns node ids for the other tools; each result says how it matched (exact: the name or the full/qualified id or path; prefix; fragment of the name; id: only the qualified id or path; doc), and a note warns when no symbol has the name searched. Fields come after the symbols matching as well and take at most half of the results when enough symbols match, unless kinds=[field] asks for them.",
            "inputSchema": { "type": "object", "properties": {
                "query": { "type": "string", "description": "Name or fragment, e.g. `UserService`, `auth login`, `Graph::load`." },
                "kinds": { "type": "array", "items": { "type": "string", "enum": ["file", "external", "module", "class", "struct", "enum", "interface", "type", "function", "method", "constant", "macro", "field"] } },
                "path": { "type": "string", "description": "Only nodes whose file path contains this string." },
                "limit": { "type": "integer", "description": "Default 20." }
            }, "required": ["query"] }
        },
        {
            "name": "find_usages",
            "description": "Who reads or writes a field, or where a key or string is used, by enclosing symbol with kind and lines; then declared_in lists what declares it. Use it instead of grep. With `of` (the type or constant declaring the field): the uses the graph links to that field, read or write, with their confidence when not exact; then, as unattributed, the uses with no known owner in the files that reference it (before renaming or removing the field, check them and call without `of` too). Without: every use of the name in JS/TS, Python and Rust files, whatever declares it (accesses `x.name` and `x[\"name\"]`, object, dict and struct literal keys, destructuring, keyword arguments, JSX attributes, strings equal to it), with `of` when the graph knows the owner. For what breaks if a field changes, see impact_analysis.",
            "inputSchema": { "type": "object", "properties": {
                "name": { "type": "string", "description": "The member, key or string, exactly (case-sensitive), e.g. `still`. Not needed when `of` is a field." },
                "of": { "type": "string", "description": "Owner (id or unique name), e.g. `Machine`, or the field itself, `src/types.ts::Machine::still`. If the name is not one of its fields, the uses in the files that reference it are listed, with a note." },
                "limit": { "type": "integer", "description": "Usage groups, declaring symbols and unattributed groups listed, each (default 100)." }
            } }
        },
        {
            "name": "get_symbol",
            "description": "Details of one node: signature, doc, parent, names of its fields, all incoming/outgoing relations grouped by kind, and its source code.",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string", "description": "Node id (or unique name / file path). `<file>::<name>` with the wrong file resolves to the only symbol with that name, with a note." },
                "include_code": { "type": "boolean", "description": "Include source (default true)." }
            }, "required": ["id"] }
        },
        {
            "name": "get_neighbors",
            "description": "Breadth-first exploration around a node, e.g. callers (direction=in, edge_kinds=[calls]) or everything a class depends on (direction=out, depth=2).",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string" },
                "direction": { "type": "string", "enum": ["out", "in", "both"], "description": "Default both." },
                "edge_kinds": edge_kinds,
                "depth": { "type": "integer", "description": "1-5, default 1." },
                "limit": { "type": "integer", "description": "Max nodes, default 60." }
            }, "required": ["id"] }
        },
        {
            "name": "find_paths",
            "description": "Shortest relation chains between two nodes, explaining how two components are connected.",
            "inputSchema": { "type": "object", "properties": {
                "from": { "type": "string" },
                "to": { "type": "string" },
                "edge_kinds": edge_kinds,
                "directed": { "type": "boolean", "description": "Only follow edges forward (default false)." },
                "max_depth": { "type": "integer", "description": "Default 6." },
                "max_paths": { "type": "integer", "description": "Default 3." }
            }, "required": ["from", "to"] }
        },
        {
            "name": "file_outline",
            "description": "Symbols defined in a file (nested), its imports, importers, and the other files it interacts with most (calls, types, inheritance). Symbols are named relative to the file: the id of `name` is `<file>::<name>` (the `symbol_ids` line). When the outline would be larger than the file, a `note` says read_code is cheaper and, with the default detail, only what fits within the file's size is kept: the importers, then the symbol names.",
            "inputSchema": { "type": "object", "properties": {
                "path": { "type": "string", "description": "Repo-relative file path." },
                "detail": { "type": "string", "enum": ["names", "signatures", "full"], "description": "names: name, kind and lines; signatures (default): also the signature, without the body of one-line definitions, and the fields of a type or constant by name, on one line; full: the whole signature, the doc comment, every field with its signature, and in related_files the imported and importing files too (otherwise left out, as already listed)." }
            }, "required": ["path"] }
        },
        {
            "name": "list_projects",
            "description": "Repositories this server answers about: name (pass it as `project` to any tool), root, which is the default, active and loaded.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "diff_impact",
            "description": "Impact of a change set from git: the symbols whose lines changed (innermost symbol around each changed line; the file for top-level code; a changed field is listed alone, but what depends on its type or constant counts as affected too; an added or removed field is listed as a change to its type or constant), new/deleted files, everything that depends on them (as impact_analysis, including callers through overridden interface methods), and the communities and modules touched. Default: all uncommitted changes vs HEAD; `staged` for the index only; `base` for the commits since the branch left it (`base...HEAD`). When the text answer exceeds token_budget it starts with a summary (changed files per directory, test files to run, direct first, affected symbols per directory) and the per-file lists of affected and then changed symbols come last, where the cut falls; the notice names the sections cut, and `path` narrows a second call to one directory. format=json is always the full answer.",
            "inputSchema": { "type": "object", "properties": {
                "base": { "type": "string", "description": "Branch, tag or commit: analyse `base...HEAD` instead of uncommitted changes." },
                "staged": { "type": "boolean", "description": "Only staged changes (default false)." },
                "path": { "type": "string", "description": "Repo-relative directory: only the changed and the affected files under it, plus the tests depending on them wherever they are." },
                "depth": { "type": "integer", "description": "1-8, default 3." },
                "limit": { "type": "integer", "description": "Affected nodes listed (default 200)." }
            } }
        },
        {
            "name": "insights",
            "description": "What deserves a closer look: surprising cross-file connections (low confidence, crossing communities with few links, peripheral code reaching a hub), bridge nodes joining communities (approximate betweenness), and suggested questions to investigate. Deterministic.",
            "inputSchema": { "type": "object", "properties": {
                "top": { "type": "integer", "description": "Entries per section (1-50, default 10)." }
            } }
        },
        {
            "name": "tests_for",
            "description": tests_for_description(),
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string", "description": "Symbol or file (id, unique name or path)." },
                "depth": { "type": "integer", "description": "Max dependency hops from a test to the target (1-8, default 4)." },
                "min_confidence": { "type": "string", "enum": ["exact", "inferred", "ambiguous"], "description": "Least confidence of the edges followed (default inferred; ambiguous adds tests reached through name guesses)." },
                "limit": { "type": "integer", "description": "Test files detailed (default 50)." }
            }, "required": ["id"] }
        },
        {
            "name": "find_cycles",
            "description": "Dependency cycles between files or modules (directories, as in module_graph): strongly connected components, largest first, each with its members and short cycles (for each member searched, one shortest cycle through it: `a --imports--> b --imports--> a`). By default import cycles only, over edges at least inferred.",
            "inputSchema": { "type": "object", "properties": {
                "level": { "type": "string", "enum": ["file", "module"], "description": "Units to find cycles between (default file)." },
                "depth": { "type": "integer", "description": "module level: directory depth of a module (default 2)." },
                "edge_kinds": { "type": "array", "items": { "type": "string", "enum": ["imports", "calls", "inherits", "references", "reads", "writes"] }, "description": "Dependencies to follow (default imports)." },
                "min_confidence": { "type": "string", "enum": ["exact", "inferred", "ambiguous"], "description": "Least confidence of the edges followed (default inferred: guesses would add spurious cycles)." },
                "max_length": { "type": "integer", "description": "Longest cycle reported, in units (2-20, default 6)." },
                "limit": { "type": "integer", "description": "Components listed (default 20)." }
            } }
        },
        {
            "name": "audit_edges",
            "description": "Check the name-based resolver: edge counts per kind and confidence (exact / inferred / ambiguous), then the edges at one confidence level grouped by source file with their line, to verify with read_code.",
            "inputSchema": { "type": "object", "properties": {
                "confidence": { "type": "string", "enum": ["exact", "inferred", "ambiguous"], "description": "Level to list (default ambiguous)." },
                "path": { "type": "string", "description": "Only edges whose source file starts with this path." },
                "edge_kinds": edge_kinds.clone(),
                "limit": { "type": "integer", "description": "Edges listed, default 100." }
            } }
        },
        {
            "name": "impact_analysis",
            "description": "Everything that transitively depends on a symbol or file (and its members): what may break if it changes. Grouped by file. A type includes who reads or writes its fields, except ambiguous uses, followed only from the field itself. Methods also count callers of the interface/base-class methods they override (listed in overridden_members). When the text answer exceeds token_budget it starts with a summary (counts per directory, test files, every direct dependent) and only the per-file detail of indirect dependents is cut; format=json is always the full list.",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "string" },
                "depth": { "type": "integer", "description": "1-8, default 3." },
                "limit": { "type": "integer", "description": "Default 200." }
            }, "required": ["id"] }
        },
        {
            "name": "read_code",
            "description": "Read a line range of a repository file.",
            "inputSchema": { "type": "object", "properties": {
                "file": { "type": "string" },
                "start_line": { "type": "integer" },
                "end_line": { "type": "integer" }
            }, "required": ["file"] }
        },
        {
            "name": "reindex",
            "description": "Rebuild the graph from the current sources (normally automatic when files change).",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_notes_come_first_and_leave_the_answers_own_note_in_place() {
        let notes = ["resolved to b.ts::f (not in a.ts)".to_string()];
        let v = json!({ "target": "f", "note": "summary first", "count": 2 });
        assert_eq!(
            noted_lines(&v, &notes),
            [
                "note: resolved to b.ts::f (not in a.ts)",
                "target: f",
                "note: summary first",
                "count: 2"
            ]
        );
        let both = ["moved a".to_string(), "moved b".to_string()];
        assert_eq!(noted_lines(&v, &both)[0], "note: moved a; moved b");
        assert_eq!(noted_lines(&v, &[]), output::to_lines(&v));
    }

    #[test]
    fn a_cut_answer_keeps_its_note_first_and_drops_whole_sections() {
        let notes = ["resolved to b.ts::f (not in a.ts)".to_string()];
        let lines = |n: usize| -> Vec<String> { (0..n).map(|i| format!("line {i:04}")).collect() };
        let v = json!({ "target": "f", "direct": lines(30), "indirect": lines(200) });
        let of = |bytes: usize| output::Whole {
            bytes,
            left_out: &[],
        };
        let whole = noted_lines(&v, &notes).join("\n");
        let out = fit_noted(&v, &notes, of(whole.len()), 300, "narrow");
        let mut rows = out.lines();
        let notice = rows.next().unwrap();
        assert!(notice.starts_with("[!] TRUNCATED: showing "), "{notice}");
        assert!(notice.contains("; cut: indirect. "), "{notice}");
        assert_eq!(rows.next(), Some("note: resolved to b.ts::f (not in a.ts)"));
        assert_eq!(rows.next(), Some("target: f"));
        // The lines counted are the lines written, the note included.
        let written = out.lines().count() - 1;
        assert!(
            notice.contains(&format!("showing {written} of 234 lines")),
            "{notice}"
        );
        assert!(out.len() <= 300 * output::CHARS_PER_TOKEN, "{}", out.len());
        // The suggested budget shows everything, note and all.
        let needed = whole.len().div_ceil(output::CHARS_PER_TOKEN);
        assert!(notice.contains(&format!("token_budget={needed} would show all")));
        let fits = fit_noted(&v, &notes, of(whole.len()), needed, "narrow");
        assert_eq!(fits, whole);
        // Without notes, the answer is cut as any other value.
        let plain = noted_lines(&v, &[]).join("\n").len();
        assert_eq!(
            fit_noted(&v, &[], of(plain), 300, "narrow"),
            output::fit_value(&v, 300, "narrow")
        );
        // A view of a longer answer: the budget suggested is the one of that answer.
        let out = fit_noted(&v, &[], of(30_000), 300, "narrow");
        assert!(out.contains("token_budget=10000 would show all"), "{out}");
        // What the view leaves out is named, also when the view itself is not cut.
        let short = json!({ "target": "f" });
        let whole = output::Whole {
            bytes: 30_000,
            left_out: &["details"],
        };
        assert_eq!(
            fit_noted(&short, &[], whole, 300, "narrow"),
            "[!] TRUNCATED: showing 1 of 1 lines (~300-token budget); cut: details. \
             token_budget=10000 would show all; or narrow.\ntarget: f"
        );
    }

    #[test]
    fn json_notes_come_first_and_keep_the_answers_own_note() {
        let notes = ["resolved to b.ts::f (not in a.ts)".to_string()];
        let v = with_notes(json!({ "target": "f", "truncated": false }), &notes);
        assert_eq!(
            v.to_string(),
            r#"{"note":"resolved to b.ts::f (not in a.ts)","target":"f","truncated":false}"#
        );
        let v = with_notes(json!({ "target": "f", "note": "summary first" }), &notes);
        assert_eq!(
            v.to_string(),
            r#"{"note":"resolved to b.ts::f (not in a.ts); summary first","target":"f"}"#
        );
    }

    #[test]
    fn schemas_list_the_kinds_of_fields_and_their_accesses() {
        let tools = tool_definitions();
        let allowed = |tool: &str, argument: &str| -> Vec<&str> {
            tools
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .and_then(|t| t["inputSchema"]["properties"][argument]["items"]["enum"].as_array())
                .unwrap_or_else(|| panic!("{tool} has no enum for {argument}"))
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect()
        };
        let kinds = allowed("search_symbols", "kinds");
        assert!(kinds.contains(&"field"));
        assert!(kinds.iter().all(|k| SymKind::parse(k).is_some()));
        for tool in [
            "explore",
            "get_neighbors",
            "find_paths",
            "find_cycles",
            "audit_edges",
        ] {
            let kinds = allowed(tool, "edge_kinds");
            assert!(kinds.ends_with(&["reads", "writes"]), "{tool}: {kinds:?}");
            assert!(kinds.iter().all(|k| EdgeKind::parse(k).is_some()));
        }
    }

    #[test]
    fn answers_without_notes_are_untouched() {
        let v = json!({ "target": "f", "note": "summary first" });
        assert_eq!(with_notes(v.clone(), &[]), v);
        let text = Value::String("text".into());
        assert_eq!(with_notes(text.clone(), &["moved".to_string()]), text);
    }
}
