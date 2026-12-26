//! Which tests exercise a symbol or file: test files and test symbols that depend on it,
//! directly or through other code. Tests are recognised by path and name conventions
//! only, never by name similarity with the target.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde_json::{Value, json};

use crate::graph::{Confidence, Graph, SymKind};
use crate::query;

/// Conventions recognised, as an answer without tests and the README list them.
pub const CONVENTIONS: &str = "*.test.*, *.spec.*, files under tests/, test/, __tests__/ or \
Tests/, tests.* / test.* (e.g. Rust `mod tests;` in tests.rs, Django tests.py), test_*.py, \
*_test.py, *_test.go, *Tests.swift, and symbols inside a Rust `mod tests`; fixtures, testdata, \
__mocks__ and conftest.py are support, not tests";

/// A test file by its path (see `CONVENTIONS`).
pub fn is_test_file(path: &str) -> bool {
    let mut parts = path.rsplit('/');
    let name = parts.next().unwrap_or("");
    let dirs: Vec<&str> = parts.collect();
    // Test data and helpers live next to tests but are not tests to run.
    if name == "conftest.py"
        || dirs.iter().any(|d| {
            matches!(
                *d,
                "fixtures" | "fixture" | "__fixtures__" | "testdata" | "__mocks__"
            )
        })
    {
        return false;
    }
    if dirs
        .iter()
        .any(|d| matches!(*d, "tests" | "test" | "__tests__" | "Tests"))
    {
        return true;
    }
    let stem = name.split('.').next().unwrap_or("");
    let ext = name.rsplit('.').next().unwrap_or("");
    name.contains(".test.")
        || name.contains(".spec.")
        || matches!(stem, "tests" | "test")
        || (ext == "py" && (stem.starts_with("test_") || stem.ends_with("_test")))
        || (ext == "go" && stem.ends_with("_test"))
        || (ext == "swift" && stem.ends_with("Tests"))
}

/// A test node: anything in a test file, or a symbol inside a module named `tests` /
/// `test` (Rust's `#[cfg(test)] mod tests`).
pub fn is_test_node(g: &Graph, i: usize) -> bool {
    let n = &g.nodes[i];
    if n.kind == SymKind::External {
        return false;
    }
    if is_test_file(&n.file) {
        return true;
    }
    let mut p = n.parent;
    while let Some(q) = p {
        let node = &g.nodes[q];
        if node.kind == SymKind::Module && matches!(node.name.as_str(), "tests" | "test") {
            return true;
        }
        p = node.parent;
    }
    false
}

pub fn tests_for(g: &Graph, target: usize, depth: u32, limit: usize, min: Confidence) -> Value {
    find_tests(g, target, depth, min).full(g, limit)
}

/// The tests within `depth` hops from `target` over edges at least `min` sure.
pub(crate) fn find_tests(g: &Graph, target: usize, depth: u32, min: Confidence) -> TestsFor<'_> {
    // BFS over dependents from what a change to the target touches (itself, its members,
    // the methods they override). Symbols are reached through calls and references, files
    // through imports: a test importing the target's file is not taken as using every
    // symbol in it.
    let (mut seeds, overridden) = query::change_seeds(g, target, min);
    seeds.extend(overridden);
    let follow = query::Follow::from_start(g, target, min);
    let mut dist: HashMap<usize, u32> = HashMap::new();
    // dependent -> (node one step closer to the target, edge)
    let mut next: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    for &(s, _) in &seeds {
        if dist.insert(s, 0).is_none() {
            queue.push_back(s);
        }
    }
    while let Some(cur) = queue.pop_front() {
        let d = dist[&cur];
        if d >= depth {
            continue;
        }
        for &e in &g.in_edges[cur] {
            let edge = &g.edges[e];
            if !follow.follows(edge) {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(v) = dist.entry(edge.from) {
                v.insert(d + 1);
                next.insert(edge.from, (cur, e));
                queue.push_back(edge.from);
            }
        }
    }

    // Group the test nodes reached by file: closest distance, symbols, shortest path.
    struct Hit {
        distance: u32,
        node: usize,
        symbols: Vec<String>,
    }
    let mut by_file: BTreeMap<&str, Hit> = BTreeMap::new();
    let target_is_test = is_test_node(g, target);
    for (&n, &d) in &dist {
        if n == target || !is_test_node(g, n) {
            continue;
        }
        // Seeds are the target itself: count them only as a code target's own tests
        // (Rust `mod tests` inside a target file), never a test target's own parts.
        if d == 0 && (target_is_test || g.nodes[n].kind == SymKind::File) {
            continue;
        }
        let file = g.nodes[n].file.as_str();
        let hit = by_file.entry(file).or_insert(Hit {
            distance: d,
            node: n,
            symbols: Vec::new(),
        });
        // The closest node starts the path; at equal distance a symbol over its file.
        let rank = |i: usize| (g.nodes[i].kind == SymKind::File, i);
        if d < hit.distance || (d == hit.distance && rank(n) < rank(hit.node)) {
            hit.distance = d;
            hit.node = n;
        }
        if g.nodes[n].kind != SymKind::File {
            hit.symbols.push(g.qualified_name(n));
        }
    }
    let mut hits: Vec<(&str, Hit)> = by_file.into_iter().collect();
    hits.sort_by(|a, b| a.1.distance.cmp(&b.1.distance).then(a.0.cmp(b.0)));

    let tests = hits
        .into_iter()
        .map(|(file, mut hit)| {
            hit.symbols.sort();
            TestFile {
                file,
                distance: hit.distance,
                symbols: hit.symbols,
                path: if hit.distance == 0 {
                    format!("{} (inside the target)", g.nodes[hit.node].id)
                } else {
                    path_text(g, hit.node, &next)
                },
            }
        })
        .collect::<Vec<_>>();
    let note = tests.is_empty().then(|| empty_note(g, target, depth, min));
    TestsFor {
        target,
        tests,
        note,
    }
}

/// What an answer without tests means, not to be read as "there are none".
fn empty_note(g: &Graph, target: usize, depth: u32, min: Confidence) -> String {
    let mut note = format!(
        "no test uses this code, directly or through other code, within depth {depth}; tests \
         that launch the program or read files as text are not seen"
    );
    let guessed = guessed_dependents(g, target, depth, min);
    if guessed > 0 {
        note.push_str(&format!(
            "; {guessed} dependent{} left out, reached only through relations below \
             min_confidence={}: min_confidence=ambiguous follows them",
            if guessed == 1 { "" } else { "s" },
            min.as_str(),
        ));
    }
    note.push_str(&format!("; tests are recognised by path: {CONVENTIONS}"));
    note
}

/// The dependents of `target` within `depth` hops reached only over edges less than `min`
/// sure.
fn guessed_dependents(g: &Graph, target: usize, depth: u32, min: Confidence) -> usize {
    let any = Confidence::Ambiguous;
    let (mut seeds, overridden) = query::change_seeds(g, target, any);
    seeds.extend(overridden);
    let follow = query::Follow::from_start(g, target, any);
    let dependents = query::dependents(g, &seeds, depth, follow);
    dependents.iter().filter(|d| d.3 < min).count()
}

/// A test file reached from the target: how far, by which test symbols, along which path.
struct TestFile<'a> {
    file: &'a str,
    distance: u32,
    symbols: Vec<String>,
    path: String,
}

impl TestFile<'_> {
    fn is_direct(&self) -> bool {
        self.distance <= 1
    }

    fn detail(&self) -> Value {
        let mut v = json!({ "file": self.file });
        if !self.symbols.is_empty() {
            v["symbols"] = json!(self.symbols);
        }
        v["path"] = json!(self.path);
        if !self.is_direct() {
            v["distance"] = json!(self.distance);
        }
        v
    }
}

/// The tests that depend on a target, closest first.
pub(crate) struct TestsFor<'a> {
    target: usize,
    tests: Vec<TestFile<'a>>,
    /// When there are none.
    note: Option<String>,
}

impl TestsFor<'_> {
    /// The first `limit` test files with their detail, after the names of all of them when
    /// the limit leaves some out: the tests to run must be complete.
    pub(crate) fn full(&self, g: &Graph, limit: usize) -> Value {
        self.answer(g, limit, self.tests.len() > limit)
    }

    /// For a text answer too long for its budget: the names of all the test files first,
    /// then the detail, which is what gets cut.
    pub(crate) fn summary(&self, g: &Graph, limit: usize) -> Value {
        self.answer(g, limit, true)
    }

    fn answer(&self, g: &Graph, limit: usize, all_names: bool) -> Value {
        let total = self.tests.len();
        let mut out = json!({
            "target": query::summary(g, self.target),
            "test_files": total,
            "truncated": total > limit,
        });
        if let Some(note) = &self.note {
            out["note"] = json!(note);
        }
        if total > limit {
            out["beyond_limit"] = json!(format!(
                "{} of {total} test files only named, without symbols and path; limit={total} \
                 details all",
                total - limit
            ));
        }
        if all_names {
            out["tests_by_directory"] = self.by_directory();
        }
        let (direct, indirect): (Vec<&TestFile>, Vec<&TestFile>) =
            self.tests.iter().take(limit).partition(|t| t.is_direct());
        let details = |tests: Vec<&TestFile>| -> Vec<Value> {
            tests.into_iter().map(TestFile::detail).collect()
        };
        out["direct"] = json!(details(direct));
        out["indirect"] = json!(details(indirect));
        out
    }

    /// Every test file by name, direct ones first.
    fn by_directory(&self) -> Value {
        let files = |direct: bool| -> BTreeSet<&str> {
            let tests = self.tests.iter().filter(|t| t.is_direct() == direct);
            tests.map(|t| t.file).collect()
        };
        query::tests_by_directory(&files(true), &files(false))
    }
}

/// `test --calls--> helper --imports--> target`, following the recorded steps (labelled
/// with the confidence when not exact).
fn path_text(g: &Graph, start: usize, next: &HashMap<usize, (usize, usize)>) -> String {
    let mut text = g.nodes[start].id.clone();
    let mut cur = start;
    while let Some(&(to, e)) = next.get(&cur) {
        let edge = &g.edges[e];
        let kind = match edge.confidence.label() {
            Some(l) => format!("{} ({l})", edge.kind.as_str()),
            None => edge.kind.as_str().to_string(),
        };
        text.push_str(&format!(" --{kind}--> {}", g.nodes[to].id));
        cur = to;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_files_by_convention() {
        for p in [
            "src/a.test.ts",
            "web/b.spec.tsx",
            "src/__tests__/c.ts",
            "tests/graph.rs",
            "pkg/test/util.js",
            "app/test_models.py",
            "app/models_test.py",
            "store/store_test.go",
            "Tests/AppTests/ViewModelTests.swift",
            "Sources/App/ViewModelTests.swift",
            "src/parser/tests.rs",
            "app/tests.py",
        ] {
            assert!(is_test_file(p), "{p}");
        }
        for p in [
            "src/testing.rs",
            "src/latest.ts",
            "src/contest/x.py",
            "app/attestation.py",
            "store/store.go",
            "src/a.ts",
            "tests/fixtures/poly/py/app/models.py",
            "pkg/testdata/input.go",
            "src/__mocks__/api.ts",
            "tests/conftest.py",
        ] {
            assert!(!is_test_file(p), "{p}");
        }
    }
}
