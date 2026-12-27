//! The code graph: nodes (files and symbols), typed edges, persistence and lookup indexes.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::communities::Community;
use crate::lang::Lang;

pub const INDEX_DIR: &str = ".codenav";
const GRAPH_FILE: &str = "graph.cnav";
/// Name used before the switch to `.cnav`; removed on save so stale copies don't linger.
const LEGACY_GRAPH_FILE: &str = "graph.json";
/// `graph.cnav` starts with these bytes, then `FORMAT_VERSION` (u32, little endian), then
/// the graph in bincode. Older indexes are JSON: still read (and rewritten on load).
const MAGIC: &[u8; 4] = b"CNAV";

thread_local! {
    /// Set while writing `graph.cnav`: bincode has no field names, so every field is
    /// written (`skip_serializing_if` would shift the following ones). JSON (`codenav
    /// export`, the extension) still omits empty fields.
    static WRITING_BINARY: Cell<bool> = const { Cell::new(false) };
}

fn writing_binary() -> bool {
    WRITING_BINARY.with(Cell::get)
}

fn omit_none<T>(v: &Option<T>) -> bool {
    v.is_none() && !writing_binary()
}

fn omit_empty_string(v: &str) -> bool {
    v.is_empty() && !writing_binary()
}

fn omit_empty_vec<T>(v: &[T]) -> bool {
    v.is_empty() && !writing_binary()
}

fn omit_exact(c: &Confidence) -> bool {
    c.is_exact() && !writing_binary()
}
/// v2: communities (`Node::community`, `Graph::communities`).
/// v3: `Edge::confidence` replaces the `ambiguous` flag.
/// v4: binary (see `MAGIC`); the fields are v3's. Changing a serialized type changes the
///     binary layout: bump it then (a test fails until `LAYOUT_FINGERPRINT` is updated).
/// v5: `SymKind::Field`, `EdgeKind::Reads` and `EdgeKind::Writes`, added last: the numbers
///     of v4's kinds are the same, so v4 files are read as they are.
pub const FORMAT_VERSION: u32 = 5;
/// The oldest binary format still read. Raise it when a change makes older files unreadable.
const OLDEST_BINARY_VERSION: u32 = 4;
/// The last JSON format, still read.
const JSON_FORMAT_VERSION: u32 = 3;
/// Version of what the indexer extracts and how it resolves names. Bump it when the
/// same sources would give a different graph: older indexes are then stale and rebuilt,
/// while readers of the format (like the VS Code extension) are unaffected.
/// 1: JS/TS module scoping, JSX components only, top-level constants.
/// 2: `Edge::lines` (every line of a relation, e.g. call sites).
/// 3: common methods on unknown receivers need the owner type named nearby; module
///    qualifiers must be single names.
/// 4: imports of local packages (npm workspaces, Cargo crates) resolve to their files.
/// 5: JS/TS runtime globals (`localStorage`, `fetch`…) are nodes with edges to them.
/// 6: fields and constant keys are nodes, with `reads` and `writes` edges to them.
/// 7: calls without a receiver never go to methods (except in Swift);
///    names imported through JS/TS barrels or with an alias are followed one by one;
///    Rust `name!(…)` only goes to macros;
///    the signature of a JS/TS function ends where its body starts.
/// 8: an associated type of Rust never owns the methods of an `impl`;
///    Rust method calls with a turbofish;
///    names imported with an alias are followed in Rust and Python too;
///    uses of the constants of Rust and Go, whose package variables have a node;
///    the variants of a Rust enum are uses of it;
///    the functions of Rust, Go, Python and JS/TS passed as values are uses of them, and so
///    are the classes of the last two;
///    calls, constants and variants in the arguments of Rust macros are linked, as `inferred`;
///    the result type of a Go function tells whose method is called on it;
///    a local name of a JS/TS file is not the import called so; a method destructured from
///    a value with a type is that of the type; `instanceof` references the class;
///    a JS/TS `export` is never inside the unclosed function before it.
pub const ANALYSIS_VERSION: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum SymKind {
    File,
    External,
    Module,
    Class,
    Struct,
    Enum,
    Interface,
    Type,
    Function,
    Method,
    Constant,
    Macro,
    /// A field, property or enum member of a named type, or a key of a constant.
    Field,
    // New kinds go last: bincode stores their position.
}

impl SymKind {
    pub fn parse(s: &str) -> Option<SymKind> {
        Some(match s {
            "file" => SymKind::File,
            "external" => SymKind::External,
            "module" => SymKind::Module,
            "class" => SymKind::Class,
            "struct" => SymKind::Struct,
            "enum" => SymKind::Enum,
            "interface" | "trait" | "protocol" => SymKind::Interface,
            "type" => SymKind::Type,
            "function" => SymKind::Function,
            "method" => SymKind::Method,
            "constant" => SymKind::Constant,
            "macro" => SymKind::Macro,
            "field" => SymKind::Field,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SymKind::File => "file",
            SymKind::External => "external",
            SymKind::Module => "module",
            SymKind::Class => "class",
            SymKind::Struct => "struct",
            SymKind::Enum => "enum",
            SymKind::Interface => "interface",
            SymKind::Type => "type",
            SymKind::Function => "function",
            SymKind::Method => "method",
            SymKind::Constant => "constant",
            SymKind::Macro => "macro",
            SymKind::Field => "field",
        }
    }

    /// Used to pick a winner when one syntax node matches several patterns.
    /// Which kind wins when one node matches several patterns: a JS `const f = () => {}`
    /// is a function, not a constant.
    pub fn specificity(self) -> u8 {
        match self {
            SymKind::Type => 0,
            SymKind::Constant => 1,
            SymKind::Function => 2,
            _ => 3,
        }
    }

    pub fn is_type(self) -> bool {
        matches!(
            self,
            SymKind::Class | SymKind::Struct | SymKind::Enum | SymKind::Interface | SymKind::Type
        )
    }

    pub fn is_callable(self) -> bool {
        matches!(
            self,
            SymKind::Function
                | SymKind::Method
                | SymKind::Macro
                | SymKind::Class
                | SymKind::Struct
                | SymKind::Enum
        )
    }
}

/// How sure the resolver is about an edge's target (resolution is name-based).
/// Ordered from least to most certain, so `a >= min` means "at least as sure as `min`".
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord,
)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    /// One of several same-named candidates, or a common method on a value of unknown type.
    Ambiguous,
    /// A unique candidate found by proximity (same directory or crate, or the only one in
    /// the repository), or a method called on a value of unknown type.
    Inferred,
    /// Structural (containment, imports), or a unique candidate in the same file, an
    /// imported file, or named by a `self`/type/module qualifier.
    #[default]
    Exact,
}

impl Confidence {
    pub const ALL: [Confidence; 3] = [
        Confidence::Exact,
        Confidence::Inferred,
        Confidence::Ambiguous,
    ];

    pub fn parse(s: &str) -> Option<Confidence> {
        Some(match s {
            "exact" => Confidence::Exact,
            "inferred" => Confidence::Inferred,
            "ambiguous" => Confidence::Ambiguous,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Exact => "exact",
            Confidence::Inferred => "inferred",
            Confidence::Ambiguous => "ambiguous",
        }
    }

    pub fn is_exact(&self) -> bool {
        *self == Confidence::Exact
    }

    /// The name to show next to an edge or a result, or `None` when exact (the default).
    pub fn label(self) -> Option<&'static str> {
        (!self.is_exact()).then(|| self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    /// file -> symbol, type -> member
    Contains,
    /// file -> file / external package
    Imports,
    /// symbol -> symbol
    Calls,
    /// type -> supertype / trait / protocol
    Inherits,
    /// symbol -> type used in its signature or body
    References,
    /// symbol -> field whose value it uses
    Reads,
    /// symbol -> field it sets
    Writes,
    // New kinds go last, as in `SymKind`.
}

impl EdgeKind {
    pub fn parse(s: &str) -> Option<EdgeKind> {
        Some(match s {
            "contains" => EdgeKind::Contains,
            "imports" => EdgeKind::Imports,
            "calls" => EdgeKind::Calls,
            "inherits" | "implements" => EdgeKind::Inherits,
            "references" | "uses" => EdgeKind::References,
            "reads" => EdgeKind::Reads,
            "writes" => EdgeKind::Writes,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EdgeKind::Contains => "contains",
            EdgeKind::Imports => "imports",
            EdgeKind::Calls => "calls",
            EdgeKind::Inherits => "inherits",
            EdgeKind::References => "references",
            EdgeKind::Reads => "reads",
            EdgeKind::Writes => "writes",
        }
    }

    /// Phrase for the reverse direction, used when describing incoming edges.
    pub fn inverse_str(self) -> &'static str {
        match self {
            EdgeKind::Contains => "contained_by",
            EdgeKind::Imports => "imported_by",
            EdgeKind::Calls => "called_by",
            EdgeKind::Inherits => "inherited_by",
            EdgeKind::References => "referenced_by",
            EdgeKind::Reads => "read_by",
            EdgeKind::Writes => "written_by",
        }
    }

    /// The use of a field. The structure of the repository (degrees, communities, module
    /// dependencies, rankings) is that of its symbols: it leaves these edges out.
    pub fn is_field_access(self) -> bool {
        matches!(self, EdgeKind::Reads | EdgeKind::Writes)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    /// Stable identifier, e.g. `src/graph.rs::Graph::load`.
    pub id: String,
    pub kind: SymKind,
    pub name: String,
    /// Repo-relative path ("" for external packages).
    pub file: String,
    #[serde(default, skip_serializing_if = "omit_none")]
    pub lang: Option<Lang>,
    pub line: u32,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "omit_empty_string")]
    pub signature: String,
    #[serde(default, skip_serializing_if = "omit_none")]
    pub doc: Option<String>,
    #[serde(default, skip_serializing_if = "omit_none")]
    pub parent: Option<usize>,
    /// Index in `Graph::communities`; none for external packages.
    #[serde(default, skip_serializing_if = "omit_none")]
    pub community: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
    /// Number of occurrences (e.g. call sites) merged into this edge.
    pub count: u32,
    /// How sure the resolver is about the target (omitted when exact).
    #[serde(default, skip_serializing_if = "omit_exact")]
    pub confidence: Confidence,
    /// First line in the source file where the relation occurs.
    pub line: u32,
    /// Every line where it occurs, ascending (dependency edges; empty in older indexes
    /// and for containment).
    #[serde(default, skip_serializing_if = "omit_empty_vec")]
    pub lines: Vec<u32>,
}

/// Sites listed per edge in tool output.
pub const MAX_SITES_SHOWN: usize = 10;

impl Edge {
    pub fn is_ambiguous(&self) -> bool {
        self.confidence == Confidence::Ambiguous
    }

    /// Adds the sites to a JSON object: `call_sites` for calls, `lines` otherwise, at
    /// most `MAX_SITES_SHOWN` of them plus `more_sites`.
    pub fn add_sites(&self, o: &mut serde_json::Value) {
        if self.lines.is_empty() {
            return;
        }
        let key = if self.kind == EdgeKind::Calls {
            "call_sites"
        } else {
            "lines"
        };
        let shown = &self.lines[..self.lines.len().min(MAX_SITES_SHOWN)];
        o[key] = serde_json::json!(shown);
        if self.lines.len() > shown.len() {
            o["more_sites"] = serde_json::json!(self.lines.len() - shown.len());
        }
    }

    /// `L12,40` (`L1,2,…(+5)` when long) for the text views; None when unknown.
    pub fn sites_text(&self) -> Option<String> {
        use std::fmt::Write;
        let (first, rest) = self.lines.split_first()?;
        let mut text = format!("L{first}");
        for l in rest.iter().take(MAX_SITES_SHOWN - 1) {
            let _ = write!(text, ",{l}");
        }
        if self.lines.len() > MAX_SITES_SHOWN {
            let _ = write!(text, ",…(+{})", self.lines.len() - MAX_SITES_SHOWN);
        }
        Some(text)
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Graph {
    pub version: u32,
    pub root: String,
    /// Unix timestamp (seconds) of the indexing run.
    pub indexed_at: u64,
    /// The same in milliseconds (0 in older indexes), for precise staleness checks.
    #[serde(default)]
    pub indexed_at_ms: u64,
    /// Git HEAD commit and branch (None: detached) when the graph was built; absent
    /// outside a Git repository.
    #[serde(default, skip_serializing_if = "omit_none")]
    pub git_commit: Option<String>,
    #[serde(default, skip_serializing_if = "omit_none")]
    pub git_branch: Option<String>,
    /// Tracked files had uncommitted changes when the graph was built (absent when
    /// unknown: no Git repository or no `git` command).
    #[serde(default, skip_serializing_if = "omit_none")]
    pub git_dirty: Option<bool>,
    /// `ANALYSIS_VERSION` of the indexer that built the graph (0: before it existed).
    #[serde(default)]
    pub analysis: u32,
    /// Packages the repository declares (npm workspaces, crates).
    #[serde(default, skip_serializing_if = "omit_empty_vec")]
    pub packages: Vec<crate::packages::PackageRef>,
    /// Package manifests found when indexing (a new or removed one makes it stale).
    #[serde(default)]
    pub manifest_files: usize,
    /// Hub percentile the communities were computed with.
    #[serde(default = "default_hub_percentile")]
    pub hub_percentile: f64,
    // The large fields last: the ones above are the header `SavedHeader` reads alone.
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// Structural communities, largest first (see `communities`).
    #[serde(default)]
    pub communities: Vec<Community>,

    #[serde(skip)]
    pub out_edges: Vec<Vec<usize>>,
    #[serde(skip)]
    pub in_edges: Vec<Vec<usize>>,
    /// See `degree`.
    #[serde(skip)]
    degrees: Vec<usize>,
    #[serde(skip)]
    pub by_id: HashMap<String, usize>,
    #[serde(skip)]
    pub by_name: HashMap<String, Vec<usize>>,
    #[serde(skip)]
    pub by_file: HashMap<String, usize>,
}

/// Directory of a repo-relative path ("" for top-level files).
pub fn dir_of(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(d, _)| d)
}

/// The bincode body of a binary `graph.cnav` (after its magic and a supported version),
/// or None for JSON (older versions; leading whitespace or a BOM allowed).
fn binary_body(data: &[u8]) -> Option<Result<&[u8]>> {
    let text = without_bom(data);
    if text.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
        return None;
    }
    let body = || -> Result<&[u8]> {
        let body = data
            .strip_prefix(MAGIC.as_slice())
            .context("not a codenav graph (.cnav) file")?;
        let (version, body) = body
            .split_first_chunk::<4>()
            .context("truncated codenav graph")?;
        let version = u32::from_le_bytes(*version);
        anyhow::ensure!(
            (OLDEST_BINARY_VERSION..=FORMAT_VERSION).contains(&version),
            "index format v{version} is {}, re-run `codenav index`",
            if version < OLDEST_BINARY_VERSION {
                "outdated"
            } else {
                "newer than this codenav"
            }
        );
        Ok(body)
    };
    Some(body())
}

/// JSON text without a leading byte order mark (serde_json does not accept one).
fn without_bom(data: &[u8]) -> &[u8] {
    data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data)
}

/// The fields `Graph` starts with, same order and types, to read them alone (bincode
/// ignores the rest).
#[derive(Deserialize)]
#[allow(dead_code)]
struct SavedHeader {
    version: u32,
    root: String,
    indexed_at: u64,
    #[serde(default)]
    indexed_at_ms: u64,
    #[serde(default)]
    git_commit: Option<String>,
    #[serde(default)]
    git_branch: Option<String>,
    #[serde(default)]
    git_dirty: Option<bool>,
    #[serde(default)]
    analysis: u32,
    #[serde(default)]
    packages: Vec<crate::packages::PackageRef>,
    #[serde(default)]
    manifest_files: usize,
    #[serde(default = "default_hub_percentile")]
    hub_percentile: f64,
}

/// Writes through a temporary file named after the process (two writers never share
/// one), so readers never see a partial file.
fn write_atomically(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn default_hub_percentile() -> f64 {
    crate::communities::DEFAULT_HUB_PERCENTILE
}

impl Graph {
    /// The first fields of the saved index, without decoding its nodes and edges.
    fn saved_header(root: &Path) -> Option<SavedHeader> {
        let data = fs::read(Self::index_path(root)).ok()?;
        match binary_body(&data) {
            Some(body) => bincode::deserialize(body.ok()?).ok(),
            None => serde_json::from_slice(without_bom(&data)).ok(),
        }
    }

    /// Hub percentile of the saved index.
    pub fn saved_hub_percentile(root: &Path) -> Option<f64> {
        Self::saved_header(root).map(|h| h.hub_percentile)
    }

    /// Packages recorded in the saved index.
    pub fn saved_packages(root: &Path) -> Vec<crate::packages::PackageRef> {
        Self::saved_header(root)
            .map(|h| h.packages)
            .unwrap_or_default()
    }

    pub fn new(root: &Path) -> Graph {
        Graph {
            version: FORMAT_VERSION,
            root: root.display().to_string(),
            indexed_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            hub_percentile: default_hub_percentile(),
            analysis: ANALYSIS_VERSION,
            ..Default::default()
        }
    }

    pub fn index_path(root: &Path) -> PathBuf {
        root.join(INDEX_DIR).join(GRAPH_FILE)
    }

    /// The graph as stored in `graph.cnav`.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        struct Writing;
        impl Drop for Writing {
            fn drop(&mut self) {
                WRITING_BINARY.with(|w| w.set(false));
            }
        }
        WRITING_BINARY.with(|w| w.set(true));
        let _writing = Writing;
        let mut data = MAGIC.to_vec();
        data.extend(FORMAT_VERSION.to_le_bytes());
        bincode::serialize_into(&mut data, self)?;
        Ok(data)
    }

    /// A graph from the contents of `graph.cnav` (binary, or JSON from older versions),
    /// without its lookup indexes.
    pub fn from_bytes(data: &[u8]) -> Result<Graph> {
        let Some(body) = binary_body(data) else {
            let mut g: Graph = serde_json::from_slice(without_bom(data))?;
            anyhow::ensure!(
                g.version == JSON_FORMAT_VERSION,
                "index format v{} is outdated, re-run `codenav index`",
                g.version
            );
            g.version = FORMAT_VERSION;
            return Ok(g);
        };
        let mut g: Graph = bincode::deserialize(body?).context("corrupt codenav graph")?;
        g.version = FORMAT_VERSION;
        Ok(g)
    }

    pub fn save(&self, root: &Path) -> Result<PathBuf> {
        let dir = root.join(INDEX_DIR);
        fs::create_dir_all(&dir)?;
        // Keep the index out of version control without touching the repo's .gitignore.
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            fs::write(&ignore, "*\n")?;
        }
        let path = Self::index_path(root);
        write_atomically(&path, &self.to_bytes()?)?;
        // Leftovers of older versions.
        let _ = fs::remove_file(dir.join(LEGACY_GRAPH_FILE));
        let _ = fs::remove_file(dir.join("graph.bin"));
        Ok(path)
    }

    /// Loads the saved graph. An index of an older version (JSON or binary) is read as is:
    /// the next save rewrites it in the current format (loading never writes, so older
    /// readers of the same repository keep working until then).
    pub fn load(root: &Path) -> Result<Graph> {
        let path = Self::index_path(root);
        let data = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut g = Graph::from_bytes(&data)?;
        g.build_indexes();
        Ok(g)
    }

    pub fn build_indexes(&mut self) {
        let n = self.nodes.len();
        self.out_edges = vec![Vec::new(); n];
        self.in_edges = vec![Vec::new(); n];
        self.degrees = vec![0; n];
        for (i, e) in self.edges.iter().enumerate() {
            self.out_edges[e.from].push(i);
            self.in_edges[e.to].push(i);
            self.degrees[e.to] += 1;
            if self.nodes[e.to].kind != SymKind::Field {
                self.degrees[e.from] += 1;
            }
        }
        self.by_id.clear();
        self.by_name.clear();
        self.by_file.clear();
        self.by_id.reserve(n);
        self.by_name.reserve(n);
        for (i, node) in self.nodes.iter().enumerate() {
            self.by_id.insert(node.id.clone(), i);
            self.by_name
                .entry(node.name.to_lowercase())
                .or_default()
                .push(i);
            if node.kind == SymKind::File {
                self.by_file.insert(node.file.clone(), i);
            }
        }
    }

    /// Edges of node `i`. Those to a field count for the field alone: a type is not better
    /// connected for having many, nor a function for reading them.
    pub fn degree(&self, i: usize) -> usize {
        self.degrees[i]
    }

    pub fn is_field(&self, i: usize) -> bool {
        self.nodes[i].kind == SymKind::Field
    }

    /// What field `i` belongs to: the type or constant it is declared in (through the
    /// fields it is nested in), or the file for the key of a constant without a node. Any
    /// other node is its own owner.
    pub fn field_owner(&self, i: usize) -> usize {
        let mut owner = i;
        while self.is_field(owner) {
            match self.nodes[owner].parent {
                Some(parent) => owner = parent,
                None => break,
            }
        }
        owner
    }

    /// Display-friendly qualified name without the file prefix.
    pub fn qualified_name(&self, i: usize) -> String {
        let node = &self.nodes[i];
        node.id
            .strip_prefix(&format!("{}::", node.file))
            .unwrap_or(&node.id)
            .to_string()
    }

    /// The file node that (transitively) contains a symbol.
    pub fn file_of(&self, i: usize) -> Option<usize> {
        self.by_file.get(&self.nodes[i].file).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_writes_cnav_and_removes_the_legacy_json() {
        let root = std::env::temp_dir().join(format!("codenav-unit-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(INDEX_DIR)).unwrap();
        fs::write(root.join(INDEX_DIR).join(LEGACY_GRAPH_FILE), "{}").unwrap();

        let path = Graph::new(&root).save(&root).unwrap();

        assert_eq!(path, root.join(".codenav/graph.cnav"));
        assert!(path.exists());
        assert!(!root.join(".codenav/graph.json").exists());
        let leftovers = fs::read_dir(root.join(INDEX_DIR))
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension() == Some("tmp".as_ref()))
            .count();
        assert_eq!(leftovers, 0);
        assert_eq!(Graph::load(&root).unwrap().version, FORMAT_VERSION);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A graph with every optional field both set and unset.
    fn sample(root: &Path) -> Graph {
        let mut g = Graph::new(root);
        let node = |name: &str, parent: Option<usize>| Node {
            id: format!("a.py::{name}"),
            kind: SymKind::Function,
            name: name.into(),
            file: "a.py".into(),
            lang: parent.map(|_| Lang::Python),
            line: 1,
            end_line: 2,
            signature: if parent.is_some() {
                "def f()".into()
            } else {
                String::new()
            },
            doc: parent.map(|_| "Docs.".into()),
            parent,
            community: parent.map(|_| 0),
        };
        g.nodes = vec![node("f", None), node("g", Some(0))];
        let edge = |confidence, lines: Vec<u32>| Edge {
            from: 1,
            to: 0,
            kind: EdgeKind::Calls,
            count: 1,
            confidence,
            line: 1,
            lines,
        };
        g.edges = vec![
            edge(Confidence::Exact, vec![]),
            edge(Confidence::Ambiguous, vec![1, 3]),
        ];
        g.git_commit = Some("abc".into());
        g.git_dirty = Some(false);
        // Fixed, so that the layout fingerprint follows the layout only.
        g.indexed_at = 1;
        g.analysis = 1;
        g.hub_percentile = 99.0;
        g.communities = vec![Community {
            label: "a".into(),
            size: 2,
        }];
        g.packages = vec![crate::packages::PackageRef {
            kind: crate::packages::PackageKind::Npm,
            name: "pkg".into(),
        }];
        g
    }

    fn json(g: &Graph) -> serde_json::Value {
        serde_json::to_value(g).unwrap()
    }

    #[test]
    fn graphs_round_trip_through_the_binary_file() {
        let root = std::env::temp_dir().join(format!("codenav-unit-bin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let g = sample(&root);
        g.save(&root).unwrap();
        let data = fs::read(Graph::index_path(&root)).unwrap();
        assert!(data.starts_with(MAGIC));
        assert_eq!(json(&Graph::load(&root).unwrap()), json(&g));
        assert_eq!(Graph::saved_packages(&root), g.packages);
        // JSON (export, the extension) still leaves empty fields out.
        let text = serde_json::to_string(&g).unwrap();
        assert!(!text.contains("\"doc\":null") && !text.contains("\"lines\":[]"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_json_index_loads_as_is_and_the_next_save_writes_binary() {
        let root = std::env::temp_dir().join(format!("codenav-unit-mig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(INDEX_DIR)).unwrap();
        let mut g = sample(&root);
        g.version = JSON_FORMAT_VERSION;
        // As older versions wrote it (pretty-printed, even with a BOM).
        let mut text = b"\xEF\xBB\xBF\n".to_vec();
        text.extend(serde_json::to_vec_pretty(&g).unwrap());
        fs::write(Graph::index_path(&root), &text).unwrap();
        fs::write(root.join(INDEX_DIR).join("graph.bin"), "old copy").unwrap();
        let loaded = Graph::load(&root).unwrap();
        g.version = FORMAT_VERSION;
        assert_eq!(json(&loaded), json(&g));
        assert_eq!(loaded.by_id.len(), 2);
        assert_eq!(Graph::saved_hub_percentile(&root), Some(99.0));
        // Loading does not write.
        assert_eq!(fs::read(Graph::index_path(&root)).unwrap(), text);
        loaded.save(&root).unwrap();
        assert!(
            fs::read(Graph::index_path(&root))
                .unwrap()
                .starts_with(MAGIC)
        );
        assert!(!root.join(INDEX_DIR).join("graph.bin").exists());
        assert_eq!(Graph::saved_packages(&root), g.packages);
        assert_eq!(Graph::saved_hub_percentile(&root), Some(99.0));
        fs::remove_dir_all(&root).unwrap();
    }

    /// Written by codenav 0.1.0 with format v4: every node and edge kind it had.
    const V4_FILE: &[u8] = include_bytes!("../tests/fixtures/graph-v4.cnav");

    #[test]
    fn a_v4_index_loads_as_is_and_the_next_save_writes_the_current_format() {
        let root = std::env::temp_dir().join(format!("codenav-unit-v4-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(INDEX_DIR)).unwrap();
        let path = Graph::index_path(&root);
        fs::write(&path, V4_FILE).unwrap();
        let version = |data: &[u8]| u32::from_le_bytes(data[4..8].try_into().unwrap());
        assert_eq!(version(V4_FILE), 4);

        let g = Graph::load(&root).unwrap();
        assert_eq!(g.version, FORMAT_VERSION);
        assert_eq!(Graph::saved_hub_percentile(&root), Some(99.0));
        let kinds: Vec<(&str, &str)> = g
            .nodes
            .iter()
            .map(|n| (n.id.as_str(), n.kind.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("a.ts", "file"),
                ("a.ts::Base", "interface"),
                ("a.ts::Machine", "class"),
                ("a.ts::Machine::run", "method"),
                ("a.ts::Alias", "type"),
                ("a.ts::Color", "enum"),
                ("a.ts::LIMITS", "constant"),
                ("a.ts::build", "function"),
                ("b.rs", "file"),
                ("b.rs::shout", "macro"),
                ("b.rs::inner", "module"),
                ("b.rs::inner::S", "struct"),
                ("ext:pkg", "external"),
            ]
        );
        let edges: Vec<String> = g
            .edges
            .iter()
            .filter(|e| e.from != 0 && e.from != 8)
            .map(|e| {
                let name = |i: usize| &g.nodes[i].name;
                format!("{} {} {}", name(e.from), e.kind.as_str(), name(e.to))
            })
            .collect();
        assert_eq!(
            edges,
            [
                "Machine contains run",
                "inner contains S",
                "Machine inherits Base",
                "run calls build",
                "Alias references Machine",
                "run references LIMITS",
            ]
        );

        assert_eq!(fs::read(&path).unwrap(), V4_FILE, "loading does not write");
        g.save(&root).unwrap();
        assert_eq!(version(&fs::read(&path).unwrap()), FORMAT_VERSION);
        assert_eq!(json(&Graph::load(&root).unwrap()), json(&g));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fields_and_their_accesses_round_trip() {
        let mut g = sample(Path::new("/r"));
        g.nodes[0].kind = SymKind::Field;
        g.edges[0].kind = EdgeKind::Reads;
        g.edges[1].kind = EdgeKind::Writes;
        let read = Graph::from_bytes(&g.to_bytes().unwrap()).unwrap();
        assert_eq!(json(&read), json(&g));
        assert_eq!(json(&read)["nodes"][0]["kind"], "field");
        assert_eq!(json(&read)["edges"][0]["kind"], "reads");
        assert_eq!(json(&read)["edges"][1]["kind"], "writes");
    }

    #[test]
    fn field_and_access_kinds_have_names() {
        assert_eq!(SymKind::parse("field"), Some(SymKind::Field));
        assert_eq!(SymKind::Field.as_str(), "field");
        assert!(!SymKind::Field.is_type() && !SymKind::Field.is_callable());
        for (kind, name, inverse) in [
            (EdgeKind::Reads, "reads", "read_by"),
            (EdgeKind::Writes, "writes", "written_by"),
        ] {
            assert_eq!(EdgeKind::parse(name), Some(kind));
            assert_eq!(kind.as_str(), name);
            assert_eq!(kind.inverse_str(), inverse);
        }
    }

    #[test]
    fn unreadable_files_say_why() {
        let err = |data: &[u8]| format!("{:#}", Graph::from_bytes(data).unwrap_err());
        assert!(
            err(br#"{"version":1,"root":"","indexed_at":0,"nodes":[],"edges":[]}"#)
                .contains("outdated")
        );
        let header = |version: u32| [MAGIC.as_slice(), &version.to_le_bytes()].concat();
        assert!(err(&header(FORMAT_VERSION + 1)).contains("newer"));
        assert!(err(&header(OLDEST_BINARY_VERSION - 1)).contains("outdated"));
        assert!(err(b"hello").contains("not a codenav graph"));
        let mut cut = sample(Path::new("/r")).to_bytes().unwrap();
        cut.truncate(cut.len() / 2);
        assert!(err(&cut).contains("corrupt"));
    }

    /// FNV-1a of the declarations of the stored types (fields, variants and their order,
    /// without comments) and of the binary file of `sample("/repo")` (the encoding). It
    /// changes with the binary layout: then bump `FORMAT_VERSION` (older files must not be
    /// misread: if they would be, raise `OLDEST_BINARY_VERSION` too) and update this value.
    /// A change that only looks like one (a renamed
    /// field) needs the new value alone.
    const LAYOUT_FINGERPRINT: u64 = 0x6ba2_05f7_0cb2_db24;

    /// `pub struct Name { … }` / `pub enum Name { … }` in `source`, without comments.
    fn declaration(source: &str, name: &str) -> String {
        let start = ["struct", "enum"]
            .iter()
            .find_map(|k| source.find(&format!("pub {k} {name} {{")))
            .unwrap_or_else(|| panic!("no declaration of {name}"));
        let end = start + source[start..].find("\n}").unwrap();
        source[start..end]
            .lines()
            .map(|l| l.split("//").next().unwrap().trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_binary_layout_matches_the_format_version() {
        let mut input = String::new();
        for (source, names) in [
            (
                include_str!("graph.rs"),
                &["Graph", "Node", "Edge", "SymKind", "EdgeKind", "Confidence"][..],
            ),
            (include_str!("communities.rs"), &["Community"][..]),
            (include_str!("lang.rs"), &["Lang"][..]),
            (
                include_str!("packages.rs"),
                &["PackageRef", "PackageKind"][..],
            ),
        ] {
            for name in names {
                input.push_str(&declaration(source, name));
            }
        }
        let mut bytes = input.into_bytes();
        bytes.extend(sample(Path::new("/repo")).to_bytes().unwrap());
        let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        assert_eq!(
            hash, LAYOUT_FINGERPRINT,
            "the binary layout of the graph may have changed: bump FORMAT_VERSION (now \
             {FORMAT_VERSION}) unless the layout is the same, and set LAYOUT_FINGERPRINT to \
             {hash:#x}"
        );
    }

    /// The binary file has no field names: a field left out would shift the next ones.
    /// Every `skip_serializing_if` of a serialized type must use an `omit_` helper.
    #[test]
    fn serialized_types_skip_fields_only_through_omit_helpers() {
        for source in [
            include_str!("graph.rs"),
            include_str!("communities.rs"),
            include_str!("lang.rs"),
            include_str!("packages.rs"),
        ] {
            let pattern = concat!("skip_serializing_if", " = \"");
            for (i, _) in source.match_indices(pattern) {
                let helper = &source[i + pattern.len()..];
                assert!(
                    helper.starts_with("omit_"),
                    "{}",
                    &helper[..30.min(helper.len())]
                );
            }
        }
    }
}
