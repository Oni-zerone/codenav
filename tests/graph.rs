//! End-to-end checks on the multi-language fixture in `tests/fixtures/poly`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

#[path = "../src/test_git.rs"]
mod test_git;

fn codenav() -> Command {
    test_git::detached(Command::new(env!("CARGO_BIN_EXE_codenav")))
}

fn fixture() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/poly"))
}

/// Calls a tool asking for the full structured result.
fn tool(name: &str, mut args: Value) -> Value {
    args["format"] = json!("json");
    let out = codenav()
        .args(["tool", name, &args.to_string(), "--path"])
        .arg(fixture())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The saved graph of `root`, through `codenav export`.
fn exported(root: &Path) -> Value {
    let out = codenav().arg("export").arg(root).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn tool_text(name: &str, args: Value) -> (bool, String) {
    tool_text_in(fixture(), name, args)
}

fn tool_text_in(root: &Path, name: &str, args: Value) -> (bool, String) {
    let out = codenav()
        .args(["tool", name, &args.to_string(), "--path"])
        .arg(root)
        .output()
        .unwrap();
    let text = if out.status.success() {
        out.stdout
    } else {
        out.stderr
    };
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

/// All non-containment edges of a node as `kind target-id` strings.
fn outgoing(id: &str) -> Vec<String> {
    let v = tool("get_symbol", json!({ "id": id, "include_code": false }));
    let mut out = Vec::new();
    for (kind, list) in v["outgoing"].as_object().unwrap() {
        for item in list.as_array().unwrap() {
            let target = item.as_str().or(item["id"].as_str()).unwrap();
            out.push(format!("{kind} {target}"));
        }
    }
    out
}

fn assert_has(edges: &[String], expected: &str) {
    assert!(
        edges.iter().any(|e| e == expected),
        "missing `{expected}` in {edges:#?}"
    );
}

#[test]
fn python_imports_calls_and_inheritance() {
    let users = outgoing("py/app/services/users.py");
    assert_has(&users, "imports py/app/models.py");
    assert_has(&users, "imports ext:requests");
    let create = outgoing("py/app/services/users.py::UserService::create");
    assert_has(&create, "calls py/app/models.py::User");
    assert_has(
        &create,
        "calls py/app/services/users.py::UserService::notify",
    );
    assert_has(
        &outgoing("py/app/models.py::User"),
        "inherits py/app/models.py::Base",
    );
}

#[test]
fn typescript_and_jsx() {
    let profile = outgoing("web/src/components/Profile.tsx::Profile");
    assert_has(&profile, "calls web/src/lib/api.ts::HttpClient");
    assert_has(&profile, "calls web/src/components/Avatar.tsx::Avatar");
    assert_has(&profile, "references web/src/lib/api.ts::Client");
    assert_has(
        &outgoing("web/src/lib/api.ts::HttpClient"),
        "inherits web/src/lib/api.ts::Client",
    );
}

#[test]
fn go_packages_and_receivers() {
    let main = outgoing("goapp/main.go::main");
    assert_has(&main, "calls goapp/internal/store/store.go::New");
    assert_has(&main, "calls goapp/internal/store/store.go::Store::Get");
}

#[test]
fn swift_protocols_and_extensions() {
    assert_has(
        &outgoing("ios/Sources/App/Model.swift::ItemStore"),
        "inherits ios/Sources/App/Model.swift::Repository",
    );
    assert_has(
        &outgoing("ios/Sources/App/ViewModel.swift::ViewModel::reset"),
        "calls ios/Sources/App/ViewModel.swift::ViewModel::refresh",
    );
}

#[test]
fn paths_and_impact() {
    let p = tool(
        "find_paths",
        json!({ "from": "py/app/services/users.py::UserService::notify", "to": "py/app/models.py::Base" }),
    );
    assert_eq!(p["found"], true);
    let impact = tool(
        "impact_analysis",
        json!({ "id": "py/app/models.py::format_name" }),
    );
    assert!(
        impact["by_file"]["py/app/services/users.py"].is_array(),
        "{impact:#}"
    );
}

#[test]
fn impact_reaches_callers_of_overridden_members() {
    let impact = tool(
        "impact_analysis",
        json!({ "id": "ios/Sources/App/Model.swift::ItemStore::load" }),
    );
    let swift = impact["by_file"]["ios/Sources/App/ViewModel.swift"].to_string();
    assert!(swift.contains("ViewModel::refresh"), "{impact:#}");
    assert_eq!(
        impact["overridden_members"],
        json!(["ios/Sources/App/Model.swift::Repository::load"]),
        "{impact:#}"
    );

    let impact = tool(
        "impact_analysis",
        json!({ "id": "web/src/lib/api.ts::HttpClient::get" }),
    );
    assert!(
        impact["by_file"]["web/src/components/Profile.tsx"].is_array(),
        "{impact:#}"
    );
    assert_eq!(
        impact["overridden_members"],
        json!(["web/src/lib/api.ts::Client::get"]),
        "{impact:#}"
    );
}

/// The call resolves to the interface method only (the caller imports just the
/// interface), so the implementation is reached only through the override link.
#[test]
fn impact_follows_overrides_across_files_and_levels() {
    let repo = TempRepo::new(
        "overrides",
        &[
            (
                "lib/client.ts",
                "export interface Client { get(path: string): string; }\n".into(),
            ),
            (
                "impl/http.ts",
                "import { Client } from '../lib/client';\n\
                 export class HttpClient implements Client {\n  get(path: string): string { return path; }\n}\n"
                    .into(),
            ),
            (
                "impl/cached.ts",
                "import { HttpClient } from './http';\n\
                 export class CachedClient extends HttpClient {\n  get(path: string): string { return path; }\n  clear() {}\n}\n"
                    .into(),
            ),
            (
                "impl/mock.ts",
                "import { Client } from '../lib/client';\n\
                 export class MockClient implements Client {\n  get(path: string): string { return ''; }\n}\n"
                    .into(),
            ),
            (
                "app/use.ts",
                "import { Client } from '../lib/client';\n\
                 export function load(c: Client) { return c.get('/x'); }\n"
                    .into(),
            ),
        ],
    );
    let impact = |id: &str| {
        let (ok, text) = tool_text_in(
            &repo.0,
            "impact_analysis",
            json!({ "id": id, "format": "json" }),
        );
        assert!(ok, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()
    };

    // Precondition: the call is linked to the interface only.
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "app/use.ts::load", "format": "json" }),
    );
    assert!(ok && text.contains("lib/client.ts::Client::get"), "{text}");
    assert!(!text.contains("impl/http.ts::HttpClient::get"), "{text}");

    let v = impact("impl/http.ts::HttpClient::get");
    assert!(v["by_file"]["app/use.ts"].is_array(), "{v:#}");
    assert_eq!(
        v["overridden_members"],
        json!(["lib/client.ts::Client::get"]),
        "{v:#}"
    );

    // Two levels up: CachedClient -> HttpClient -> Client.
    let v = impact("impl/cached.ts::CachedClient::get");
    assert!(v["by_file"]["app/use.ts"].is_array(), "{v:#}");
    assert_eq!(
        v["overridden_members"],
        json!([
            "impl/http.ts::HttpClient::get",
            "lib/client.ts::Client::get"
        ]),
        "{v:#}"
    );

    // Analysing the whole class covers its methods' overrides too.
    let v = impact("impl/cached.ts::CachedClient");
    assert!(v["by_file"]["app/use.ts"].is_array(), "{v:#}");

    // Only supertypes: a sibling implementation is not pulled in, and a method that
    // overrides nothing reports no overridden members.
    let v = impact("impl/http.ts::HttpClient::get");
    assert!(!v.to_string().contains("MockClient"), "{v:#}");
    let v = impact("impl/cached.ts::CachedClient::clear");
    assert!(v.get("overridden_members").is_none(), "{v:#}");
}

/// Community of every non-external node in the fixture, by node id.
fn fixture_communities() -> (Value, Vec<(String, u64)>) {
    let out = codenav().arg("index").arg(fixture()).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let g = exported(fixture());
    let mut nodes = Vec::new();
    for n in g["nodes"].as_array().unwrap() {
        match n["community"].as_u64() {
            Some(c) => nodes.push((n["id"].as_str().unwrap().to_string(), c)),
            None => assert_eq!(n["kind"], "external", "{n}"),
        }
    }
    (g, nodes)
}

#[test]
fn communities_separate_the_fixture_apps() {
    let (g, nodes) = fixture_communities();
    let communities = g["communities"].as_array().unwrap();
    let mut app_of = std::collections::HashMap::new();
    for (id, c) in &nodes {
        let app = id.split('/').next().unwrap();
        let prev = app_of.entry(*c).or_insert(app);
        assert_eq!(*prev, app, "community {c} mixes {prev} and {app}");
    }
    for app in ["py", "web", "goapp", "ios"] {
        assert!(app_of.values().any(|a| *a == app), "{app} has no community");
    }
    // Ids are dense, largest first, and sizes match the nodes.
    for (c, info) in communities.iter().enumerate() {
        let size = nodes.iter().filter(|(_, n)| *n == c as u64).count();
        assert_eq!(info["size"], json!(size), "{info}");
        assert!(!info["label"].as_str().unwrap().is_empty());
    }
    let sizes: Vec<u64> = communities
        .iter()
        .map(|c| c["size"].as_u64().unwrap())
        .collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");

    // Deterministic: re-indexing gives the same assignment.
    let (_, again) = fixture_communities();
    assert_eq!(nodes, again);
}

#[test]
fn community_tools() {
    let ios = "ios/Sources/App/Model.swift::ItemStore";
    let c = tool("get_community", json!({ "id": ios }));
    assert_eq!(c["node"], ios, "{c:#}");
    let files = c["files"].to_string();
    assert!(files.contains("ios/Sources/App/Model.swift"), "{c:#}");
    assert!(!files.contains("py/"), "{c:#}");
    let members = c["members"].to_string();
    assert!(members.contains(ios), "{c:#}");

    // Same community by number, and from get_symbol / graph_overview.
    let id = c["id"].clone();
    let by_number = tool("get_community", json!({ "community": id }));
    assert_eq!(by_number["label"], c["label"]);
    assert!(by_number.get("node").is_none());
    let sym = tool("get_symbol", json!({ "id": ios, "include_code": false }));
    assert_eq!(sym["community"]["id"], id, "{sym:#}");
    assert_eq!(sym["community"]["label"], c["label"]);
    let overview = tool("graph_overview", json!({}));
    let largest = overview["largest_communities"].as_array().unwrap();
    assert_eq!(
        overview["community_count"],
        json!(largest.len()),
        "{overview:#}"
    );
    assert!(
        largest
            .iter()
            .any(|l| l["id"] == id && l["label"] == c["label"])
    );

    // Limit, and the error paths.
    let small = tool("get_community", json!({ "id": ios, "limit": 1 }));
    assert_eq!(small["members"].as_array().unwrap().len(), 1);
    assert_eq!(small["truncated"], true);
    for (args, expected) in [
        (json!({ "community": 999 }), "no community 999"),
        (json!({}), "pass `id`"),
        (json!({ "id": "ext:Foundation" }), "has no community"),
    ] {
        let (ok, text) = tool_text("get_community", args);
        assert!(!ok && text.contains(expected), "{text}");
    }
}

#[test]
fn hub_percentile_is_kept_across_reindexing() {
    let repo = TempRepo::new(
        "hubpct",
        &[("a.py", "def f():\n    g()\n\ndef g():\n    pass\n".into())],
    );
    let saved = || -> Value { exported(&repo.0)["hub_percentile"].clone() };
    let run = |args: &[&str]| -> String {
        let out = codenav()
            .args(args)
            .arg("--path")
            .arg(&repo.0)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let index = |extra: &[&str]| {
        let out = codenav()
            .arg("index")
            .args(extra)
            .arg(&repo.0)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    index(&["--hub-percentile", "90"]);
    assert_eq!(saved(), json!(90.0));
    // A plain `index` keeps the saved value.
    index(&[]);
    assert_eq!(saved(), json!(90.0));
    // `tool` re-indexing a stale graph keeps it too.
    std::fs::write(repo.0.join("b.py"), "def h():\n    pass\n").unwrap();
    let log = run(&["tool", "graph_overview"]);
    assert!(log.contains("stale"), "{log}");
    assert_eq!(saved(), json!(90.0));
    // An explicit value replaces it.
    index(&["--hub-percentile", "100"]);
    assert_eq!(saved(), json!(100.0));
    // `serve` with a different value re-indexes instead of reusing the fresh graph.
    let out = codenav()
        .args(["serve", "--hub-percentile", "80"])
        .arg(&repo.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && log.contains("hub percentile changed (100 → 80)"),
        "{log}"
    );
    assert_eq!(saved(), json!(80.0));

    // An index in an old format is reported as such, not as missing.
    std::fs::write(
        repo.0.join(".codenav/graph.cnav"),
        r#"{"version":1,"root":"","indexed_at":0,"nodes":[],"edges":[]}"#,
    )
    .unwrap();
    let log = run(&["tool", "graph_overview"]);
    assert!(
        log.contains("outdated") && !log.contains("no index found"),
        "{log}"
    );
    // The saved percentile of an outdated index is not trusted: back to the default.
    assert_eq!(saved(), json!(99.0));
}

/// Confidence of the edge `from -kind-> to` as get_symbol reports it.
fn confidence(from: &str, kind: &str, to: &str) -> String {
    let v = tool("get_symbol", json!({ "id": from, "include_code": false }));
    let list = v["outgoing"][kind]
        .as_array()
        .unwrap_or_else(|| panic!("{from} has no {kind} edges: {v:#}"));
    for item in list {
        if item.as_str() == Some(to) {
            return "exact".into();
        }
        if item["id"] == to {
            return item["confidence"].as_str().unwrap_or("exact").into();
        }
    }
    panic!("no {kind} edge {from} -> {to}: {v:#}")
}

#[test]
fn edges_carry_the_expected_confidence() {
    let cases = [
        // Same file / imported file / self / package qualifier: exact.
        (
            "py/app/models.py::User",
            "inherits",
            "py/app/models.py::Base",
            "exact",
        ),
        (
            "py/app/services/users.py::UserService::create",
            "calls",
            "py/app/models.py::User",
            "exact",
        ),
        (
            "ios/Sources/App/ViewModel.swift::ViewModel::reset",
            "calls",
            "ios/Sources/App/ViewModel.swift::ViewModel::refresh",
            "exact",
        ),
        (
            "goapp/main.go::main",
            "calls",
            "goapp/internal/store/store.go::New",
            "exact",
        ),
        (
            "py/app/services/users.py",
            "imports",
            "py/app/models.py",
            "exact",
        ),
        // Same directory, no import (Swift) / unknown receiver with a unique method: inferred.
        (
            "ios/Sources/App/ViewModel.swift::ViewModel",
            "references",
            "ios/Sources/App/Model.swift::Repository",
            "inferred",
        ),
        (
            "goapp/main.go::main",
            "calls",
            "goapp/internal/store/store.go::Store::Get",
            "inferred",
        ),
        // Several same-named candidates: ambiguous.
        (
            "ios/Sources/App/ViewModel.swift::ViewModel::refresh",
            "calls",
            "ios/Sources/App/Model.swift::Repository::load",
            "ambiguous",
        ),
        (
            "ios/Sources/App/ViewModel.swift::ViewModel::refresh",
            "calls",
            "ios/Sources/App/Model.swift::ItemStore::load",
            "ambiguous",
        ),
        (
            "web/src/components/Profile.tsx::Profile",
            "calls",
            "web/src/lib/api.ts::HttpClient::get",
            "ambiguous",
        ),
    ];
    for (from, kind, to, expected) in cases {
        assert_eq!(
            confidence(from, kind, to),
            expected,
            "{from} -{kind}-> {to}"
        );
    }

    let overview = tool("graph_overview", json!({}));
    let shares = &overview["edge_confidence"];
    let total: f64 = ["exact", "inferred", "ambiguous"]
        .iter()
        .map(|c| shares[c]["percent"].as_f64().unwrap())
        .sum();
    assert!((total - 100.0).abs() < 0.5, "{shares}");
    assert!(
        shares["ambiguous"]["edges"].as_u64().unwrap() >= 3,
        "{shares}"
    );
}

#[test]
fn min_confidence_filters_traversals() {
    let refresh = "ios/Sources/App/ViewModel.swift::ViewModel::refresh";
    let load = "ios/Sources/App/Model.swift::ItemStore::load";

    let all = tool(
        "get_neighbors",
        json!({ "id": refresh, "direction": "out" }),
    )
    .to_string();
    assert!(
        all.contains(load) && all.contains("\"confidence\":\"ambiguous\""),
        "{all}"
    );
    let sure = tool(
        "get_neighbors",
        json!({ "id": refresh, "direction": "out", "min_confidence": "inferred" }),
    )
    .to_string();
    assert!(
        !sure.contains(load) && sure.contains("ViewModel::render"),
        "{sure}"
    );

    let impact = tool("impact_analysis", json!({ "id": load }));
    let text = impact["by_file"].to_string();
    assert!(
        text.contains("ViewModel::refresh (method) via called_by [depth 1, ambiguous]"),
        "{impact:#}"
    );
    // The weakest link is reported along the path.
    assert!(
        text.contains("ViewModel::reset (method) via called_by [depth 2, ambiguous]"),
        "{impact:#}"
    );
    let impact = tool(
        "impact_analysis",
        json!({ "id": load, "min_confidence": "exact" }),
    );
    assert_eq!(impact["affected_symbols"], 0, "{impact:#}");

    let path = |min: &str| {
        tool(
            "find_paths",
            json!({ "from": refresh, "to": load, "directed": true, "min_confidence": min }),
        )["found"]
            .clone()
    };
    assert_eq!(path("ambiguous"), true);
    assert_eq!(path("exact"), false);

    let (ok, text) = tool_text(
        "explore",
        json!({ "seeds": [refresh], "question": "", "min_confidence": "exact" }),
    );
    assert!(
        ok && text.contains("min confidence: exact") && !text.contains(load),
        "{text}"
    );

    let (ok, text) = tool_text(
        "get_neighbors",
        json!({ "id": refresh, "min_confidence": "sure" }),
    );
    assert!(
        !ok && text.contains("exact, inferred or ambiguous"),
        "{text}"
    );
}

#[test]
fn audit_edges_lists_guesses() {
    let v = tool("audit_edges", json!({}));
    assert_eq!(v["confidence"], "ambiguous");
    assert_eq!(
        v["totals_by_kind"]["calls"]["ambiguous"], v["matching_edges"],
        "{v:#}"
    );
    let swift = v["by_file"]["ios/Sources/App/ViewModel.swift"].to_string();
    assert!(
        swift
            .contains("L7 ViewModel::refresh calls → ios/Sources/App/Model.swift::ItemStore::load"),
        "{v:#}"
    );

    let v = tool(
        "audit_edges",
        json!({ "confidence": "inferred", "path": "goapp/" }),
    );
    assert_eq!(v["matching_edges"], 1, "{v:#}");
    assert!(
        v["by_file"]["goapp/main.go"]
            .to_string()
            .contains("Store::Get"),
        "{v:#}"
    );

    let v = tool(
        "audit_edges",
        json!({ "confidence": "exact", "edge_kinds": ["imports"], "limit": 2 }),
    );
    assert_eq!(
        v["by_file"]
            .as_object()
            .unwrap()
            .values()
            .map(|l| l.as_array().unwrap().len())
            .sum::<usize>(),
        2
    );
    assert_eq!(v["truncated"], true);
}

#[test]
fn owner_and_overload_confidence() {
    let repo = TempRepo::new(
        "confowner",
        &[
            ("src/a.rs", "pub struct Foo;\n".into()),
            ("src/b.rs", "pub struct Foo;\n".into()),
            // `impl Foo` with two candidate owners in the directory: a guess.
            ("src/c.rs", "impl Foo {\n    pub fn m(&self) {}\n}\n".into()),
            // Two same-named members of the current type: the owner is certain.
            (
                "src/d.rs",
                "pub struct T;\nimpl T {\n    fn f(&self) {}\n    fn show(&self) { self.f(); }\n}\n\
                 impl Other for T {\n    fn f(&self) {}\n}\n"
                    .into(),
            ),
        ],
    );
    let symbol = |id: &str| -> Value {
        let (ok, text) = tool_text_in(
            &repo.0,
            "get_symbol",
            json!({ "id": id, "include_code": false, "format": "json" }),
        );
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };
    let foo = symbol("src/a.rs::Foo");
    assert_eq!(
        foo["outgoing"]["contains"],
        json!([{ "id": "src/c.rs::Foo::m", "confidence": "ambiguous" }]),
        "{foo:#}"
    );
    let show = symbol("src/d.rs::T::show");
    let calls = show["outgoing"]["calls"].to_string();
    assert!(
        calls.contains("src/d.rs::T::f") && !calls.contains("confidence"),
        "{show:#}"
    );

    // audit_edges paths are whole components.
    let (ok, text) = tool_text_in(
        &repo.0,
        "audit_edges",
        json!({ "confidence": "exact", "path": "src/a", "format": "json" }),
    );
    assert!(ok, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["matching_edges"],
        0,
        "{text}"
    );
}

/// get_symbol (JSON) of `id` in a temporary repository.
fn symbol_in(repo: &TempRepo, id: &str) -> Value {
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": id, "include_code": false, "format": "json" }),
    );
    assert!(ok, "{id}: {text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn jsx_lowercase_tags_are_not_calls() {
    let repo = TempRepo::new(
        "jsx",
        &[
            (
                "a.ts",
                "export function render() {\n  const p = (t: string) => `<p>${t}</p>`;\n  return [\"x\"].map(p).join(\"\");\n}\n\
                 function summary() { return 1; }\n"
                    .into(),
            ),
            (
                "ui.tsx",
                "export function Card() { return null; }\n".into(),
            ),
            (
                "b.tsx",
                "import * as ui from './ui';\nimport { Card } from './ui';\n\
                 export function Page() {\n  return <details><summary>s</summary><p>ciao</p><Card /><ui.Card></ui.Card></details>;\n}\n"
                    .into(),
            ),
        ],
    );
    let page = symbol_in(&repo, "b.tsx::Page");
    let calls = page["outgoing"]["calls"].to_string();
    assert!(calls.contains("ui.tsx::Card"), "{page:#}");
    assert!(
        !calls.contains("render") && !calls.contains("summary"),
        "{page:#}"
    );
    // Both the plain and the qualified tag count as calls to the component.
    assert!(
        page["outgoing"]["calls"]
            .to_string()
            .contains("\"count\":2"),
        "{page:#}"
    );
    let p = symbol_in(&repo, "a.ts::render::p");
    assert!(p["incoming"].get("called_by").is_none(), "{p:#}");
}

#[test]
fn js_resolution_respects_module_scope() {
    let repo = TempRepo::new(
        "jsscope",
        &[
            // Same-named private helpers in two files that don't import each other.
            ("lib/a.ts", "function helper() {}\nexport function a() { helper(); }\n".into()),
            ("lib/b.ts", "function helper() {}\nexport function shared() {}\nexport class Repo { fetchAll() {} }\n".into()),
            ("app/c.ts", "export function c() { helper(); }\n".into()),
            // Barrel re-export, explicit import, nested function, instance method.
            ("lib/index.ts", "export * from './b';\n".into()),
            (
                "app/d.ts",
                "import { shared } from '../lib/index';\n\
                 export function d(r: any) {\n  shared();\n  r.fetchAll();\n  function inner() {}\n  inner();\n}\n\
                 export function e() { inner(); }\n"
                    .into(),
            ),
            // A plain script: its top-level functions are globals.
            ("web/globals.js", "function legacyGlobal() {}\n".into()),
            ("web/page.js", "legacyGlobal();\n".into()),
        ],
    );
    let a = symbol_in(&repo, "lib/a.ts::a");
    assert_eq!(
        a["outgoing"]["calls"],
        json!([{ "id": "lib/a.ts::helper", "call_sites": [2] }]),
        "{a:#}"
    );
    let c = symbol_in(&repo, "app/c.ts::c");
    assert!(
        c["outgoing"].get("calls").is_none(),
        "no import, no edge: {c:#}"
    );

    let d = symbol_in(&repo, "app/d.ts::d");
    let calls = d["outgoing"]["calls"].to_string();
    assert!(
        calls.contains("\"lib/b.ts::shared\""),
        "barrel import is exact: {d:#}"
    );
    assert!(calls.contains("lib/b.ts::Repo::fetchAll"), "{d:#}");
    assert!(calls.contains("app/d.ts::d::inner"), "{d:#}");
    let e = symbol_in(&repo, "app/d.ts::e");
    assert!(
        e["outgoing"].get("calls").is_none(),
        "nested functions are local: {e:#}"
    );

    let page = symbol_in(&repo, "web/page.js");
    assert!(
        page["outgoing"]["calls"]
            .to_string()
            .contains("web/globals.js::legacyGlobal"),
        "{page:#}"
    );
}

/// The calls of `id` as `target [lines] confidence`, sorted.
fn calls_of(repo: &TempRepo, id: &str) -> Vec<String> {
    edges_of(repo, "calls", id)
}

/// The edges of this kind from `id`: `<target id> <lines> <confidence>`.
fn edges_of(repo: &TempRepo, kind: &str, id: &str) -> Vec<String> {
    let g = exported(&repo.0);
    let ids = |k: &str, e: &Value| g["nodes"][e[k].as_u64().unwrap() as usize]["id"].clone();
    let edges = g["edges"].as_array().unwrap().iter();
    let mut found: Vec<String> = edges
        .filter(|e| e["kind"] == kind && ids("from", e) == id)
        .map(|e| {
            let conf = e["confidence"].as_str().unwrap_or("exact");
            format!("{} {} {conf}", ids("to", e).as_str().unwrap(), e["lines"])
        })
        .collect();
    found.sort();
    found
}

/// A temporary repository, indexed.
fn indexed(name: &str, files: &[(&str, &str)]) -> TempRepo {
    let files: Vec<_> = files.iter().map(|&(p, s)| (p, s.to_string())).collect();
    let repo = TempRepo::new(name, &files);
    index_again(&repo);
    repo
}

fn index_again(repo: &TempRepo) {
    let out = codenav().arg("index").arg(&repo.0).output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_call_without_a_receiver_is_not_to_the_method_around() {
    let repo = indexed(
        "barecalls",
        &[
            ("s/sel.ts", "export function near(ed, at) { return 1; }\n"),
            (
                "s/ed.ts",
                "import { near } from \"./sel.js\";\nfunction far(ed) { return 2; }\n\
                 export class Ed {\n  near(at: number) {\n    return near(this, at);\n  }\n\
                 \x20 far() { return far(this); }\n  both() { return this.near(1) + this.far(); }\n\
                 \x20 lost() { return both(); }\n}\n",
            ),
            ("p/sel.py", "def near(ed):\n    return 1\n"),
            (
                "p/ed.py",
                "from p.sel import near\n\ndef far(ed):\n    return 2\n\nclass Ed:\n\
                 \x20   def near(self):\n        return near(self)\n\
                 \x20   def far(self):\n        return far(self) + self.near()\n\
                 \x20   def make():\n        return 1\n\
                 \x20   made = make()\n",
            ),
            ("r/src/sel.rs", "pub fn near(at: u32) -> u32 { at }\n"),
            (
                "r/src/lib.rs",
                "mod sel;\nuse sel::near;\nfn far(at: u32) -> u32 { at }\npub struct Ed;\n\
                 impl Ed {\n    fn near(&self) -> u32 { near(1) }\n\
                 \x20   fn far(&self) -> u32 { far(1) + self.near() }\n}\n",
            ),
            (
                "g/sel.go",
                "package g\n\nfunc near(at int) int { return at }\n",
            ),
            (
                "g/ed.go",
                "package g\n\ntype Ed struct{}\n\nfunc far(at int) int { return at }\n\
                 func (e Ed) near() int { return near(1) }\n\
                 func (e Ed) far() int { return far(1) + e.near() }\n\
                 func (e Ed) lost() int { return solo() }\n\
                 func (e Ed) solo() int { return 1 }\n",
            ),
            // In Swift `self` is implicit.
            (
                "w/Ed.swift",
                "class Ed {\n  func near() -> Int { return 1 }\n  func far() -> Int { return near() }\n}\n",
            ),
        ],
    );
    for (id, calls) in [
        ("s/ed.ts::Ed::near", vec!["s/sel.ts::near [5] exact"]),
        ("s/ed.ts::Ed::far", vec!["s/ed.ts::far [7] exact"]),
        (
            "s/ed.ts::Ed::both",
            vec!["s/ed.ts::Ed::far [8] exact", "s/ed.ts::Ed::near [8] exact"],
        ),
        ("s/ed.ts::Ed::lost", vec![]),
        ("p/ed.py::Ed::near", vec!["p/sel.py::near [8] exact"]),
        (
            "p/ed.py::Ed::far",
            vec!["p/ed.py::Ed::near [10] exact", "p/ed.py::far [10] exact"],
        ),
        // The names of a class are in scope in its body, not in its methods.
        ("p/ed.py::Ed", vec!["p/ed.py::Ed::make [13] exact"]),
        (
            "r/src/lib.rs::Ed::near",
            vec!["r/src/sel.rs::near [6] exact"],
        ),
        (
            "r/src/lib.rs::Ed::far",
            vec![
                "r/src/lib.rs::Ed::near [7] exact",
                "r/src/lib.rs::far [7] exact",
            ],
        ),
        ("g/ed.go::Ed::near", vec!["g/sel.go::near [6] inferred"]),
        (
            "g/ed.go::Ed::far",
            vec!["g/ed.go::Ed::near [7] inferred", "g/ed.go::far [7] exact"],
        ),
        ("g/ed.go::Ed::lost", vec![]),
        (
            "w/Ed.swift::Ed::far",
            vec!["w/Ed.swift::Ed::near [3] exact"],
        ),
    ] {
        assert_eq!(calls_of(&repo, id), calls, "{id}");
    }
}

#[test]
fn a_rust_macro_call_only_goes_to_a_macro() {
    let repo = indexed(
        "macrocalls",
        &[(
            "src/lib.rs",
            "macro_rules! shout {\n    ($a:expr) => { $a };\n}\n\
             fn json(x: u32) -> u32 { x }\n\
             struct Cache { kind: char }\n\
             impl Cache {\n    fn matches(&self) -> bool { true }\n\
             \x20   fn shout(&self) -> bool { shout!(self.kind == 'a') }\n}\n\
             fn is_digit(c: &Cache) -> bool { matches!(c.kind, '0'..='9') }\n\
             fn run(c: &Cache) -> u32 { json!({}); c.matches(); json(1) }\n\
             fn twice(c: Cache) -> bool { shout!(c).shout() }\n",
        )],
    );
    assert_eq!(
        calls_of(&repo, "src/lib.rs::twice"),
        [
            "src/lib.rs::Cache::shout [12] inferred",
            "src/lib.rs::shout [12] exact"
        ]
    );
    assert_eq!(calls_of(&repo, "src/lib.rs::is_digit"), [""; 0]);
    assert_eq!(
        calls_of(&repo, "src/lib.rs::Cache::shout"),
        ["src/lib.rs::shout [8] exact"]
    );
    assert_eq!(
        calls_of(&repo, "src/lib.rs::run"),
        [
            "src/lib.rs::Cache::matches [11] inferred",
            "src/lib.rs::json [11] exact"
        ]
    );
    // What a macro takes is still read.
    let kind = symbol_in(&repo, "src/lib.rs::Cache::kind");
    let readers = kind["incoming"]["read_by"].to_string();
    assert!(readers.contains("is_digit"), "{kind:#}");
    assert!(readers.contains("Cache::shout"), "{kind:#}");
}

#[test]
fn a_rust_method_is_not_the_child_of_a_type_declared_in_it() {
    let repo = indexed(
        "visitor",
        &[
            (
                "src/lib.rs",
                "pub mod de;\npub mod local;\npub mod value;\npub fn helper() {}\n",
            ),
            (
                "src/value.rs",
                "pub enum Value { Null }\npub struct Shape;\n",
            ),
            (
                "src/de.rs",
                "use crate::helper;\nuse crate::value::Value;\n\
                 impl<'de> Deserialize<'de> for Value {\n    fn deserialize() -> Value {\n\
                 \x20       struct ValueVisitor;\n\
                 \x20       impl<'de> Visitor<'de> for ValueVisitor {\n\
                 \x20           type Value = Value;\n\
                 \x20           fn visit(self) -> Value { helper(); Value::Null }\n\
                 \x20       }\n        ValueVisitor.visit()\n    }\n}\n",
            ),
            (
                "src/local.rs",
                "use crate::helper;\nuse crate::value::Shape;\n\
                 impl Shape {\n    fn draw(&self) {\n        struct Shape;\n        helper();\n    }\n}\n",
            ),
        ],
    );
    let ids: Vec<String> = exported(&repo.0)["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    for id in [
        "src/de.rs::Value::deserialize",
        "src/de.rs::Value::deserialize::ValueVisitor::visit",
    ] {
        assert!(ids.iter().any(|i| i == id), "{id}: {ids:#?}");
    }
    // They climb the parents: with a cycle they would not return.
    for name in ["impact_analysis", "tests_for"] {
        let (ok, out) = tool_text_in(&repo.0, name, json!({"id": "src/lib.rs::helper"}));
        assert!(ok, "{name}: {out}");
    }
    let calls = calls_of(&repo, "src/de.rs::Value::deserialize::ValueVisitor::visit");
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("src/lib.rs::helper [8]")),
        "{calls:?}"
    );
}

#[test]
fn an_associated_type_is_not_what_a_bare_name_means() {
    let repo = indexed(
        "associated",
        &[
            (
                "src/item.rs",
                "pub struct Item;\npub struct Error;\npub struct ParseFailed;\npub struct Small;\n",
            ),
            (
                // In an `impl`.
                "src/one.rs",
                "use crate::item::{Item, Small};\npub struct Rows;\n\
                 impl Iterator for Rows {\n    type Item = u8;\n}\n\
                 impl Clone for Item {\n    fn clone(&self) -> Item { Item }\n}\n\
                 impl TryFrom<u8> for Small {\n    type Error = u8;\n}\n",
            ),
            (
                // In a trait.
                "src/two.rs",
                "use crate::item::Item;\npub trait Source { type Item; }\n\
                 impl Drop for Item {\n    fn drop(&mut self) {}\n}\n",
            ),
            (
                // Nor is a trait of another crate the struct called so.
                "src/three.rs",
                "use crate::item::ParseFailed;\nimpl std::error::Error for ParseFailed {}\n",
            ),
        ],
    );
    let graph = exported(&repo.0);
    let nodes = graph["nodes"].as_array().unwrap();
    for id in ["src/one.rs::Item::clone", "src/two.rs::Item::drop"] {
        let node = nodes.iter().find(|n| n["id"] == id);
        let parent = node.unwrap_or_else(|| panic!("{id}: {nodes:#?}"))["parent"].as_u64();
        let parent = &nodes[parent.unwrap() as usize];
        assert_eq!(parent["id"], "src/item.rs::Item", "{id}");
    }
    let edges = graph["edges"].as_array().unwrap();
    let inherits: Vec<&Value> = edges.iter().filter(|e| e["kind"] == "inherits").collect();
    assert!(inherits.is_empty(), "{inherits:#?}");
}

#[test]
fn calls_through_a_barrel_follow_the_name() {
    let base = [
        (
            "src/legacy.ts",
            "export function helper() { return 1; }\nexport function conf() { return 2; }\n",
        ),
        ("src/new.ts", "export function modern() { return 3; }\n"),
        (
            "lib/user.ts",
            "import { conf } from '../src/index';\nexport function user() { return conf(); }\n",
        ),
        ("src/chain.ts", "export * from './legacy';\n"),
        // `loop.ts` and the barrel export each other.
        (
            "src/loop.ts",
            "export * from './index';\nexport { conf as again } from './index';\n",
        ),
        (
            "src/hidden.ts",
            "function conf() {}\nexport default conf;\nexport function other() {}\n",
        ),
        (
            "src/common.js",
            "function conf() {}\nmodule.exports = { conf };\n",
        ),
    ];
    let legacy = &["src/legacy.ts::conf [2] exact"][..];
    let cases: &[(&str, &[&str])] = &[
        (
            "export { modern as conf } from './new'; export { helper } from './legacy';\n",
            &["src/new.ts::modern [2] exact"],
        ),
        (
            "export function conf() {}\nexport { helper } from './legacy';\n",
            &["src/index.ts::conf [2] exact"],
        ),
        ("export { helper } from './legacy';\n", &[]),
        ("export * as ns from './legacy';\n", &[]),
        (
            "export { default } from './hidden'; export { helper } from './legacy';\n",
            &[],
        ),
        (
            "export { default as conf } from './hidden'; export { helper } from './legacy';\n",
            &["src/hidden.ts::conf [2] exact"],
        ),
        ("export * from './hidden';\n", &[]),
        // What the barrel names hides what its `export *` pass on.
        (
            "export function conf() {}\nexport * from './legacy';\n",
            &["src/index.ts::conf [2] exact"],
        ),
        ("export { conf } from './legacy';\n", legacy),
        ("export * from './legacy';\n", legacy),
        ("export * from './legacy'; export * from 'ext';\n", legacy),
        ("export { conf } from './chain';\n", legacy),
        ("export * from './chain';\n", legacy),
        ("export * from './loop'; export * from './chain';\n", legacy),
        (
            "export { again as conf } from './loop'; export { helper } from './chain';\n",
            &[],
        ),
        (
            "import { conf } from './legacy';\nexport { conf };\n",
            legacy,
        ),
        (
            "import { conf as c } from './legacy';\nexport { c as conf };\n",
            legacy,
        ),
        (
            "export * from './common';\n",
            &["src/common.js::conf [2] exact"],
        ),
    ];
    for (barrel, calls) in cases {
        let files: Vec<_> = base
            .iter()
            .copied()
            .chain([("src/index.ts", *barrel)])
            .collect();
        let repo = indexed("barrel", &files);
        assert_eq!(calls_of(&repo, "lib/user.ts::user"), *calls, "{barrel}");
    }
}

#[test]
fn a_name_a_barrel_takes_from_a_package_is_only_a_guess() {
    let user = "import { conf } from './index'; export function user() { return conf(); }\n";
    for source in ["ext", "./generated"] {
        let index =
            format!("export {{ conf }} from '{source}'; export {{ helper }} from './legacy';\n");
        let repo = indexed(
            "barrelext",
            &[
                (
                    "src/legacy.ts",
                    "export function helper() { return 1; }\nexport function conf() { return 2; }\n",
                ),
                ("src/index.ts", &index),
                ("src/user.ts", user),
                // The same as when it is imported from the package directly.
                ("src/direct.ts", &user.replace("./index", source)),
            ],
        );
        for id in ["src/user.ts::user", "src/direct.ts::user"] {
            let calls = calls_of(&repo, id);
            assert_eq!(calls, ["src/legacy.ts::conf [1] inferred"], "{id} {source}");
        }
    }
}

#[test]
fn an_import_with_an_alias_is_not_another_function_with_that_name() {
    let repo = indexed(
        "importalias",
        &[
            (
                "a.ts",
                "export function helper() {}\nexport function conf() {}\nexport { conf as old };\n",
            ),
            (
                "alias.ts",
                "import { helper as conf } from './a';\nexport function f() { conf(); }\n",
            ),
            (
                "back.ts",
                "import { old as conf } from './a';\nexport function f() { conf(); }\n",
            ),
            (
                "ext.ts",
                "import { helper } from './a';\nimport { conf } from 'ext';\nexport function f() { conf(); }\n",
            ),
        ],
    );
    assert_eq!(calls_of(&repo, "alias.ts::f"), ["a.ts::helper [2] exact"]);
    assert_eq!(calls_of(&repo, "back.ts::f"), ["a.ts::conf [2] exact"]);
    assert_eq!(calls_of(&repo, "ext.ts::f"), ["a.ts::conf [3] inferred"]);
}

#[test]
fn a_name_imported_under_an_alias_is_followed() {
    let base = [
        (
            "a.ts",
            "export function run() { return 1; }\nexport default function start() {}\n\
             export class Store {\n  static open() {}\n  get() {}\n}\n",
        ),
        (
            "b.ts",
            "export function run() { return 2; }\nexport class Store { static open() {} }\n",
        ),
        // Has the names the aliases below give.
        (
            "names.ts",
            "export function runA() {}\nexport class S { static open() {} }\nexport function begin() {}\n",
        ),
        (
            "index.ts",
            "export { run as go, Store as Shop, default as boot } from './a';\n",
        ),
    ];
    for (what, user, calls) in [
        (
            "with the original name imported from elsewhere",
            "import { run as runA } from './a';\nimport { run } from './b';\n\
             export function f() { return runA() + run(); }\n",
            vec!["a.ts::run [3] exact", "b.ts::run [3] exact"],
        ),
        (
            "alone",
            "import { run as runA } from './a';\nexport function f() { runA(); }\n",
            vec!["a.ts::run [2] exact"],
        ),
        (
            "with a function of the file called as the original",
            "import { run as runA } from './a';\nfunction run() { return runA(); }\n\
             export function f() { runA(); }\n",
            vec!["a.ts::run [3] exact"],
        ),
        (
            "through a barrel that renames too",
            "import { go as runA, boot as begin } from './index';\n\
             export function f() { runA(); begin(); }\n",
            vec!["a.ts::run [2] exact", "a.ts::start [2] exact"],
        ),
        (
            "renamed by the barrel alone",
            "import { go } from './index';\nexport function f() { go(); }\n",
            vec!["a.ts::run [2] exact"],
        ),
        (
            "of a default export",
            "import { default as begin } from './a';\nexport function f() { begin(); }\n",
            vec!["a.ts::start [2] exact"],
        ),
        (
            "a default import with a name of its own",
            "import begin from './a';\nexport function f() { begin(); }\n",
            vec!["a.ts::start [2] exact"],
        ),
        (
            "hidden by a parameter",
            "import { run as runA } from './a';\nexport function f(runA) { runA(); }\n",
            vec![],
        ),
        (
            "hidden by a function around",
            "import { run as runA } from './a';\n\
             export function f() { function runA() {} runA(); }\n",
            vec!["user.ts::f::runA [2] exact"],
        ),
        (
            "of a class, on its members",
            "import { Store as S } from './a';\nexport function f(s: S) { S.open(); s.get(); }\n",
            vec![
                "a.ts::Store::get [2] inferred",
                "a.ts::Store::open [2] exact",
            ],
        ),
        (
            "from a package",
            "import { start as runA } from 'ext';\nexport function f() { runA(); }\n",
            vec!["a.ts::start [2] inferred"],
        ),
        (
            "called as a global",
            "import { run as fetch } from './a';\nexport function f() { fetch('/x'); }\n",
            vec!["a.ts::run [2] exact"],
        ),
    ] {
        let files: Vec<_> = base.iter().copied().chain([("user.ts", user)]).collect();
        let repo = indexed("aliascalls", &files);
        assert_eq!(calls_of(&repo, "user.ts::f"), calls, "{what}");
    }
}

#[test]
fn a_local_name_is_not_the_import_called_so() {
    let base = [("a.ts", "export function far(): any {}\n")];
    for user in [
        "export function user(far: () => number) { return far(); }",
        "export function user({ far }) { far(); }",
        "export function user({ near: far = 1 }) { far(); }",
        "export const user = far => far();",
        "export function user() { const far = make(); far(); }",
        "export function user() { if (x) { var far = make(); } far(); }",
        "export function user() { for (const { far } of xs) far(); }",
        "export function user() { try {} catch (far) { far(); } }",
        "export function user(far) { return new far(); }",
        "export function user(far) { if (x) { return () => far(); } }",
        "export function user() { load().then(({ far }) => far()); }",
        "export function user() { import('./a').then(ok, (far) => far()); }",
        "export function user() { const far = far.next; far(); }",
    ] {
        let source = format!("import {{ far }} from './a';\n{user}\n");
        let repo = indexed("localname", &[base[0], ("user.ts", &source)]);
        assert_eq!(calls_of(&repo, "user.ts::user"), [""; 0], "{user}");
    }
    let import = "a.ts::far [2] exact";
    for (user, calls) in [
        // Only in its block.
        (
            "export function user() { if (x) { const far = make(); far(); } far(); }",
            import,
        ),
        (
            "export function user() { for (const far of xs) {} far(); }",
            import,
        ),
        (
            "export function user() { xs.map((far) => far()); far(); }",
            import,
        ),
        // The names in a type bind nothing.
        (
            "export function user(on: (far: number) => void) { far(); }",
            import,
        ),
        (
            "export function user() { interface T { on(far: number): void } far(); }",
            import,
        ),
        // The import again, loaded there.
        (
            "export async function user() { const { far } = await import('./a'); far(); }",
            import,
        ),
        (
            "export function user() { const far = require('./a').far; far(); }",
            import,
        ),
        (
            "export function user() { return import('./a').then(({ far }) => far()); }",
            import,
        ),
        (
            "export function user() { import('./a').then(function (m) { const { far } = m; far(); }); }",
            import,
        ),
        (
            "export async function user() { const m = await import('./a'); const far = m.far; far(); }",
            import,
        ),
        (
            "export function user() { function far() {} far(); }",
            "user.ts::user::far [2] exact",
        ),
    ] {
        let source = format!("import {{ far }} from './a';\n{user}\n");
        let repo = indexed("localname", &[base[0], ("user.ts", &source)]);
        assert_eq!(calls_of(&repo, "user.ts::user"), [calls], "{user}");
    }
}

#[test]
fn a_parameter_in_a_type_is_not_the_constant_called_so() {
    let base = ("a.ts", "export const limit = 10;\n");
    for (user, id) in [
        ("function user(on: (limit: number) => void) {}", "user"),
        ("function user(on: new (limit?: number) => T) {}", "user"),
        ("function user(on: [limit: number]) {}", "user"),
        ("function user(on: [...limit: T[]]) {}", "user"),
        ("function user(on: { [limit: string]: T }) {}", "user"),
        (
            "function user() { let on!: (limit: number) => void; }",
            "user",
        ),
        (
            "function user() { interface T { m(limit: number): T } }",
            "user",
        ),
        (
            "function user({ on }: { on: (limit: T) => void }) {}",
            "user",
        ),
        ("type User = (limit: number) => void;", "User"),
        ("interface User { (limit: number): void }", "User"),
        ("interface User { m(limit: number): void }", "User::m"),
        (
            "class User { m(on: (limit: number) => void) {} }",
            "User::m",
        ),
        ("abstract class User { abstract m(limit: T): T }", "User::m"),
    ] {
        for constant in ["import { limit } from './a';", "const limit = 3;"] {
            let source = format!("{constant}\nexport {user}\n");
            let repo = indexed("typeparameter", &[base, ("user.ts", &source)]);
            let id = format!("user.ts::{id}");
            assert_eq!(edges_of(&repo, "references", &id), [""; 0], "{source}");
        }
    }
    // It is where the parameter is out of scope.
    for user in [
        "function user(on: (limit: number) => void) { return limit; }",
        "function user(on: (x: typeof limit) => void) {}",
    ] {
        let source = format!("import {{ limit }} from './a';\nexport {user}\n");
        let repo = indexed("typeparameter", &[base, ("user.ts", &source)]);
        let references = edges_of(&repo, "references", "user.ts::user");
        assert_eq!(references, ["a.ts::limit [2] exact"], "{user}");
    }
}

#[test]
fn the_member_of_a_local_name_is_not_that_of_the_import() {
    let a = (
        "a.ts",
        "export function far() {}\nexport class K { static make() {} run() {} }\n",
    );
    for (user, calls) in [
        ("function user(a: any) { a.far(); }", ""),
        ("function user() { xs.map((a) => a.far()); }", ""),
        ("function user(K: any) { K.make(); }", ""),
        ("function user() { a.far(); }", "a.ts::far [3] exact"),
        ("function user() { K.make(); }", "a.ts::K::make [3] exact"),
        // The name of the file, but the type of the parameter tells.
        (
            "function user(a: K) { a.run(); }",
            "a.ts::K::run [3] inferred",
        ),
        (
            "function user() { const a = require('./a'); a.far(); }",
            "a.ts::far [3] exact",
        ),
        (
            "function user() { return import('./a').then((a) => a.far()); }",
            "a.ts::far [3] exact",
        ),
    ] {
        let source =
            format!("import * as a from './a';\nimport {{ K }} from './a';\nexport {user}\n");
        let repo = indexed("localmember", &[a, ("user.ts", &source)]);
        assert_eq!(calls_of(&repo, "user.ts::user").join(", "), calls, "{user}");
    }
    // The value of what is imported as a type can only be a local one.
    for (import, user, calls) in [
        (
            "import type { K }",
            "function user() { const { K } = lazy.value; K.make(); new K(); }",
            vec!["a.ts::K [2] exact", "a.ts::K::make [2] exact"],
        ),
        (
            "import { type K }",
            "function user() { const K = m.K; new K(); }",
            vec!["a.ts::K [2] exact"],
        ),
        (
            "import type * as a",
            "function user(a: typeof a) { a.far(); }",
            vec!["a.ts::far [2] exact"],
        ),
        (
            "import { K }",
            "function user() { const K = m.K; new K(); }",
            vec![],
        ),
    ] {
        let source = format!("{import} from './a';\nexport {user}\n");
        let repo = indexed("localmember", &[a, ("user.ts", &source)]);
        assert_eq!(calls_of(&repo, "user.ts::user"), calls, "{source}");
    }
}

#[test]
fn a_destructured_method_is_that_of_the_type() {
    let base = [
        (
            "p.ts",
            "export interface Base { onBase(): void }\n\
             export interface Props extends Base { onPick(n: number): void; id: string }\n\
             export type Alias = { onPick(n: number): void };\n",
        ),
        ("index.ts", "export { Props as Shape } from './p';\n"),
        // As in #92: no type, no link.
        ("w.ts", "export class Wheel { onPick() {} onBase() {} }\n"),
    ];
    let pick = "p.ts::Props::onPick [3] inferred";
    let on_base = "p.ts::Base::onBase [3] inferred";
    for (user, calls) in [
        ("function f({ onPick }: Props) { onPick(1); }", vec![pick]),
        (
            "function f({ onPick: pick }: Props) { pick(1); }",
            vec![pick],
        ),
        (
            "function f({ onPick = no }: Props) { onPick?.(1); }",
            vec![pick],
        ),
        (
            "function f({ onPick: pick = no }: Props = {}) { pick(1); }",
            vec![pick],
        ),
        ("const f = ({ onPick }: P) => { onPick(1); }", vec![pick]),
        ("function f({ onPick }: Shape) { onPick(1); }", vec![pick]),
        (
            "function f({ onPick }: Readonly<Props>) { return () => onPick(1); }",
            vec![pick],
        ),
        (
            "function f({ onPick }: Props & { x: 1 }) { onPick(1); }",
            vec![pick],
        ),
        (
            "function f(props: Props) { const { onPick } = props; onPick(1); }",
            vec![pick],
        ),
        (
            "function f() { const { onPick }: Props = make(); onPick(1); }",
            vec![pick],
        ),
        (
            "function f({ onPick }: Alias) { onPick(1); }",
            vec!["p.ts::Alias::onPick [3] inferred"],
        ),
        ("function f({ onBase }: Props) { onBase(); }", vec![on_base]),
        (
            "function f({ onPick }: Props | Alias) { onPick(1); }",
            vec![
                "p.ts::Alias::onPick [3] ambiguous",
                "p.ts::Props::onPick [3] ambiguous",
            ],
        ),
        ("function f({ onPick }) { onPick(1); }", vec![]),
        (
            "function f({ onPick }: any, p: Props) { onPick(1); }",
            vec![],
        ),
        // Another member than the method, or a value of another type.
        ("function f({ id: onPick }: Props) { onPick(1); }", vec![]),
        (
            "function f({ x: { onPick } }: Props) { onPick(1); }",
            vec![],
        ),
        ("function f({ ...onPick }: Props) { onPick(1); }", vec![]),
        (
            "function f({ onPick }: Map<1, Props>) { onPick(1); }",
            vec![],
        ),
        ("function f({ onPick }: Props[]) { onPick(1); }", vec![]),
        // A nearer one with that name.
        (
            "function f({ onPick }: Props) { return (onPick) => onPick(1); }",
            vec![],
        ),
        (
            "function f(props: Props) { return (props) => { const { onPick } = props; onPick(1); } }",
            vec![],
        ),
    ] {
        let source = format!(
            "import type {{ Props, Props as P, Alias }} from './p';\nimport {{ Shape }} from './index';\nexport {user}\n"
        );
        let files: Vec<_> = base.into_iter().chain([("user.ts", &*source)]).collect();
        let repo = indexed("destructured", &files);
        assert_eq!(calls_of(&repo, "user.ts::f"), calls, "{user}");
    }
}

#[test]
fn instanceof_references_the_class() {
    let base = [
        (
            "errors.ts",
            "export class Oops extends Error {}\nexport default class Main {}\n",
        ),
        ("other.ts", "export class Oops {}\n"),
        ("index.ts", "export { Oops as Bad } from './errors';\n"),
    ];
    let oops = vec!["errors.ts::Oops [2] exact"];
    for (import, user, references) in [
        (
            "{ Oops }",
            "(e) { return e instanceof Oops; }",
            oops.clone(),
        ),
        (
            "{ Oops as Bad }",
            "(e) { return !(e instanceof Bad); }",
            oops.clone(),
        ),
        (
            "Main",
            "(e) { return e instanceof Main; }",
            vec!["errors.ts::Main [2] exact"],
        ),
        (
            "* as errors",
            "(e) { return e instanceof errors.Oops; }",
            oops.clone(),
        ),
        (
            "{ x }",
            "(e) { return e instanceof Own; }\nclass Own {}",
            vec!["user.ts::Own [2] exact"],
        ),
        // A local name, another class, a value of the runtime.
        (
            "{ Oops }",
            "(e, Oops) { return e instanceof Oops; }",
            vec![],
        ),
        (
            "* as errors",
            "(e, errors) { return e instanceof errors.Oops; }",
            vec![],
        ),
        ("{ Oops }", "(e) { return e instanceof Date; }", vec![]),
        // The class itself is used there too, as any value.
        ("{ Oops }", "(e) { return e in Oops; }", oops.clone()),
    ] {
        for file in ["user.ts", "user.js"] {
            let source = format!("import {import} from './errors';\nexport function user{user}\n");
            let files: Vec<_> = base.into_iter().chain([(file, &*source)]).collect();
            let repo = indexed("instanceof", &files);
            let expected: Vec<_> = references
                .iter()
                .map(|r| r.replace("user.ts", file))
                .collect();
            let found = edges_of(&repo, "references", &format!("{file}::user"));
            assert_eq!(found, expected, "{file}: {import} {user}");
        }
    }
    let barrel = "import { Bad } from './index';\n\
                  export function user(e: unknown) { return e instanceof Bad; }\n";
    let files: Vec<_> = base.into_iter().chain([("user.ts", barrel)]).collect();
    let repo = indexed("instanceof", &files);
    assert_eq!(edges_of(&repo, "references", "user.ts::user"), oops);
}

#[test]
fn the_classes_of_instanceof_do_not_hide_the_fields_of_the_types_named() {
    let classes = ["Text", "Html", "Data", "Tool"]
        .map(|name| format!("export class {name} {{ value: string; }}\n"))
        .concat();
    let named = "return x ? new types.Html() : new types.Text();";
    for (body, reads) in [
        // Two types without an `instanceof`, four with those.
        (
            format!(
                "if (part instanceof types.Data || part instanceof types.Tool) return 1; \
                 if (part instanceof types.Text) return part.value; {named}"
            ),
            vec![
                "p.ts::Html::value [2] ambiguous",
                "p.ts::Text::value [2] ambiguous",
            ],
        ),
        // The class of an `instanceof` is a candidate while they are few.
        (
            "if (part instanceof types.Data) return part.value;".to_string(),
            vec!["p.ts::Data::value [2] inferred"],
        ),
        (
            format!("if (part instanceof types.Data) return part.value; {named}"),
            vec![
                "p.ts::Data::value [2] ambiguous",
                "p.ts::Html::value [2] ambiguous",
                "p.ts::Text::value [2] ambiguous",
            ],
        ),
    ] {
        let source = format!(
            "import * as types from './p';\nexport function user(part: any, x: any): any {{ {body} }}\n"
        );
        let repo = indexed(
            "instancefields",
            &[("p.ts", &classes), ("user.ts", &source)],
        );
        assert_eq!(edges_of(&repo, "reads", "user.ts::user"), reads, "{body}");
    }
}

#[test]
fn an_export_is_not_inside_the_broken_function_before_it() {
    let user = "import { far, Opts } from './a';\nimport { near } from './a';\n\
                export function user(o: Opts) { near(o.deep); return far(); }\n";
    // Each lacks a brace; the export after it is at line 7.
    for broken in [
        "export function broken() {\n  if (true) {\n    return 2;\n}\n\n\n",
        "export const broken = () => {\n  run(() => {\n    return 2;\n};\n\n\n",
        "function broken() {\n  const o = { a: 1;\n\n\n\n\n",
    ] {
        let source = format!(
            "{broken}/** Far. */ export function far() {{ return 1; }}\n\
             // Not exported here.\nfunction near(n) {{ return n; }}\n\
             export interface Opts {{ deep: number }}\nexport {{ near }};\n"
        );
        let repo = indexed("brokenexport", &[("a.ts", &source), ("user.ts", user)]);
        assert_eq!(
            calls_of(&repo, "user.ts::user"),
            ["a.ts::far [3] exact", "a.ts::near [3] exact"],
            "{broken}"
        );
        let reads = edges_of(&repo, "reads", "user.ts::user");
        assert_eq!(reads, ["a.ts::Opts::deep [3] inferred"], "{broken}");
        let v = symbol_in(&repo, "a.ts::far");
        assert_eq!(v["lines"], "7-7", "{v:#}");
    }
    for (source, id) in [
        // Two of them.
        (
            "export function a() {\n  if (true) {\n}\nexport function b() {\n  if (true) {\n}\n\
             export function far() {}\n",
            "a.ts::far",
        ),
        // Neither the `export`s of a namespace nor another error move anything.
        (
            "export namespace N {\n  function a() {\n  export function far() {}\n}\n",
            "a.ts::N::a::far",
        ),
        (
            "export function a() {\n  function far() {}\n  const = ;\n}\nexport const b = 1;\n",
            "a.ts::a::far",
        ),
    ] {
        let repo = indexed("brokenexport", &[("a.ts", source)]);
        symbol_in(&repo, id);
    }
}

#[test]
fn a_namespace_exported_under_another_name_is_followed() {
    let util = ("util.ts", "export function conf() {}\n");
    // Not the module of the namespace, but with a function called so.
    let other = ("kit.ts", "export function conf() {}\n");
    let lib = ("lib.ts", "export * from './util';\n");
    let util_conf = "util.ts::conf [2] exact";
    for (barrel, import, calls) in [
        (
            "import * as u from './util';\nexport { u as util };\n",
            "{ util }",
            util_conf,
        ),
        (
            "export * as helpers from './util';\n",
            "{ helpers as util }",
            util_conf,
        ),
        (
            "import * as u from './util';\nexport default u;\n",
            "util",
            util_conf,
        ),
        (
            "import * as u from './util';\nexport { u as kit };\n",
            "{ kit as util }",
            util_conf,
        ),
        (
            "import * as util from './util';\nexport { util };\n",
            "{ util }",
            util_conf,
        ),
        // The names of the module are those of another: only its name tells.
        (
            "export * as helpers from './lib';\n",
            "{ helpers as util }",
            util_conf,
        ),
    ] {
        let user =
            format!("import {import} from './index';\nexport function f() {{ util.conf(); }}\n");
        let files = [util, other, lib, ("index.ts", barrel), ("user.ts", &user)];
        let repo = indexed("aliasnamespace", &files);
        assert_eq!(
            calls_of(&repo, "user.ts::f"),
            [calls],
            "{barrel}import {import}"
        );
    }
}

#[test]
fn a_type_imported_under_an_alias_is_followed() {
    let repo = indexed(
        "aliastypes",
        &[
            ("a.ts", "export class Label {}\nexport interface Shape {}\n"),
            ("b.ts", "export class Label {}\nexport class Base {}\n"),
            (
                "user.ts",
                "import { type Label as LabelT, Label as Base, type Shape as Form } from './a';\n\
                 import { Label } from './b';\nexport function page(l: LabelT) {}\n\
                 export class Mine extends Base implements Form {}\n",
            ),
        ],
    );
    let g = exported(&repo.0);
    let id = |e: &Value, k: &str| g["nodes"][e[k].as_u64().unwrap() as usize]["id"].clone();
    let edges = g["edges"].as_array().unwrap().iter();
    let mut found: Vec<String> = edges
        .filter(|e| ["references", "inherits"].contains(&e["kind"].as_str().unwrap()))
        .map(|e| {
            let conf = e["confidence"].as_str().unwrap_or("exact");
            let (from, to) = (id(e, "from"), id(e, "to"));
            let kind = e["kind"].as_str().unwrap();
            format!(
                "{} {kind} {} {conf}",
                from.as_str().unwrap(),
                to.as_str().unwrap()
            )
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            "user.ts::Mine inherits a.ts::Label exact",
            "user.ts::Mine inherits a.ts::Shape exact",
            "user.ts::page references a.ts::Label exact",
        ]
    );
}

#[test]
fn an_alias_is_in_the_answers_about_what_it_stands_for() {
    let repo = indexed(
        "aliasanswers",
        &[
            ("a.ts", "export function run() { return 1; }\n"),
            ("b.ts", "export function run() { return 2; }\n"),
            (
                "p.ts",
                "import { run as runA } from \"./a\";\nimport { run } from \"./b\";\n\
                 export function page() { return runA() + run(); }\n",
            ),
            (
                "api.ts",
                "export type Label = { id: string; uses: number };\n",
            ),
            ("ui.ts", "export function Label() { return 1; }\n"),
            (
                "q.ts",
                "import { type Label as LabelT } from \"./api\";\nimport { Label } from \"./ui\";\n\
                 export function show(l: LabelT) { Label(); return l.uses; }\n",
            ),
        ],
    );
    let (ok, text) = tool_text_in(&repo.0, "impact_analysis", json!({ "id": "a.ts::run" }));
    assert!(ok && text.contains("- page (function)"), "{text}");
    let of = json!({ "of": "api.ts::Label::uses" });
    let (ok, text) = tool_text_in(&repo.0, "find_usages", of);
    assert!(ok && text.contains("q.ts::show"), "{text}");
}

#[test]
fn js_top_level_constants_are_indexed_and_referenced() {
    let repo = TempRepo::new(
        "jsconst",
        &[
            (
                "schema.ts",
                "import { z } from 'zod';\nexport const planSchema = z.object({});\nconst LIMITS = new Set([1]);\n\
                 export const build = () => 1;\nexport function check(x: unknown) {\n  const local = 1;\n  return LIMITS.has(local) && planSchema.parse(x);\n}\n"
                    .into(),
            ),
            (
                "use.ts",
                "import { planSchema } from './schema';\nexport function save(x: unknown) { return planSchema.parse(x); }\n\
                 export const cfg = { planSchema };\n"
                    .into(),
            ),
        ],
    );
    let schema = symbol_in(&repo, "schema.ts::planSchema");
    assert_eq!(schema["kind"], "constant", "{schema:#}");
    assert_eq!(symbol_in(&repo, "schema.ts::LIMITS")["kind"], "constant");
    assert_eq!(
        symbol_in(&repo, "schema.ts::build")["kind"],
        "function",
        "functions win"
    );
    let (ok, text) = tool_text_in(
        &repo.0,
        "search_symbols",
        json!({ "query": "local", "kinds": ["constant"] }),
    );
    assert!(
        ok && !text.contains("schema.ts::check::local"),
        "local consts are not indexed: {text}"
    );

    let check = symbol_in(&repo, "schema.ts::check");
    let refs = check["outgoing"]["references"].to_string();
    assert!(
        refs.contains("schema.ts::planSchema") && refs.contains("schema.ts::LIMITS"),
        "{check:#}"
    );
    let save = symbol_in(&repo, "use.ts::save");
    assert_eq!(
        save["outgoing"]["references"],
        json!(["schema.ts::planSchema"]),
        "imported: exact {save:#}"
    );
    let cfg = symbol_in(&repo, "use.ts::cfg");
    assert_eq!(
        cfg["outgoing"]["references"],
        json!(["schema.ts::planSchema"]),
        "shorthand {cfg:#}"
    );
}

#[test]
fn js_locals_shadow_constants_and_imports_are_not_uses() {
    let repo = TempRepo::new(
        "jsshadow",
        &[
            (
                "a.ts",
                "export const config = { x: 1 };\n\
                 export function param(config: any) { return config.x; }\n\
                 export function destructured({ config }: any, [cfg] = []) { return config; }\n\
                 export const arrow = (config: any) => config;\n\
                 export function local() { const config = 2; try {} catch (config) {} return config; }\n\
                 export function loop(xs: any[]) { for (const config of xs) { config; } }\n\
                 export function real() { return config.x; }\n"
                    .into(),
            ),
            (
                "b.ts",
                "import { config } from './a';\nexport function other(config: any) { return config; }\n\
                 export function uses() { return config; }\n"
                    .into(),
            ),
        ],
    );
    for id in [
        "a.ts::param",
        "a.ts::destructured",
        "a.ts::arrow",
        "a.ts::local",
        "a.ts::loop",
        "b.ts::other",
        "b.ts",
    ] {
        let v = symbol_in(&repo, id);
        assert!(
            v["outgoing"].get("references").is_none(),
            "{id} does not use the constant: {v:#}"
        );
    }
    for id in ["a.ts::real", "b.ts::uses"] {
        let v = symbol_in(&repo, id);
        assert_eq!(
            v["outgoing"]["references"],
            json!(["a.ts::config"]),
            "{id}: {v:#}"
        );
    }
}

#[test]
fn js_module_edge_cases() {
    let repo = TempRepo::new(
        "jsedges",
        &[
            // Workspace package import the resolver cannot map to a file: still linked.
            ("packages/utils/index.ts", "export function helper() {}\n".into()),
            ("packages/app/x.ts", "import { helper } from '@acme/utils';\nexport function run() { helper(); }\n".into()),
            // `<motion.div>` is an intrinsic element, not a call to a `div` method.
            ("ui/anim.ts", "export class Motion { div() {} }\n".into()),
            ("ui/view.tsx", "import { Motion } from './anim';\nexport function View() { return <motion.div />; }\n".into()),
            // A private helper sharing a re-exported name stays private.
            ("lib/other.ts", "export function x() {}\n".into()),
            ("lib/barrel.ts", "function x() {}\nexport { x } from './other';\nexport function y() { x(); }\n".into()),
            ("lib/user.ts", "import { y } from './barrel';\nexport function z() { x(); y(); }\n".into()),
            // Scripts: a dynamic import keeps a file a script; CommonJS exports make a module.
            ("web/globals.js", "function legacyGlobal() {}\nfunction lazy() { return import('./chart.js'); }\n".into()),
            ("web/util.js", "function cjsOnly() {}\nmodule.exports = { cjsOnly };\n".into()),
            ("web/page.js", "legacyGlobal();\ncjsOnly();\n".into()),
            // Members of a namespaced class or an unexported class, through an instance.
            (
                "api/client.ts",
                "export namespace Api { export class Client { fetchAll() {} } }\nclass Hidden { secret() {} }\n\
                 export function make(): any { return new Hidden(); }\n"
                    .into(),
            ),
            ("api/use.ts", "export function go(c: any) { c.fetchAll(); c.secret(); }\n".into()),
        ],
    );
    let run = symbol_in(&repo, "packages/app/x.ts::run");
    assert!(
        run["outgoing"]["calls"]
            .to_string()
            .contains("packages/utils/index.ts::helper"),
        "{run:#}"
    );

    let view = symbol_in(&repo, "ui/view.tsx::View");
    assert!(view["outgoing"].get("calls").is_none(), "{view:#}");

    let z = symbol_in(&repo, "lib/user.ts::z");
    let calls = z["outgoing"]["calls"].to_string();
    assert!(
        calls.contains("lib/barrel.ts::y") && !calls.contains("lib/barrel.ts::x"),
        "{z:#}"
    );

    let page = symbol_in(&repo, "web/page.js");
    let calls = page["outgoing"]["calls"].to_string();
    assert!(calls.contains("web/globals.js::legacyGlobal"), "{page:#}");
    assert!(
        !calls.contains("cjsOnly"),
        "CommonJS needs require: {page:#}"
    );

    let go = symbol_in(&repo, "api/use.ts::go");
    let calls = go["outgoing"]["calls"].to_string();
    assert!(
        calls.contains("api/client.ts::Api::Client::fetchAll"),
        "{go:#}"
    );
    assert!(calls.contains("api/client.ts::Hidden::secret"), "{go:#}");
}

#[test]
fn indexes_from_an_older_analysis_are_rebuilt() {
    let repo = TempRepo::new("analysis", &[("a.py", "def f():\n    pass\n".into())]);
    let out = codenav().arg("index").arg(&repo.0).output().unwrap();
    assert!(out.status.success());
    let path = repo.0.join(".codenav/graph.cnav");
    // Written back as JSON (version 3), the format older codenav versions saved: without a
    // version of the analysis, or with that of 0.2.0.
    let mut g = exported(&repo.0);
    g["version"] = json!(3);
    assert!(g["analysis"].as_u64().unwrap() > 6, "{}", g["analysis"]);
    g.as_object_mut().unwrap().remove("analysis");
    let mut last = g.clone();
    last["analysis"] = json!(6);
    for old in [g, last] {
        // Not looking for changed sources does not keep it either.
        for flags in [&[][..], &["--no-refresh"]] {
            std::fs::write(&path, old.to_string()).unwrap();
            let out = codenav()
                .args(["tool", "graph_overview"])
                .args(flags)
                .arg("--path")
                .arg(&repo.0)
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success() && log.contains("stale"), "{log}");
        }
    }
}

#[test]
fn find_cycles_between_files_and_modules() {
    let repo = TempRepo::new(
        "cycles",
        &[
            (
                "app/a.ts",
                "import { b } from './b';\nexport function a() { b(); }\n".into(),
            ),
            (
                "app/b.ts",
                "import { a } from './a';\nexport function b() { a(); }\n".into(),
            ),
            // A three-file ring across two directories, plus a file outside it.
            (
                "lib/x.ts",
                "import { y } from './y';\nexport function x() { y(); }\n".into(),
            ),
            (
                "lib/y.ts",
                "import { z } from '../core/z';\nexport function y() { z(); }\n".into(),
            ),
            (
                "core/z.ts",
                "import { x } from '../lib/x';\nexport function z() { x(); }\n".into(),
            ),
            (
                "core/leaf.ts",
                "import { z } from './z';\nexport function leaf() { z(); }\n".into(),
            ),
        ],
    );
    let cycles = |args: Value| -> Value {
        let mut args = args;
        args["format"] = json!("json");
        let (ok, text) = tool_text_in(&repo.0, "find_cycles", args);
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };

    let v = cycles(json!({}));
    assert_eq!(v["cyclic_components"], 2, "{v:#}");
    let comps = v["components"].as_array().unwrap();
    assert_eq!(comps[0]["size"], 3, "largest first: {v:#}");
    assert_eq!(
        comps[0]["cycles"],
        json!(["core/z.ts --imports--> lib/x.ts --imports--> lib/y.ts --imports--> core/z.ts"]),
        "{v:#}"
    );
    assert_eq!(
        comps[1]["cycles"],
        json!(["app/a.ts --imports--> app/b.ts --imports--> app/a.ts"]),
        "{v:#}"
    );
    assert!(
        !v.to_string().contains("leaf"),
        "not part of a cycle: {v:#}"
    );

    // Bounded length, limit, other edge kinds, module level.
    let v = cycles(json!({ "max_length": 2 }));
    assert!(
        comps_note(&v).contains("no cycle within max_length 2"),
        "{v:#}"
    );
    let v = cycles(json!({ "limit": 1 }));
    assert_eq!(v["truncated"], true);
    assert_eq!(v["components"].as_array().unwrap().len(), 1);
    let v = cycles(json!({ "edge_kinds": ["calls"] }));
    assert_eq!(
        v["cyclic_components"], 2,
        "calls form the same rings: {v:#}"
    );
    let v = cycles(json!({ "level": "module", "depth": 1 }));
    assert_eq!(
        v["components"][0]["cycles"],
        json!(["core --imports--> lib --imports--> core"]),
        "{v:#}"
    );

    let (ok, text) = tool_text_in(&repo.0, "find_cycles", json!({ "level": "dir" }));
    assert!(!ok && text.contains("file or module"), "{text}");
    for (args, expected) in [
        (json!({ "edge_kinds": ["contains"] }), "contains is not one"),
        (json!({ "max_length": 1 }), "between 2 and 20"),
        (json!({ "limit": 0 }), "at least 1"),
    ] {
        let (ok, text) = tool_text_in(&repo.0, "find_cycles", args);
        assert!(!ok && text.contains(expected), "{text}");
    }
}

fn comps_note(v: &Value) -> String {
    v["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["note"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn fixture_has_no_cycles() {
    let all = json!(["imports", "calls", "inherits", "references"]);
    for level in ["file", "module"] {
        let v = tool(
            "find_cycles",
            json!({ "level": level, "edge_kinds": all, "min_confidence": "ambiguous" }),
        );
        assert_eq!(v["cyclic_components"], 0, "{level}: {v:#}");
    }
}

#[test]
fn overview_reports_the_indexed_commit() {
    let repo = TempRepo::new("vcs", &[("a.py", "def f():\n    pass\n".into())]);
    let overview = |root: &Path| -> Value {
        let (ok, text) = tool_text_in(root, "graph_overview", json!({ "format": "json" }));
        assert!(ok, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()["index"].clone()
    };
    // Not a Git repository: no commit, no error.
    let index = overview(&repo.0);
    assert!(index["built_at_unix"].is_u64(), "{index}");
    assert!(
        index.get("commit").is_none() && index.get("warnings").is_none(),
        "{index}"
    );

    let git = |args: &[&str]| git_in(&repo.0, args);
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.0.join(".gitignore"), ".codenav/\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "one"]);
    let first = git(&["rev-parse", "HEAD"]);
    let index = overview(&repo.0);
    assert_eq!(index["commit"], first, "{index}");
    assert_eq!(index["branch"], "main", "{index}");
    assert_eq!(index["uncommitted_changes"], false, "{index}");
    assert!(index.get("warnings").is_none(), "{index}");

    // A commit that changes no source: the graph is kept and its Git state updated.
    git(&["commit", "-q", "--allow-empty", "-m", "two"]);
    let second = git(&["rev-parse", "HEAD"]);
    let index = overview(&repo.0);
    assert_eq!(index["commit"], second, "{index}");
    assert!(index.get("warnings").is_none(), "{index}");

    // An untracked file that is indexed counts as an uncommitted change; others don't.
    std::fs::write(repo.0.join("notes.txt"), "x").unwrap();
    std::fs::write(repo.0.join("b.py"), "def g():\n    pass\n").unwrap();
    assert_eq!(overview(&repo.0)["uncommitted_changes"], true);
    std::fs::remove_file(repo.0.join("b.py")).unwrap();
    assert_eq!(overview(&repo.0)["uncommitted_changes"], false);
    // So does an edit to a tracked file.
    std::fs::write(repo.0.join("a.py"), "def f():\n    return 1\n").unwrap();
    assert_eq!(overview(&repo.0)["uncommitted_changes"], true);

    // A tracked subfolder indexed on its own belongs to the repository...
    std::fs::create_dir_all(repo.0.join("pkg")).unwrap();
    std::fs::write(repo.0.join("pkg/m.py"), "def m():\n    pass\n").unwrap();
    git(&["add", "pkg"]);
    git(&["commit", "-q", "-m", "pkg"]);
    let pkg = git(&["rev-parse", "HEAD"]);
    assert_eq!(overview(&repo.0.join("pkg"))["commit"], pkg);
    // ...an unversioned one does not inherit its HEAD.
    std::fs::create_dir_all(repo.0.join("scratch")).unwrap();
    std::fs::write(repo.0.join("scratch/s.py"), "def s():\n    pass\n").unwrap();
    let index = overview(&repo.0.join("scratch"));
    assert!(index.get("commit").is_none(), "{index}");
}

#[test]
fn tests_for_finds_direct_and_indirect_tests() {
    let repo = TempRepo::new(
        "testsfor",
        &[
            ("src/a.ts", "export function a() { return 1; }\n".into()),
            ("src/b.ts", "import { a } from './a';\nexport function b() { return a(); }\n".into()),
            (
                "src/a.test.ts",
                "import { a } from './a';\ntest('a', () => { a(); });\n".into(),
            ),
            (
                "src/b.test.ts",
                "import { b } from './b';\ntest('b', () => { b(); });\n".into(),
            ),
            // Named like the target but does not use it: not a test of it.
            ("src/c.test.ts", "export function unrelated() {}\n".into()),
            ("src/c.ts", "export function c() {}\n".into()),
            // Python and Rust conventions.
            ("py/models.py", "def save():\n    pass\n".into()),
            (
                "py/test_models.py",
                "from models import save\n\ndef test_save():\n    save()\n".into(),
            ),
            (
                "rs/lib.rs",
                "pub fn add() -> i32 { 1 }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn adds() { let x = add(); }\n}\n"
                    .into(),
            ),
        ],
    );
    let tests_for = |id: &str| -> Value {
        let (ok, text) = tool_text_in(&repo.0, "tests_for", json!({ "id": id, "format": "json" }));
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };

    let v = tests_for("src/a.ts");
    assert_eq!(v["test_files"], 2, "{v:#}");
    assert_eq!(v["direct"][0]["file"], "src/a.test.ts", "{v:#}");
    assert_eq!(v["indirect"][0]["file"], "src/b.test.ts", "{v:#}");
    assert_eq!(v["indirect"][0]["distance"], 2, "{v:#}");
    let path = v["indirect"][0]["path"].as_str().unwrap();
    assert!(
        path.starts_with("src/b.test.ts") && path.ends_with("src/a.ts"),
        "{path}"
    );
    assert!(!v.to_string().contains("c.test.ts"), "{v:#}");

    // A symbol target, and nothing for code no test reaches.
    let v = tests_for("src/b.ts::b");
    assert_eq!(v["direct"][0]["file"], "src/b.test.ts", "{v:#}");
    assert_eq!(tests_for("src/c.ts")["test_files"], 0);

    let v = tests_for("py/models.py::save");
    assert_eq!(v["direct"][0]["file"], "py/test_models.py", "{v:#}");
    assert_eq!(v["direct"][0]["symbols"], json!(["test_save"]), "{v:#}");

    let v = tests_for("rs/lib.rs::add");
    assert_eq!(v["direct"][0]["symbols"], json!(["tests::adds"]), "{v:#}");
    let v = tests_for("rs/lib.rs");
    assert!(
        v["direct"][0]["path"]
            .as_str()
            .unwrap()
            .contains("inside the target"),
        "{v:#}"
    );
}

#[test]
fn tests_for_review_cases() {
    let repo = TempRepo::new(
        "testsfor2",
        &[
            // Importing a file is not using every symbol in it.
            (
                "src/b.ts",
                "export function b() {}\nexport function b2() {}\n".into(),
            ),
            (
                "src/b2.test.ts",
                "import { b2 } from './b';\ntest('b2', () => { b2(); });\n".into(),
            ),
            // Tests calling a helper in their own file.
            (
                "src/h.test.ts",
                "function makeUser() { return 1; }\ntest('u', () => { makeUser(); });\n".into(),
            ),
            // A test calling through the interface the target implements.
            (
                "src/repo.ts",
                "export interface Repo { fetchAll(): void; }\n".into(),
            ),
            (
                "src/db.ts",
                "import { Repo } from './repo';\nexport class Db implements Repo { fetchAll() {} }\n"
                    .into(),
            ),
            (
                "src/repo.test.ts",
                "import { Repo } from './repo';\nexport function check(r: Repo) { r.fetchAll(); }\n"
                    .into(),
            ),
            // Rust tests in their own file; fixtures are not tests.
            (
                "rs/parser.rs",
                "pub fn parse() {}\n#[cfg(test)]\nmod tests;\n".into(),
            ),
            (
                "rs/parser/tests.rs",
                "use super::*;\n#[test]\nfn parses() { parse(); }\n".into(),
            ),
            (
                "tests/fixtures/app.ts",
                "import { b } from '../../src/b';\nb();\n".into(),
            ),
        ],
    );
    let tests_for = |id: &str| -> Value {
        let (ok, text) = tool_text_in(&repo.0, "tests_for", json!({ "id": id, "format": "json" }));
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };
    let v = tests_for("src/b.ts::b");
    assert_eq!(
        v["test_files"], 0,
        "b2.test.ts only uses b2; fixtures are not tests: {v:#}"
    );
    assert_eq!(
        tests_for("src/b.ts")["test_files"],
        1,
        "the file is imported"
    );

    let v = tests_for("src/h.test.ts::makeUser");
    assert_eq!(v["direct"][0]["file"], "src/h.test.ts", "{v:#}");

    let v = tests_for("src/db.ts::Db::fetchAll");
    assert_eq!(
        v["direct"][0]["file"], "src/repo.test.ts",
        "through Repo::fetchAll: {v:#}"
    );

    let v = tests_for("rs/parser.rs::parse");
    assert_eq!(v["direct"][0]["file"], "rs/parser/tests.rs", "{v:#}");
}

#[test]
fn an_empty_tests_for_says_what_it_does_not_cover() {
    let repo = TempRepo::new(
        "testsfor-empty",
        &[
            // Two `reload`s: the call of `use_it`, which has a test, may be to either.
            ("lib/a.py", "def reload():\n    pass\n".into()),
            ("lib/b.py", "def reload():\n    pass\n".into()),
            ("app/use.py", "def use_it():\n    reload()\n".into()),
            (
                "app/test_use.py",
                "from use import use_it\n\ndef test_use():\n    use_it()\n".into(),
            ),
            ("lib/alone.py", "def alone():\n    pass\n".into()),
        ],
    );
    let tests_for = |args: Value| json_in(&repo, "tests_for", args);
    let meaning = "no test uses this code, directly or through other code, within depth 4; \
                   tests that launch the program or read files as text are not seen";
    let paths = format!(
        "tests are recognised by path: {}",
        codenav::tests_for::CONVENTIONS
    );

    let v = tests_for(json!({ "id": "lib/alone.py::alone" }));
    assert_eq!(v["test_files"], 0, "{v:#}");
    assert_eq!(v["direct"], json!([]), "{v:#}");
    assert_eq!(v["note"], format!("{meaning}; {paths}"));

    // The dependents left out are counted, and the suggestion finds them.
    let v = tests_for(json!({ "id": "lib/a.py::reload" }));
    assert_eq!(v["test_files"], 0, "{v:#}");
    assert_eq!(
        v["note"],
        format!(
            "{meaning}; 2 dependents left out, reached only through relations below \
             min_confidence=inferred: min_confidence=ambiguous follows them; {paths}"
        )
    );
    let v = tests_for(json!({ "id": "lib/a.py::reload", "min_confidence": "ambiguous" }));
    assert_eq!(v["test_files"], 1, "{v:#}");
    assert!(v.get("note").is_none(), "{v:#}");
    let v = tests_for(json!({ "id": "app/use.py::use_it" }));
    assert_eq!(v["test_files"], 1, "{v:#}");
    assert!(v.get("note").is_none(), "{v:#}");

    // In text it comes before the empty lists.
    let (_, text) = tool_text_in(&repo.0, "tests_for", json!({ "id": "lib/alone.py" }));
    assert!(
        text.contains(&format!("\nnote: {meaning}; {paths}\ndirect: []")),
        "{text}"
    );
}

/// A module tested directly by 12 files of `src/units` and, through `src/plan/plan.ts`,
/// by 50 of `src/plan`: more test files than the default limit of `tests_for`.
fn shared_module_repo(name: &str) -> TempRepo {
    let mut files = vec![
        (
            "src/units/units.ts".to_string(),
            "export function toKilos(x: number) { return x; }\n".to_string(),
        ),
        (
            "src/plan/plan.ts".to_string(),
            "import { toKilos } from \"../units/units\";\n\
             export function load(x: number) { return toKilos(x); }\n"
                .to_string(),
        ),
    ];
    for i in 0..12 {
        files.push((
            format!("src/units/u{i:02}.test.ts"),
            format!(
                "import {{ toKilos }} from \"./units\";\n\
                 export function checksUnits{i}() {{ return toKilos({i}); }}\n"
            ),
        ));
    }
    for i in 0..50 {
        files.push((
            format!("src/plan/p{i:02}.test.ts"),
            format!(
                "import {{ load }} from \"./plan\";\n\
                 export function checksPlan{i}() {{ return load({i}); }}\n"
            ),
        ));
    }
    let refs: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    TempRepo::new(name, &refs)
}

/// `prefix00.test.ts, prefix01.test.ts, …`: `n` test files as listed per directory.
fn test_names(prefix: &str, n: usize) -> String {
    let names: Vec<String> = (0..n).map(|i| format!("{prefix}{i:02}.test.ts")).collect();
    names.join(", ")
}

#[test]
fn the_limit_leaves_every_test_file_in_the_answer() {
    let repo = shared_module_repo("limit-tests");
    let all_tests = json!({
        "direct": { "src/units": test_names("u", 12) },
        "indirect": { "src/plan": test_names("p", 50) },
    });

    // The default limit details 50 of the 62 test files, and names them all.
    let id = "src/units/units.ts";
    let v = json_in(&repo, "tests_for", json!({ "id": id }));
    assert_eq!(v["test_files"], 62, "{v:#}");
    assert_eq!(v["truncated"], true, "{v:#}");
    assert_eq!(
        v["beyond_limit"],
        "12 of 62 test files only named, without symbols and path; limit=62 details all"
    );
    assert_eq!(v["tests_by_directory"], all_tests, "{v:#}");
    assert_eq!(v["direct"].as_array().unwrap().len(), 12);
    assert_eq!(v["indirect"].as_array().unwrap().len(), 38);
    // The limit it suggests details everything, and nothing new is said.
    let v = json_in(&repo, "tests_for", json!({ "id": id, "limit": 62 }));
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["target", "test_files", "truncated", "direct", "indirect"]
    );
    // In text too.
    let (_, text) = tool_text_in(&repo.0, "tests_for", json!({ "id": id, "limit": 3 }));
    assert!(
        text.contains("beyond_limit: 59 of 62 test files")
            && text.contains(&format!("src/plan: {}", test_names("p", 50))),
        "{text}"
    );

    // impact_analysis: the limit cuts the dependents, not the test files.
    let whole = json_in(&repo, "impact_analysis", json!({ "id": id }));
    assert!(
        whole.get("beyond_limit").is_none() && whole.get("tests_by_directory").is_none(),
        "{whole:#}"
    );
    let v = json_in(&repo, "impact_analysis", json!({ "id": id, "limit": 5 }));
    assert_eq!(v["affected_symbols"], whole["affected_symbols"], "{v:#}");
    assert_eq!(v["truncated"], true, "{v:#}");
    let listed = v["by_file"].as_object().unwrap();
    assert_eq!(listed.len(), v["affected_files"], "{v:#}");
    let dependents: usize = whole["by_file"]
        .as_object()
        .unwrap()
        .values()
        .map(|hits| hits.as_array().unwrap().len())
        .sum();
    assert_eq!(
        v["beyond_limit"],
        format!(
            "{} of {dependents} dependents not listed ({} more files); limit={dependents} lists all",
            dependents - 5,
            63 - listed.len()
        )
    );
    assert_eq!(v["tests_by_directory"], all_tests, "{v:#}");
    let v = json_in(
        &repo,
        "impact_analysis",
        json!({ "id": id, "limit": dependents }),
    );
    assert_eq!(v, whole);
    // In text, whole or summary first.
    for budget in [2000, 20_000] {
        let (_, text) = tool_text_in(
            &repo.0,
            "impact_analysis",
            json!({ "id": id, "limit": 5, "token_budget": budget }),
        );
        assert!(
            text.contains("beyond_limit: ") && text.matches(".test.ts").count() >= 62,
            "{text}"
        );
    }
}

/// The budget a cut answer suggests to see everything.
fn suggested_budget(text: &str) -> usize {
    let notice = text.lines().next().unwrap();
    assert!(notice.starts_with("[!] TRUNCATED"), "{notice}");
    let after = notice.split("token_budget=").nth(1).unwrap();
    after.split_whitespace().next().unwrap().parse().unwrap()
}

#[test]
fn tests_for_too_long_for_the_budget_names_every_test_first() {
    let repo = shared_module_repo("tests-summary");
    let run = |budget: usize| {
        let (ok, text) = tool_text_in(
            &repo.0,
            "tests_for",
            json!({ "id": "src/units/units.ts", "limit": 62, "token_budget": budget }),
        );
        assert!(ok, "{text}");
        text.trim_end().to_string()
    };
    let full = run(100_000);
    assert!(!full.contains("tests_by_directory"), "{full}");

    // Cut: every test file, direct first, then the detail that fits.
    let cut = run(2000);
    let names = format!(
        "\ntests_by_directory:\n  direct: {{src/units: {}}}\n  indirect:\n    src/plan: {}\ndirect:\n",
        test_names("u", 12),
        test_names("p", 50)
    );
    assert!(cut.contains(&names), "{cut}");
    assert!(cut.contains("test_files: 62"), "{cut}");
    assert!(
        cut.lines().next().unwrap().contains("; cut: indirect ("),
        "{cut}"
    );
    assert!(cut.len() <= 2000 * 3, "{}", cut.len());

    // The budget it suggests shows the whole answer, without the summary.
    let suggested = suggested_budget(&cut);
    assert_eq!(suggested, full.len().div_ceil(3));
    assert_eq!(run(suggested), full);
    // Around the threshold, 25% over the budget: whole just above, cut just below.
    let threshold = (full.len() * 4).div_ceil(5 * 3);
    assert_eq!(run(threshold + 1), full);
    let below = run(threshold - 1);
    assert!(below.contains(&names), "{below}");
    assert_eq!(suggested_budget(&below), suggested);

    // The smallest budget names the tests that fit, direct first.
    let small = run(200);
    assert!(small.len() <= 200 * 3, "{small}");
    assert!(small.contains("u00.test.ts, u01.test.ts"), "{small}");
}

#[test]
fn all_the_tests_of_an_impact_leave_its_direct_dependents_in() {
    // A module used directly by 54 files in 6 directories, each tested by 3 files there:
    // the default limit leaves out most of the tests.
    let mut files = vec![(
        "src/lib/core.ts".to_string(),
        "export function core(x: number) { return x; }\n".to_string(),
    )];
    for i in 0..54 {
        let dir = format!("src/app/area{}", i % 6);
        files.push((
            format!("{dir}/use{i:02}.ts"),
            format!(
                "import {{ core }} from \"../../lib/core\";\n\
                 export function use{i:02}() {{ return core({i}); }}\n"
            ),
        ));
        for t in ["a", "b", "c"] {
            files.push((
                format!("{dir}/use{i:02}{t}.test.ts"),
                format!(
                    "import {{ use{i:02} }} from \"./use{i:02}\";\n\
                     export function checks{i:02}{t}() {{ return use{i:02}(); }}\n"
                ),
            ));
        }
    }
    let refs: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    let repo = TempRepo::new("impact-direct-and-tests", &refs);
    let impact = |limit: usize, budget: usize| -> String {
        let args = json!({ "id": "src/lib/core.ts", "limit": limit, "token_budget": budget });
        let (ok, text) = tool_text_in(&repo.0, "impact_analysis", args);
        assert!(ok, "{text}");
        text
    };
    let directs = |text: &str| {
        let named = |i: &usize| text.contains(&format!("use{i:02}.ts"));
        (0..54).filter(named).count()
    };
    let all_tests = |text: &str| {
        let named = |i: usize, t: &str| text.contains(&format!("use{i:02}{t}.test.ts"));
        (0..54).all(|i| ["a", "b", "c"].iter().all(|t| named(i, t)))
    };

    // The default budget has room for both.
    let text = impact(200, 2000);
    assert_eq!(directs(&text), 54, "{text}");
    assert!(all_tests(&text), "{text}");

    // With less, the tests give way: more room never names fewer direct dependents, and
    // where the answer without the tests fits whole, it is given instead of a cut one (at
    // the lower limit, which leaves few indirect dependents in).
    let (mut instead, mut partial) = (0, 0);
    for limit in [110, 200] {
        let mut most = 0;
        for budget in (200..3000).step_by(20) {
            let text = impact(limit, budget);
            let direct = directs(&text);
            assert!(direct >= most, "{budget}: {direct} < {most}\n{text}");
            most = direct;
            let cut = text.starts_with("[!] TRUNCATED");
            assert!(!cut || text.len() <= budget * 3, "{budget}: {}", text.len());
            let tests = text.contains("tests_by_directory:\n");
            if !cut && !tests {
                assert_eq!(direct, 54, "{text}");
                instead += 1;
            }
            partial += usize::from(cut && tests && !all_tests(&text));
        }
        assert_eq!(most, 54);
    }
    assert!(instead > 0 && partial > 0, "{instead} {partial}");
}

#[test]
fn the_tests_of_an_impact_come_first_only_when_they_take_less_room() {
    let core = (
        "src/lib/core.ts".to_string(),
        "export function core(x: number) { return x; }\n".to_string(),
    );
    let user = |path: String, import: &str, called: &str, name: String| {
        let code = format!(
            "import {{ {called} }} from \"{import}\";\n\
             export function {name}() {{ return {called}(1); }}\n"
        );
        (path, code)
    };
    let impact = |name: &str, files: &[(String, String)]| -> String {
        let refs: Vec<(&str, String)> =
            files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
        let repo = TempRepo::new(name, &refs);
        let args = json!({ "id": "src/lib/core.ts::core", "token_budget": 2000 });
        let (ok, text) = tool_text_in(&repo.0, "impact_analysis", args);
        assert!(ok, "{text}");
        text
    };

    // 100 files use the module and 200 tests use them, most beyond the limit: naming them
    // takes more than the few within it, so they come after the direct dependents.
    let mut files = vec![core.clone()];
    for i in 0..100 {
        let used = format!("use{i:02}");
        let path = format!("src/app/{used}.ts");
        files.push(user(path, "../lib/core", "core", used.clone()));
        for t in ["a", "b"] {
            let path = format!("src/app/{used}{t}.test.ts");
            let name = format!("checks{i:02}{t}");
            files.push(user(path, &format!("./{used}"), &used, name));
        }
    }
    let text = impact("impact-tests-after", &files);
    for i in 0..100 {
        assert!(text.contains(&format!("use{i:02}.ts")), "use{i:02}: {text}");
    }

    // 250 tests use the module directly, in 5 directories: all of them by directory take
    // less than the paths of those within the limit.
    let mut files = vec![core];
    for i in 0..30 {
        let path = format!("src/app/feature{i:02}/use{i:02}.ts");
        files.push(user(path, "../../lib/core", "core", format!("use{i:02}")));
    }
    for i in 0..250 {
        let path = format!("src/features/area{}/components/w{i:03}.test.ts", i % 5);
        files.push(user(
            path,
            "../../../lib/core",
            "core",
            format!("checks{i:03}"),
        ));
    }
    let text = impact("impact-tests-first", &files);
    let at = |field: &str| text.find(&format!("\n{field}:"));
    let tests = at("tests_by_directory").unwrap_or_else(|| panic!("{text}"));
    assert!(
        at("direct_dependents").is_some_and(|directs| tests < directs),
        "{text}"
    );
}

#[test]
fn impact_names_the_tests_inside_source_files_beyond_the_limit() {
    let repo = TempRepo::new(
        "limit-inline-tests",
        &[(
            "src/parser.rs",
            "pub fn parse() -> i32 { 1 }\n\npub fn run() -> i32 { parse() }\n\n\
             #[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    \
             fn parses() { let x = parse(); }\n}\n"
                .into(),
        )],
    );
    let v = json_in(
        &repo,
        "impact_analysis",
        json!({ "id": "src/parser.rs::parse", "limit": 1 }),
    );
    assert_eq!(
        v["tests_by_directory"]["direct"],
        json!({ "src": "parser.rs" }),
        "{v:#}"
    );
}

#[test]
fn insights_are_deterministic_on_the_fixture() {
    let a = tool("insights", json!({}));
    let b = tool("insights", json!({}));
    assert_eq!(a, b);
    for section in ["surprising_connections", "bridges", "suggested_questions"] {
        assert!(a[section].is_array(), "{section}: {a:#}");
    }
    // The Swift call to `load` is guessed between Repository and ItemStore.
    let questions = a["suggested_questions"].to_string();
    assert!(questions.contains("ViewModel::refresh"), "{a:#}");
}

#[test]
fn insights_find_lone_links_and_bridges() {
    // Two tight clusters (a*, b*) joined only through `bridge`.
    let mut files: Vec<(String, String)> = Vec::new();
    for c in ["a", "b"] {
        let mut src = String::new();
        for i in 0..6 {
            src.push_str(&format!("def {c}{i}():\n"));
            for j in 0..6 {
                if j != i {
                    src.push_str(&format!("    {c}{j}()\n"));
                }
            }
        }
        files.push((format!("{c}/{c}.py"), src));
    }
    files.push((
        "hub/bridge.py".into(),
        "from a.a import a0\nfrom b.b import b0\n\ndef bridge():\n    a0()\n    b0()\n".into(),
    ));
    let files: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    let repo = TempRepo::new("insights", &files);
    let (ok, text) = tool_text_in(&repo.0, "insights", json!({ "format": "json" }));
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();

    assert_eq!(v["bridges"][0]["id"], "hub/bridge.py::bridge", "{v:#}");
    assert_eq!(
        v["bridges"][0]["connects"].as_array().unwrap().len(),
        2,
        "{v:#}"
    );
    let surprises = v["surprising_connections"].as_array().unwrap();
    assert_eq!(
        surprises.len(),
        2,
        "only the two links out of the hub: {v:#}"
    );
    for s in surprises {
        assert!(
            s["why"]
                .as_str()
                .unwrap()
                .contains("the only link between them"),
            "{v:#}"
        );
    }
    let questions = v["suggested_questions"].to_string();
    assert!(
        questions.contains("Why does hub/bridge.py::bridge connect"),
        "{v:#}"
    );
}

#[test]
fn call_sites_record_every_line() {
    let repo = TempRepo::new(
        "callsites",
        &[(
            "m.py",
            "def g():\n    pass\n\ndef f():\n    g()\n    x = 1\n    g()\n\ndef h():\n    g(); g()\n".into(),
        )],
    );
    let f = symbol_in(&repo, "m.py::f");
    assert_eq!(
        f["outgoing"]["calls"],
        json!([{ "id": "m.py::g", "count": 2, "call_sites": [5, 7] }]),
        "{f:#}"
    );
    // Two calls on one line: counted twice, one site.
    let h = symbol_in(&repo, "m.py::h");
    assert_eq!(
        h["outgoing"]["calls"],
        json!([{ "id": "m.py::g", "count": 2, "call_sites": [10] }]),
        "{h:#}"
    );
    // The callee sees where it is called from.
    let g = symbol_in(&repo, "m.py::g");
    assert!(
        g["incoming"]["called_by"]
            .to_string()
            .contains("\"call_sites\":[5,7]"),
        "{g:#}"
    );

    let (ok, text) = tool_text_in(
        &repo.0,
        "get_neighbors",
        json!({ "id": "m.py::f", "direction": "out", "format": "json" }),
    );
    assert!(ok && text.contains("\"call_sites\":[5,7]"), "{text}");
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "", "seeds": ["m.py::f"] }),
    );
    assert!(ok && text.contains("calls → m.py::g (×2) L5,7"), "{text}");
}

#[test]
fn call_sites_are_capped_and_stay_in_their_file() {
    let mut many = String::from("def g():\n    pass\n\ndef f():\n");
    for _ in 0..15 {
        many.push_str("    g()\n");
    }
    let repo = TempRepo::new(
        "callsites2",
        &[
            ("m.py", many),
            ("Sources/A.swift", "class Foo {}\n".into()),
            (
                "Sources/B.swift",
                "protocol P {}\nextension Foo: P {}\n".into(),
            ),
        ],
    );
    let f = symbol_in(&repo, "m.py::f");
    let call = &f["outgoing"]["calls"][0];
    assert_eq!(call["count"], 15, "{f:#}");
    assert_eq!(call["call_sites"].as_array().unwrap().len(), 10, "{f:#}");
    assert_eq!(call["more_sites"], 5, "{f:#}");
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "", "seeds": ["m.py::f"] }),
    );
    assert!(
        ok && text.contains("L5,6,7,8,9,10,11,12,13,14,…(+5)"),
        "{text}"
    );

    // The conformance is declared in B.swift but belongs to Foo (A.swift): no line of
    // B.swift is reported as a line of A.swift.
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_neighbors",
        json!({ "id": "Sources/A.swift::Foo", "direction": "out", "edge_kinds": ["inherits"], "format": "json" }),
    );
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["edges"][0]["to"], "Sources/B.swift::P", "{v:#}");
    assert!(v["edges"][0].get("lines").is_none(), "{v:#}");

    // Incoming edges in explore name the file their lines belong to.
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "", "seeds": ["m.py::g"] }),
    );
    assert!(
        ok && text.contains("called_by ← m.py::f (×15) L5,") && text.contains(" in m.py"),
        "{text}"
    );
}

#[test]
fn search_says_how_results_match() {
    let repo = TempRepo::new(
        "searchmatch",
        &[(
            "m.py",
            "def validate(x):\n    \"\"\"Checks x against planContentSchema.\"\"\"\n    pass\n\n\
             def plan():\n    pass\n\ndef planner():\n    pass\n"
                .into(),
        )],
    );
    let search = |q: &str| -> Value {
        let (ok, text) = tool_text_in(
            &repo.0,
            "search_symbols",
            json!({ "query": q, "format": "json" }),
        );
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };
    // Absent name, mentioned in a doc only.
    let v = search("planContentSchema");
    assert_eq!(
        v["note"], "no symbol named \"planContentSchema\"; showing doc/text matches",
        "{v:#}"
    );
    assert_eq!(v["results"][0]["id"], "m.py::validate");
    assert_eq!(v["results"][0]["match"], "doc");

    let v = search("plan");
    assert!(v.get("note").is_none(), "{v:#}");
    assert_eq!(v["results"][0]["match"], "exact");
    assert_eq!(v["results"][1]["match"], "prefix");

    let v = search("plann");
    assert_eq!(
        v["note"], "no symbol named \"plann\"; showing partial name matches",
        "{v:#}"
    );
    let v = search("lann");
    assert_eq!(v["results"][0]["match"], "fragment", "{v:#}");

    // Qualified ids and paths are exact when they name a node.
    let v = search("m.py::plan");
    assert!(v.get("note").is_none(), "{v:#}");
    assert_eq!(v["results"][0]["id"], "m.py::plan");
    assert_eq!(v["results"][0]["match"], "exact");
    assert_eq!(search("m.py")["results"][0]["match"], "exact");
    // A match only through the file path is labelled as such.
    let v = search("m");
    assert!(
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["match"] == "id"),
        "{v:#}"
    );
    // The symbol exists, but the filters leave it out.
    let (ok, text) = tool_text_in(
        &repo.0,
        "search_symbols",
        json!({ "query": "plan", "kinds": ["class"], "format": "json" }),
    );
    assert!(
        ok && text.contains("matches the kinds/path filters"),
        "{text}"
    );
    let v = search("nothing_like_this");
    assert!(v["note"].as_str().unwrap().ends_with("no matches"), "{v:#}");
    // Several words are not a name: no note.
    assert!(search("m.py plan").get("note").is_none());
}

/// Copies a directory tree (without `.codenav`).
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == ".codenav" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            copy_tree(&path, &to.join(&name));
        } else {
            std::fs::copy(&path, to.join(&name)).unwrap();
        }
    }
}

/// Runs git in `root` with a throwaway identity and returns its trimmed stdout.
fn git_in(root: &Path, args: &[&str]) -> String {
    let out = test_git::run(root, args).unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn tests_run_from_a_hook_leave_its_repository_alone() {
    let repo = TempRepo::new("hook", &[("a.py", "x = 1\n".into())]);
    test_git::check_from_a_hook(&repo.0, "overview_reports_the_indexed_commit");
}

/// A TypeScript file with the function `name`, returning `value`.
fn ts_function(name: &str, value: u32) -> String {
    format!("export function {name}() {{\n  return {value};\n}}\n")
}

/// A repository with these files committed.
fn committed(name: &str, files: &[(&str, String)]) -> TempRepo {
    let repo = TempRepo::new(name, files);
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "one"],
    ] {
        git_in(&repo.0, args);
    }
    repo
}

#[test]
fn diff_impact_ignores_the_repository_of_the_environment() {
    let first = committed("env-first", &[("a.ts", ts_function("f_g1", 1))]);
    let second = committed("env-second", &[("a.ts", ts_function("f_g2", 1))]);
    std::fs::write(first.0.join("a.ts"), ts_function("f_g1", 2)).unwrap();
    git_in(&first.0, &["add", "a.ts"]);

    let git_dir = second.0.join(".git");
    let index = git_dir.join("index");
    let objects = git_dir.join("objects");
    let refs = PathBuf::from(format!("files://{}", git_dir.display()));
    let environments = [
        vec![],
        vec![("GIT_DIR", &git_dir)],
        vec![("GIT_INDEX_FILE", &index)],
        vec![
            ("GIT_DIR", &git_dir),
            ("GIT_WORK_TREE", &second.0),
            ("GIT_COMMON_DIR", &git_dir),
            ("GIT_INDEX_FILE", &index),
            ("GIT_OBJECT_DIRECTORY", &objects),
            ("GIT_REFERENCE_BACKEND", &refs),
        ],
    ];
    for args in ["{}", r#"{"staged":true}"#, r#"{"base":"HEAD"}"#] {
        // From the repository of the variables, as in a hook, and from the other.
        let answers = [&first.0, &second.0].map(|dir| {
            environments.clone().map(|env| {
                let out = codenav()
                    .current_dir(dir)
                    .envs(env)
                    .args(["tool", "diff_impact", args, "--path"])
                    .arg(&first.0)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8_lossy(&out.stdout).into_owned()
            })
        });
        let expected = &answers[0][0];
        assert_eq!(expected.contains("f_g1"), !args.contains("base"));
        for answer in answers.iter().flatten() {
            assert_eq!(answer, expected, "{args}");
        }
    }
}

#[test]
fn overview_ignores_the_repository_of_the_environment() {
    let files = ["a.ts", "pkg/b.ts"].map(|file| (file, ts_function("f", 1)));
    let first = committed("state-first", &files);
    let second = committed("state-second", &[("a.ts", ts_function("g", 1))]);
    std::fs::write(first.0.join(".git/info/exclude"), ".codenav/\nout/\n").unwrap();
    // A branch that only git can follow, not the files of `.git`.
    let head = git_in(&first.0, &["rev-parse", "HEAD"]);
    git_in(
        &first.0,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    git_in(&first.0, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
    std::fs::create_dir(first.0.join("out")).unwrap();
    std::fs::write(first.0.join("out/c.ts"), ts_function("h", 1)).unwrap();

    let git_dir = second.0.join(".git");
    let index = |root: &Path, work_tree: Option<&Path>| -> Value {
        let _ = std::fs::remove_dir_all(root.join(".codenav"));
        let mut overview = codenav();
        overview
            .env("GIT_DIR", &git_dir)
            .env("GIT_INDEX_FILE", git_dir.join("index"));
        if let Some(work_tree) = work_tree {
            overview.env("GIT_WORK_TREE", work_tree);
        }
        overview.args(["tool", "graph_overview", r#"{"format":"json"}"#, "--path"]);
        let out = overview.arg(root).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["index"].clone()
    };
    for root in [first.0.clone(), first.0.join("pkg")] {
        for work_tree in [None, Some(root.as_path())] {
            let index = index(&root, work_tree);
            assert_eq!(index["commit"], head, "{root:?} {work_tree:?}: {index}");
            assert_eq!(index["uncommitted_changes"], false, "{root:?}: {index}");
        }
    }
    // Not tracked by the repository around it: it has no commit.
    let out = first.0.join("out");
    let index = index(&out, Some(&out));
    assert!(index.get("commit").is_none(), "{index}");
}

#[test]
fn diff_impact_uses_a_temporary_index_kept_outside() {
    let repo = committed("env-index", &[("a.ts", ts_function("f", 1))]);
    let index = TempRepo::new("env-index-file", &[("empty", String::new())]);
    let index = index.0.join("index");
    std::fs::copy(repo.0.join(".git/index"), &index).unwrap();
    let staged = |file: &str| {
        let content = ts_function("f", 2);
        std::fs::write(repo.0.join(file), content).unwrap();
        git_in(&repo.0, &["add", file]);
        let out = codenav()
            .current_dir(&repo.0)
            .env("GIT_INDEX_FILE", &index)
            .args(["tool", "diff_impact", r#"{"staged":true}"#])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // Staged in the index of the repository, not in the one given.
    assert!(staged("a.ts").contains("changed_files: 0"));
    std::fs::copy(repo.0.join(".git/index"), &index).unwrap();
    assert!(staged("b.ts").contains("changed_files: 1"));
}

#[test]
fn diff_impact_finds_a_repository_kept_elsewhere() {
    let repo = committed("work-tree", &[("a.ts", ts_function("f", 1))]);
    let store = TempRepo::new("git-dir", &[("empty", String::new())]);
    let git_dir = store.0.join("git");
    std::fs::rename(repo.0.join(".git"), &git_dir).unwrap();
    std::fs::write(repo.0.join("a.ts"), ts_function("f", 2)).unwrap();
    let mut diff = codenav();
    diff.args(["tool", "diff_impact", "{}", "--path"])
        .arg(&repo.0);
    assert!(!diff.output().unwrap().status.success());
    // `git --git-dir=… --work-tree=…` around the command.
    diff.env("GIT_DIR", &git_dir).env("GIT_WORK_TREE", &repo.0);
    let check = |out: Output| {
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("f (function) L1-3"), "{out:?}");
    };
    check(diff.output().unwrap());

    // Without a work tree the files tell which it is, from wherever.
    diff.env_remove("GIT_WORK_TREE");
    for dir in [&repo.0, repo.0.parent().unwrap(), &store.0] {
        check(diff.current_dir(dir).output().unwrap());
    }
    // Not when most are missing.
    std::fs::rename(repo.0.join("a.ts"), repo.0.join("b.ts")).unwrap();
    let out = diff.output().unwrap();
    std::fs::rename(repo.0.join("b.ts"), repo.0.join("a.ts")).unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        error.contains("not a git repository") && error.contains("set GIT_WORK_TREE"),
        "{error}"
    );
    assert!(!error.contains("--no-index"), "{error}");
    // Unless the repository has one.
    let work_tree = repo.0.to_str().unwrap();
    let git_dir = git_dir.to_str().unwrap();
    let config = ["config", "core.worktree", work_tree];
    git_in(&store.0, &[&["--git-dir", git_dir][..], &config].concat());
    check(diff.output().unwrap());
}

/// Runs git on the work tree `site` of the Git directory `git_dir`, kept elsewhere.
fn git_apart(git_dir: &Path, site: &Path, args: &[&str]) -> String {
    let git_dir = format!("--git-dir={}", git_dir.display());
    let work_tree = format!("--work-tree={}", site.display());
    git_in(site, &[&[git_dir.as_str(), &work_tree], args].concat())
}

/// Makes `site` the work tree of a new repository in `git_dir`, with a change staged in
/// `s.ts`.
fn commit_apart(git_dir: &Path, site: &Path) {
    std::fs::create_dir_all(site.join("sub")).unwrap();
    for (file, name) in [("s.ts", "s"), ("z.ts", "z"), ("sub/u.ts", "u")] {
        std::fs::write(site.join(file), ts_function(name, 1)).unwrap();
    }
    let git = |args: &[&str]| git_apart(git_dir, site, args);
    git(&["init", "-q"]);
    // Set by `init` when it is given a work tree.
    git(&["config", "--unset", "core.worktree"]);
    git(&["add", "s.ts", "z.ts", "sub"]);
    git(&["commit", "-q", "-m", "one"]);
    std::fs::write(site.join("s.ts"), ts_function("s", 2)).unwrap();
    git(&["add", "s.ts"]);
}

/// The staged changes of `root`, asked from the directory `from` with these variables.
fn staged_apart(from: &Path, root: &Path, git_dir: &Path, work_tree: Option<&Path>) -> String {
    let mut diff = codenav();
    diff.current_dir(from).env("GIT_DIR", git_dir);
    if let Some(work_tree) = work_tree {
        diff.env("GIT_WORK_TREE", work_tree);
    }
    diff.args(["tool", "diff_impact", r#"{"staged":true}"#, "--path"]);
    let out = diff.arg(root).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text + &String::from_utf8_lossy(&out.stderr)
}

/// The change `commit_apart` stages.
const SITE_CHANGE: &str = "s (function) L1-3";

/// `site` in the work tree of another repository, `home`, and on its own.
#[test]
fn diff_impact_finds_the_work_tree_from_wherever_a_hook_is() {
    let home = committed("apart-home", &[("h.ts", ts_function("h", 1))]);
    let alone = TempRepo::new("alone", &[("empty", String::new())]);
    let here = Some(Path::new("."));
    for parent in [&home.0, &alone.0] {
        let store = TempRepo::new("apart-store", &[("empty", String::new())]);
        let git_dir = store.0.join("git");
        let (site, sub) = (parent.join("site"), parent.join("site/sub"));
        commit_apart(&git_dir, &site);
        let disk = site.ancestors().last().unwrap();
        for from in [&site, parent, disk, &sub, &git_dir] {
            let text = staged_apart(from, &site, &git_dir, here);
            assert!(text.contains(SITE_CHANGE), "{from:?}: {text}");
            // With `GIT_DIR` alone, the repository around comes first.
            let text = staged_apart(from, &site, &git_dir, None);
            let is_alone = parent == &alone.0;
            assert_eq!(text.contains(SITE_CHANGE), is_alone, "{from:?}: {text}");
        }
        // A directory of the work tree, from the top.
        std::fs::write(sub.join("u.ts"), ts_function("u", 2)).unwrap();
        git_apart(&git_dir, &site, &["add", "sub"]);
        let text = staged_apart(&site, &sub, &git_dir, here);
        assert!(text.contains("u (function) L1-3"), "{text}");
        assert!(text.contains("changed_files: 1"), "{text}");
    }
}

#[test]
fn diff_impact_tells_a_work_tree_from_the_repository_around_it() {
    let home = committed("home", &[("h.ts", ts_function("h", 1))]);
    let store = TempRepo::new("home-store", &[("empty", String::new())]);
    let git_dir = store.0.join("git");
    let site = home.0.join("site");
    commit_apart(&git_dir, &site);
    let staged = |from: &Path, root: &Path, work_tree: Option<&Path>| {
        staged_apart(from, root, &git_dir, work_tree)
    };
    assert!(staged(&store.0, &site, Some(&site)).contains(SITE_CHANGE));
    // Only what contains the root counts.
    let other = home.0.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("o.ts"), ts_function("o", 1)).unwrap();
    git_in(&home.0, &["add", "other"]);
    let text = staged(&site, &home.0, Some(&site));
    assert!(text.contains("other/o.ts"), "{text}");
    assert!(!text.contains(SITE_CHANGE), "{text}");

    // A hook that moved to a directory of the other repository, also with most files left
    // out of a sparse checkout.
    let here = Some(Path::new("."));
    let is_others = || staged(&other, &other, here).contains("o (function) L1-3");
    assert!(is_others());
    let git = |args: &[&str]| git_apart(&git_dir, &site, args);
    git(&["update-index", "--skip-worktree", "z.ts", "sub/u.ts"]);
    std::fs::remove_file(site.join("z.ts")).unwrap();
    std::fs::remove_file(site.join("sub/u.ts")).unwrap();
    assert!(is_others());
    assert!(staged(&home.0, &site, here).contains(SITE_CHANGE));

    git(&["config", "core.worktree", site.to_str().unwrap()]);
    assert!(staged(&store.0, &site, None).contains(SITE_CHANGE));

    // With nothing in the index, only the current directory may be the work tree.
    git(&["rm", "-rq", "--cached", "."]);
    git(&["config", "--unset", "core.worktree"]);
    assert!(staged(&site, &site, here).contains("s.ts::s (function)"));
    assert!(staged(&home.0, &site, here).contains("changed_files: 0"));
}

/// `caffè` and `perché`, with the accents as characters of their own and not.
const DECOMPOSED: [&str; 2] = ["caffe\u{300}", "perche\u{301}"];
const COMPOSED: [&str; 2] = ["caff\u{e8}", "perch\u{e9}"];

#[test]
#[cfg(target_os = "macos")]
fn diff_impact_matches_accented_names_whatever_their_form() {
    let [file, dir] = DECOMPOSED;
    let (file, dir) = (format!("{file}.ts"), format!("{dir}/a \u{e8}.ts"));
    let [composed, composed_dir] = COMPOSED;
    let repo = TempRepo::new("accents", &[(".gitignore", ".codenav\n".into())]);
    git_in(&repo.0, &["init", "-q", "-b", "main"]);
    git_in(&repo.0, &["config", "core.precomposeUnicode", "true"]);
    let write = |path: &str, content: String| {
        let path = repo.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(&file, ts_function("f", 1) + &ts_function("gone", 1));
    write(&dir, ts_function("g", 1));
    git_in(&repo.0, &["add", "."]);
    git_in(&repo.0, &["commit", "-q", "-m", "one"]);
    let tracked = git_in(&repo.0, &["-c", "core.quotePath=false", "ls-files"]);
    assert!(tracked.contains(composed), "git composes: {tracked}");

    write(&file, ts_function("f", 2));
    write(&dir, ts_function("g", 2));
    let diff = |mut args: Value| -> Value {
        args["format"] = json!("json");
        let (ok, text) = tool_text_in(&repo.0, "diff_impact", args);
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };
    let check = |v: &Value| {
        assert_eq!(v["changed"][&file], json!(["f (function) L1-3"]), "{v:#}");
        assert_eq!(v["changed"][&dir], json!(["g (function) L1-3"]), "{v:#}");
        let gone = format!("{file}::gone (function)");
        assert_eq!(v["removed_symbols"], json!([gone]), "{v:#}");
        assert!(v.get("not_indexed").is_none(), "{v:#}");
    };
    check(&diff(json!({})));
    // `path` in either form.
    for path in [DECOMPOSED[1], composed_dir] {
        let v = diff(json!({ "path": path }));
        assert_eq!(v["changed_files"], 1, "{v:#}");
        assert_eq!(v["changed"][&dir], json!(["g (function) L1-3"]), "{v:#}");
        assert!(v.get("warning").is_none(), "{v:#}");
    }

    git_in(&repo.0, &["checkout", "-q", "-b", "feature"]);
    git_in(&repo.0, &["commit", "-qam", "two"]);
    check(&diff(json!({ "base": "main" })));
    write(&file, ts_function("f", 3));
    let v = diff(json!({ "base": "main" }));
    assert!(v["warning"].as_str().unwrap().contains(&file), "{v:#}");

    // An untracked file is new, and counts as a change of the indexed code.
    git_in(&repo.0, &["checkout", "-q", "."]);
    let new = format!("{}.ts", DECOMPOSED[1]);
    write(&new, ts_function("h", 1));
    let v = diff(json!({}));
    assert_eq!(v["changed"][&new], json!(["h (function) L1-3"]), "{v:#}");
    assert!(tool_text_in(&repo.0, "reindex", json!({})).0);
    let (_, text) = tool_text_in(&repo.0, "graph_overview", json!({}));
    assert!(text.contains("uncommitted_changes: true"), "{text}");
}

#[test]
#[cfg(not(target_os = "macos"))]
fn diff_impact_keeps_apart_files_whose_accents_differ_in_form() {
    let [decomposed, composed] = [DECOMPOSED[0], COMPOSED[0]].map(|f| format!("{f}.ts"));
    let files = [&decomposed, &composed].map(|f| (f.as_str(), ts_function("f", 1)));
    let repo = committed("accents", &files);
    std::fs::write(repo.0.join(&decomposed), ts_function("f", 2)).unwrap();
    let (ok, text) = tool_text_in(&repo.0, "diff_impact", json!({ "format": "json" }));
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    let changed: Vec<&String> = v["changed"].as_object().unwrap().keys().collect();
    assert_eq!(changed, [&decomposed], "{v:#}");
}

/// Makes `command` the pre-commit hook of `repo`.
fn set_pre_commit(repo: &Path, command: &str) {
    let hook = repo.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\n{command}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn diff_impact_sees_what_a_hook_is_committing() {
    let files = ["a.ts", "b.ts"].map(|f| (f, ts_function(&f[..1], 1)));
    let repo = committed("hook-staged", &files);
    let other = committed("hook-other", &files);
    let linked = TempRepo::new("hook-linked", &[]);
    git_in(
        &repo.0,
        &["worktree", "add", "-q", linked.0.to_str().unwrap()],
    );
    let answer = TempRepo::new("hook-answer", &[("out", String::new())]);
    let answer = answer.0.join("out");
    // The files changed in the answer of the hook of a commit in `dir`, asked there or
    // from the root directory about `path`.
    let changed = |dir: &Path, path: &Path, from: &str, commit: &[&str]| {
        set_pre_commit(
            &repo.0,
            &format!(
                "{from}'{}' tool diff_impact '{{\"staged\":true,\"format\":\"json\"}}' \
                 --path '{}' > '{}'",
                env!("CARGO_BIN_EXE_codenav"),
                path.display(),
                answer.display()
            ),
        );
        git_in(dir, &[&["commit", "-q", "-m", "x"], commit].concat());
        let answer: Value = serde_json::from_slice(&std::fs::read(&answer).unwrap()).unwrap();
        let changed = answer["changed"].as_object().unwrap();
        changed.keys().cloned().collect::<Vec<_>>()
    };
    let mut value = 1;
    for dir in [&repo.0, &linked.0] {
        for from in ["", "cd / && "] {
            let mut edit = || {
                value += 1;
                for file in ["a.ts", "b.ts"] {
                    std::fs::write(dir.join(file), ts_function(&file[..1], value)).unwrap();
                }
            };
            // One file staged, nothing staged, one staged and the other committed.
            edit();
            git_in(dir, &["add", "a.ts"]);
            assert_eq!(changed(dir, dir, from, &[]), ["a.ts"]);
            assert_eq!(changed(dir, dir, from, &["-a"]), ["b.ts"]);
            edit();
            git_in(dir, &["add", "a.ts"]);
            assert_eq!(changed(dir, dir, from, &["b.ts"]), ["b.ts"]);
            assert_eq!(changed(dir, dir, from, &["-a"]), ["a.ts"]);
            // About another repository, where nothing is staged.
            edit();
            assert_eq!(changed(dir, &other.0, from, &["-a"]), [""; 0]);
        }
    }
    // A hook that moves to the other repository before asking.
    std::fs::write(repo.0.join("a.ts"), ts_function("a", 0)).unwrap();
    let moved = format!("cd '{}' && ", other.0.display());
    assert_eq!(changed(&repo.0, &other.0, &moved, &["-a"]), [""; 0]);
    // The main work tree is not the linked one: each has its index.
    std::fs::write(linked.0.join("a.ts"), ts_function("a", 0)).unwrap();
    assert_eq!(changed(&linked.0, &repo.0, "", &["-a"]), [""; 0]);
}

#[test]
fn diff_impact_maps_changes_to_symbols() {
    let repo = TempRepo::new("diffimpact", &[]);
    copy_tree(fixture(), &repo.0);
    let git = |args: &[&str]| git_in(&repo.0, args);
    let diff = |args: Value| -> Value {
        let mut args = args;
        args["format"] = json!("json");
        let (ok, text) = tool_text_in(&repo.0, "diff_impact", args);
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };

    // Not a repository yet.
    let (ok, text) = tool_text_in(&repo.0, "diff_impact", json!({}));
    assert!(!ok && text.contains("git diff failed"), "{text}");

    git(&["init", "-q", "-b", "main"]);
    // User diff settings must not change the paths parsed.
    git(&["config", "diff.mnemonicPrefix", "true"]);
    std::fs::write(repo.0.join(".gitignore"), ".codenav/\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);

    // Change the body of format_name (line 14).
    let models = repo.0.join("py/app/models.py");
    let text = std::fs::read_to_string(&models).unwrap();
    std::fs::write(
        &models,
        text.replace("return n.title()", "return n.strip().title()"),
    )
    .unwrap();
    let v = diff(json!({}));
    assert_eq!(v["diff"], "uncommitted changes vs HEAD");
    assert_eq!(
        v["changed"]["py/app/models.py"],
        json!(["format_name (function) L13-14"]),
        "{v:#}"
    );
    let affected = v["by_file"].to_string();
    assert!(
        affected.contains("User::greet") && affected.contains("UserService::notify"),
        "{v:#}"
    );
    assert!(!affected.contains("ios/"), "{v:#}");
    assert!(v["modules"].to_string().contains("py/app"), "{v:#}");

    // Only staged changes: none yet, then the staged file.
    assert_eq!(diff(json!({ "staged": true }))["changed_files"], 0);
    git(&["add", "py/app/models.py"]);
    assert_eq!(diff(json!({ "staged": true }))["changed_files"], 1);
    git(&["commit", "-q", "-m", "strip"]);

    // A branch: a new file and a deleted one, against main.
    git(&["checkout", "-q", "-b", "feature"]);
    std::fs::write(repo.0.join("py/app/extra.py"), "def extra():\n    pass\n").unwrap();
    std::fs::remove_file(repo.0.join("web/src/components/Avatar.tsx")).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "feature"]);
    let v = diff(json!({ "base": "main" }));
    assert_eq!(v["diff"], "main...HEAD");
    assert_eq!(v["new_files"], json!(["py/app/extra.py"]), "{v:#}");
    assert_eq!(
        v["deleted_files"],
        json!(["web/src/components/Avatar.tsx"]),
        "{v:#}"
    );
    assert_eq!(
        v["changed"]["py/app/extra.py"],
        json!(["extra (function) L1-2"]),
        "{v:#}"
    );

    // Review cases on top of the branch.
    git(&["checkout", "-q", "main"]);
    // An untracked file counts as uncommitted.
    std::fs::write(repo.0.join("py/app/loose.py"), "def loose():\n    pass\n").unwrap();
    let v = diff(json!({}));
    assert_eq!(v["new_files"], json!(["py/app/loose.py"]), "{v:#}");
    assert_eq!(
        v["changed"]["py/app/loose.py"],
        json!(["loose (function) L1-2"]),
        "{v:#}"
    );
    std::fs::remove_file(repo.0.join("py/app/loose.py")).unwrap();
    // Removing `greet` (lines 10-11) reports it removed, and its enclosing class as changed
    // only if lines of the class itself changed: here the deletion is inside User.
    let text = std::fs::read_to_string(&models).unwrap();
    std::fs::write(
        &models,
        text.replace(
            "\n    def greet(self) -> str:\n        return format_name(self.name)\n",
            "\n",
        ),
    )
    .unwrap();
    let v = diff(json!({}));
    assert_eq!(
        v["removed_symbols"],
        json!(["py/app/models.py::User::greet (method)"]),
        "{v:#}"
    );
    assert!(
        v["note"].as_str().unwrap().contains("search its names"),
        "{v:#}"
    );
    assert!(!v["changed"].to_string().contains("format_name"), "{v:#}");
    git(&["checkout", "-q", "--", "py/app/models.py"]);
    // A rename.
    git(&[
        "mv",
        "py/app/services/users.py",
        "py/app/services/accounts.py",
    ]);
    let v = diff(json!({}));
    assert_eq!(
        v["renamed_files"],
        json!(["py/app/services/users.py → py/app/services/accounts.py"]),
        "{v:#}"
    );
    git(&["reset", "-q", "--hard"]);
    // Against a base, uncommitted edits in the same files are flagged.
    git(&["checkout", "-q", "feature"]);
    std::fs::write(
        repo.0.join("py/app/extra.py"),
        "def extra():\n    return 1\n",
    )
    .unwrap();
    let v = diff(json!({ "base": "main" }));
    assert!(
        v["warning"].as_str().unwrap().contains("py/app/extra.py"),
        "{v:#}"
    );

    for (args, expected) in [
        (json!({ "base": "nope" }), "git diff failed"),
        (json!({ "base": "--output=x" }), "must be a branch"),
        (json!({ "base": "main", "staged": true }), "not both"),
    ] {
        let (ok, text) = tool_text_in(&repo.0, "diff_impact", args);
        assert!(!ok && text.contains(expected), "{text}");
    }
}

/// The changed symbols of `file`, the affected ones and the removed ones after `edit`
/// replaces one text of it with another; the file is then put back.
fn diff_of_edit(repo: &TempRepo, file: &str, edit: (&str, &str)) -> (Value, String, Value) {
    let path = repo.0.join(file);
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(before.contains(edit.0), "{}", edit.0);
    std::fs::write(&path, before.replacen(edit.0, edit.1, 1)).unwrap();
    let (ok, text) = tool_text_in(&repo.0, "diff_impact", json!({ "format": "json" }));
    std::fs::write(&path, before).unwrap();
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    (
        v["changed"][file].clone(),
        v["by_file"].to_string(),
        v["removed_symbols"].clone(),
    )
}

#[test]
fn diff_impact_reads_the_old_version_of_every_changed_file() {
    let repo = TempRepo::new("diffold", &[(".gitignore", ".codenav/\n".into())]);
    let write = |path: &str, content: &str| {
        let path = repo.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    let git = |args: &[&str]| git_in(&repo.0, args);
    // The last function of each file goes, with or without a newline after it.
    write(
        "a/no newline.py",
        "def a():\n    pass\ndef gone_a():\n    pass",
    );
    write(
        "a/caffè.py",
        "def b():\n    pass\ndef gone_b():\n    pass\n\n\n",
    );
    write("a/empty.py", "");
    write("a/notes.txt", "def text():\n");
    write(
        "b/moved.py",
        "def c():\n    return 1 + 2 + 3\n\n\ndef gone_c():\n    pass\n",
    );
    write("b/deleted.py", "def gone_d():\n    pass\n");
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);

    git(&["mv", "b/moved.py", "b/to.py"]);
    std::fs::remove_file(repo.0.join("b/deleted.py")).unwrap();
    write("a/no newline.py", "def a():\n    pass\n");
    write("a/caffè.py", "def b():\n    pass\n");
    write("a/empty.py", "def new():\n    pass\n");
    write("a/notes.txt", "");
    write("b/to.py", "def c():\n    return 1 + 2 + 3\n");
    write("b/untracked.py", "def u():\n    pass\n");
    let diff = |args: Value| -> Value {
        let (ok, text) = tool_text_in(&repo.0, "diff_impact", args);
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    };
    let v = diff(json!({ "format": "json" }));
    assert_eq!(v["renamed_files"], json!(["b/moved.py → b/to.py"]));
    assert_eq!(v["new_files"], json!(["b/untracked.py"]));
    assert_eq!(
        v["removed_symbols"],
        json!([
            "a/caffè.py::gone_b (function)",
            "a/no newline.py::gone_a (function)",
            "b/deleted.py::gone_d (function)",
            "b/moved.py::gone_c (function)",
        ])
    );
    let v = diff(json!({ "format": "json", "path": "b" }));
    assert_eq!(
        v["removed_symbols"],
        json!([
            "b/deleted.py::gone_d (function)",
            "b/moved.py::gone_c (function)"
        ])
    );
}

#[test]
fn diff_impact_of_fields() {
    let repo = TempRepo::new(
        "diff-fields",
        &[
            (".gitignore", ".codenav/\n".into()),
            (
                "src/types.ts",
                "export interface Machine {\n  name: string;\n  still: boolean;\n  theme: {\n    \
                 ink: string;\n    paper: string;\n  };\n}\n\
                 export const LIMITS = { low: 1, high: 9 };\n\
                 export const RATES = {\n  slow: 1,\n  fast: 2,\n};\n"
                    .into(),
            ),
            (
                "src/use.ts",
                "import { Machine, LIMITS, RATES } from \"./types\";\n\
                 export function rates() { return Object.values(RATES); }\n\
                 export function slowest() { return RATES.slow; }\n\
                 export function isFixed(m: Machine) { return m.still; }\n\
                 export function register(m: Machine) { return m; }\n\
                 export function top() { return LIMITS.high; }\n"
                    .into(),
            ),
            (
                "sheets.py",
                "SHEETS = {\n    \"bar\": 1,\n    \"bench\": 2,\n}\n".into(),
            ),
            (
                "report.py",
                "from sheets import SHEETS\n\n\ndef report():\n    return list(SHEETS)\n".into(),
            ),
        ],
    );
    git_in(&repo.0, &["init", "-q", "-b", "main"]);
    git_in(&repo.0, &["add", "."]);
    git_in(&repo.0, &["commit", "-q", "-m", "base"]);
    let types = |from, to| diff_of_edit(&repo, "src/types.ts", (from, to));

    // A changed field is the only change, but whoever uses its type is affected too, also
    // when it is nested and whether its uses are known or not.
    let (changed, affected, removed) = types("still: boolean;", "still: boolean | null;");
    assert_eq!(changed, json!(["Machine::still (field) L3-3"]));
    assert!(
        affected.contains("isFixed") && affected.contains("register (function) via referenced_by"),
        "{affected}"
    );
    assert!(!affected.contains("Machine"), "{affected}");
    assert_eq!(removed, Value::Null);
    let (changed, affected, _) = types("ink: string;", "ink: number;");
    assert_eq!(changed, json!(["Machine::theme::ink (field) L5-5"]));
    assert!(affected.contains("register"), "{affected}");

    // A key of a constant: of the constant, or of the file when that has no node.
    let (changed, affected, _) = types("slow: 1,", "slow: 3,");
    assert_eq!(changed, json!(["RATES::slow (field) L11-11"]));
    assert!(
        affected.contains("rates (function) via referenced_by")
            && affected.contains("slowest (function) via read_by"),
        "{affected}"
    );
    let (changed, affected, _) = diff_of_edit(&repo, "sheets.py", ("\"bar\": 1", "\"bar\": 3"));
    assert_eq!(changed, json!(["SHEETS::bar (field) L2-2"]));
    assert!(affected.contains("imported_by"), "{affected}");

    // A new field: whoever uses the type, as they may build it.
    let (changed, affected, removed) =
        types("still: boolean;", "still: boolean;\n  weight: number;");
    assert_eq!(changed, json!(["Machine (interface) L1-9"]));
    assert!(affected.contains("register"), "{affected}");
    assert_eq!(removed, Value::Null);

    // A removed one too, also when it is nested; it is listed, having no node any more.
    let (changed, affected, removed) = types("  still: boolean;\n", "");
    assert_eq!(changed, json!(["Machine (interface) L1-7"]));
    assert!(affected.contains("register"), "{affected}");
    assert_eq!(removed, json!(["src/types.ts::Machine::still (field)"]));
    let (changed, affected, removed) = types("    ink: string;\n", "");
    assert!(changed.to_string().contains("Machine (interface)"));
    assert!(affected.contains("register"), "{affected}");
    assert_eq!(
        removed,
        json!(["src/types.ts::Machine::theme::ink (field)"])
    );

    // A renamed field is one of each.
    let (changed, _, removed) = types("still:", "fixed:");
    assert_eq!(changed, json!(["Machine (interface) L1-8"]));
    assert_eq!(removed, json!(["src/types.ts::Machine::still (field)"]));

    // On the line that opens the owner, the owner changed as well.
    let (changed, affected, _) = types("high: 9", "high: 10");
    assert_eq!(
        changed,
        json!([
            "LIMITS (constant) L9-9",
            "LIMITS::low (field) L9-9",
            "LIMITS::high (field) L9-9"
        ])
    );
    assert!(affected.contains("top"), "{affected}");

    // An owner that is gone stands for its fields.
    let (_, _, removed) = types("export const LIMITS = { low: 1, high: 9 };\n", "");
    assert_eq!(removed, json!(["src/types.ts::LIMITS (constant)"]));

    // The keys of a constant without a node belong to the file.
    let (changed, _, removed) = diff_of_edit(&repo, "sheets.py", ("    \"bench\": 2,\n", ""));
    assert_eq!(changed, json!(["(top-level code)"]));
    assert_eq!(removed, json!(["sheets.py::SHEETS::bench (field)"]));

    // A constant with a type, or built by a call, has no fields, but the keys still in its
    // literal are not gone.
    let (_, _, removed) = types("RATES = {", "RATES: Record<string, number> = {");
    assert_eq!(removed, Value::Null);
    let limits = "{ low: 1, high: 9 }";
    let (_, _, removed) = types(limits, "Object.freeze({ low: 1, high: 9 })");
    assert_eq!(removed, Value::Null);
    let (_, _, removed) = types(limits, "Object.freeze({ low: 1, fast: 9 })");
    assert_eq!(removed, json!(["src/types.ts::LIMITS::high (field)"]));
    let more =
        "Object.freeze({ low: 1 });\nexport const MORE: Record<string, number> = { high: 1 }";
    let (_, _, removed) = types(limits, more);
    assert_eq!(removed, json!(["src/types.ts::LIMITS::high (field)"]));
    // Nor are those of a type that becomes another one, on lines the diff leaves alone.
    let fields = "  name: string;\n  still: boolean;\n  theme: {\n    ink: string;\n    paper: string;\n  };\n";
    let (changed, _, removed) = types(
        &format!("export interface Machine {{\n{fields}}}\n"),
        &format!("export type Machine = () => {{\n{fields}}};\n"),
    );
    assert_eq!(changed, json!(["Machine (type) L1-8"]));
    assert_eq!(removed, Value::Null);

    // In a renamed file, by the old path like the other removed symbols.
    git_in(&repo.0, &["mv", "src/types.ts", "src/kinds.ts"]);
    let (changed, _, removed) = diff_of_edit(&repo, "src/kinds.ts", ("  still: boolean;\n", ""));
    assert_eq!(changed, json!(["Machine (interface) L1-7"]));
    assert_eq!(removed, json!(["src/types.ts::Machine::still (field)"]));
}

#[test]
fn diff_impact_tells_owners_with_the_same_name_apart() {
    let repo = TempRepo::new(
        "diff-namesakes",
        &[
            (".gitignore", ".codenav/\n".into()),
            (
                "src/shape.ts",
                "export const Shape = {\n  side: 1,\n};\n\
                 export interface Shape {\n  side: number;\n  area: number;\n}\n\
                 export function area() {\n  return 1;\n}\n"
                    .into(),
            ),
            (
                "src/mods.rs",
                "pub mod a {\n    pub struct Opts {\n        pub x: u8,\n        pub z: u8,\n    }\n}\n\
                 pub mod b {\n    pub struct Opts {\n        pub x: u8,\n        pub y: u8,\n    }\n}\n"
                    .into(),
            ),
        ],
    );
    git_in(&repo.0, &["init", "-q", "-b", "main"]);
    git_in(&repo.0, &["add", "."]);
    git_in(&repo.0, &["commit", "-q", "-m", "base"]);
    // A constant and an interface, also when the other still has a field called the same.
    let shape = |from, to| diff_of_edit(&repo, "src/shape.ts", (from, to));
    let (changed, _, removed) = shape("  side: number;\n", "");
    assert_eq!(changed, json!(["Shape#2 (interface) L4-6"]));
    assert_eq!(removed, json!(["src/shape.ts::Shape::side (field)"]));
    let (changed, _, removed) = shape("  side: 1,\n", "  edge: 1,\n");
    assert_eq!(changed, json!(["Shape (constant) L1-3"]));
    assert_eq!(removed, json!(["src/shape.ts::Shape::side (field)"]));
    let (changed, _, removed) = shape("  side: number;\n", "  side: number;\n  edge: number;\n");
    assert_eq!(changed, json!(["Shape#2 (interface) L4-8"]));
    assert_eq!(removed, Value::Null);
    // A new namesake before it does not take its place.
    let (_, _, removed) = diff_of_edit(
        &repo,
        "src/mods.rs",
        (
            "pub mod a {\n    pub struct Opts {\n        pub x: u8,",
            "pub enum Opts {\n    One,\n}\npub mod a {\n    pub struct Opts {\n        pub x: u16,",
        ),
    );
    assert_eq!(removed, Value::Null);
    // A field does not stand for a function called the same.
    let (_, _, removed) = shape("export function area() {\n  return 1;\n}\n", "");
    assert_eq!(removed, json!(["src/shape.ts::area (function)"]));

    // Two of the same kind, by their position.
    let mods = |from, to| diff_of_edit(&repo, "src/mods.rs", (from, to));
    let (changed, _, removed) = mods("        pub y: u8,\n", "");
    assert_eq!(changed, json!(["b::Opts (struct) L8-10"]));
    assert_eq!(removed, json!(["src/mods.rs::Opts::y (field)"]));
    let (changed, _, removed) = mods("        pub z: u8,\n", "");
    assert_eq!(changed, json!(["a::Opts (struct) L2-4"]));
    assert_eq!(removed, json!(["src/mods.rs::Opts::z (field)"]));
    // The one left is not the one that is gone, even where that was.
    let a =
        "pub mod a {\n    pub struct Opts {\n        pub x: u8,\n        pub z: u8,\n    }\n}\n";
    let (changed, _, removed) = mods(a, "");
    assert_eq!(
        (changed, removed),
        (Value::Null, json!(["src/mods.rs::a (module)"]))
    );
}

#[test]
fn guessed_readers_of_a_field_count_for_its_change_not_for_its_type() {
    // `guess` names no type: its class has a field of each type declaring a `still`.
    let repo = TempRepo::new(
        "field-guessed-readers",
        &[
            (".gitignore", ".codenav/\n".into()),
            ("src/a.ts", "export interface Machine {\n  still: boolean;\n}\n".into()),
            ("src/b.ts", "export interface Pose {\n  still: boolean;\n}\n".into()),
            (
                "src/hub.ts",
                "import { Machine } from \"./a\";\nimport { Pose } from \"./b\";\n\
                 export class Hub {\n  m!: Machine;\n  p!: Pose;\n  guess(v: any) { return v.still; }\n}\n"
                    .into(),
            ),
            (
                "test/hub.test.ts",
                "export function checks(h: any) { return h.guess(1); }\n".into(),
            ),
        ],
    );
    git_in(&repo.0, &["init", "-q", "-b", "main"]);
    git_in(&repo.0, &["add", "."]);
    git_in(&repo.0, &["commit", "-q", "-m", "base"]);
    let edit = ("still: boolean;", "still: boolean | null;");
    let (_, affected, _) = diff_of_edit(&repo, "src/a.ts", edit);
    assert!(
        affected.contains("Hub::guess (method) via read_by [depth 1, ambiguous]")
            && affected.contains("test/hub.test.ts"),
        "{affected}"
    );

    let tests = |id: &str| {
        let args = json!({ "id": id, "min_confidence": "ambiguous" });
        let (ok, text) = tool_text_in(&repo.0, "tests_for", args);
        assert!(ok, "{text}");
        text
    };
    let of_type = tests("src/a.ts::Machine");
    assert!(of_type.contains("test_files: 0"), "{of_type}");
    let of_field = tests("src/a.ts::Machine::still");
    assert!(of_field.contains("test/hub.test.ts"), "{of_field}");
}

#[test]
fn diff_impact_too_long_for_the_budget_starts_with_a_summary() {
    // 12 feature directories of 8 files with 4 functions each, a page per feature calling
    // it, a test of two features and a test of the pages.
    let mut files: Vec<(String, String)> = Vec::new();
    for d in 0..12 {
        for i in 0..8 {
            let body: String = ["a", "b", "c", "d"]
                .iter()
                .map(|s| {
                    format!("export function feat{d}_{i}_{s}(x: number) {{ return x + 1; }}\n")
                })
                .collect();
            files.push((format!("src/feat{d}/m{i}.ts"), body));
        }
        files.push((
            format!("src/app/page{d}.ts"),
            format!(
                "import {{ feat{d}_0_a }} from \"../feat{d}/m0\";\n\
                 export function page{d}() {{ return feat{d}_0_a(1); }}\n"
            ),
        ));
    }
    files.push((
        "test/feat.test.ts".into(),
        "import { feat0_0_a } from \"../src/feat0/m0\";\n\
         import { feat3_0_a } from \"../src/feat3/m0\";\n\
         export function checksFeature() { return feat0_0_a(1) + feat3_0_a(1); }\n"
            .into(),
    ));
    files.push((
        "test/app.test.ts".into(),
        "import { page0 } from \"../src/app/page0\";\n\
         export function checksPage() { return page0(); }\n"
            .into(),
    ));
    files.push((".gitignore".into(), ".codenav/\n".into()));
    let refs: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    let repo = TempRepo::new("diff-summary", &refs);
    let git = |args: &[&str]| git_in(&repo.0, args);
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);
    // A branch changing every feature function: 96 files, 384 symbols.
    git(&["checkout", "-q", "-b", "feature"]);
    for (path, body) in files.iter().filter(|(p, _)| p.starts_with("src/feat")) {
        std::fs::write(repo.0.join(path), body.replace("x + 1", "x + 2")).unwrap();
    }
    git(&["commit", "-q", "-am", "feature"]);

    let (ok, text) = tool_text_in(&repo.0, "diff_impact", json!({ "base": "main" }));
    assert!(ok, "{text}");
    let notice = text.lines().next().unwrap();
    assert!(
        notice.starts_with("[!] TRUNCATED")
            && notice.contains("cut: ")
            && notice.contains("changed"),
        "{notice}"
    );
    assert!(text.contains("changed_files: 96"), "{text}");
    assert!(text.contains("changed_symbols: 384"), "{text}");
    for d in 0..12 {
        assert!(
            text.contains(&format!("src/feat{d}: 8 files, 32 symbols")),
            "feat{d}: {text}"
        );
    }
    assert!(text.contains("direct: {test: feat.test.ts}"), "{text}");
    assert!(text.contains("indirect: {test: app.test.ts}"), "{text}");
    assert!(text.contains("affected_by_directory:"), "{text}");
    assert!(text.contains("src/app: 12 files, 12 symbols"), "{text}");
    // What is cut is the changed list, at the end.
    assert!(!text.contains("feat11_7_d (function)"), "{text}");

    // `path` narrows a second call to one directory, whole within the budget.
    let (ok, narrow) = tool_text_in(
        &repo.0,
        "diff_impact",
        json!({ "base": "main", "path": "src/feat3" }),
    );
    assert!(ok, "{narrow}");
    assert!(!narrow.starts_with("[!] TRUNCATED"), "{narrow}");
    assert!(narrow.contains("path: src/feat3"), "{narrow}");
    assert!(narrow.contains("changed_files: 8"), "{narrow}");
    assert!(narrow.contains("feat3_7_d (function)"), "{narrow}");
    // The tests of the directory are listed wherever they are.
    assert!(narrow.contains("test/feat.test.ts"), "{narrow}");
    assert!(
        !narrow.contains("src/feat4/") && !narrow.contains("src/app/"),
        "{narrow}"
    );

    // JSON keeps its shape.
    let (ok, json_text) = tool_text_in(
        &repo.0,
        "diff_impact",
        json!({ "base": "main", "format": "json" }),
    );
    assert!(ok);
    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(v["changed"].as_object().unwrap().len(), 96);
    assert!(v.get("changed_by_directory").is_none(), "{v:#}");
}

#[test]
fn explore_seeds_use_docs_and_word_variants() {
    // English code, Italian comments.
    let repo = TempRepo::new(
        "exploreseeds",
        &[
            (
                "src/cycles.ts",
                "/** Propaga il risultato di un test ai cicli collegati. */\n\
                 export function recordInLinkedCycles(result: string) { return computeCycleStats(); }\n\
                 export function computeCycleStats() { return 0; }\n"
                    .into(),
            ),
            (
                "src/athlete.ts",
                "/** Carica l'atleta corrente con le sue schede visibili. */\n\
                 export function loadAthlete(id: string) { return visiblePlans(id); }\n\
                 export function visiblePlans(athleteId: string) {\n  // Filtra le schede (plans) visibili all'atleta.\n  return [];\n}\n"
                    .into(),
            ),
            (
                "src/oauth.ts",
                "/** PKCE: verifica il code_verifier della richiesta OAuth. */\n\
                 export function validatePkce(v: string) { return v; }\n\
                 /** Scope OAuth del coach sui propri atleti. */\n\
                 export function coachScopes() { return []; }\n"
                    .into(),
            ),
        ],
    );
    // Seeds as listed in explore's header, and the header itself.
    let seeds = |question: &str| -> (Vec<String>, String) {
        let (ok, text) = tool_text_in(
            &repo.0,
            "explore",
            json!({ "question": question, "depth": 1 }),
        );
        assert!(ok, "{question}: {text}");
        let line = text.lines().find(|l| l.starts_with("Traversal:")).unwrap();
        let list = line
            .split("seeds: ")
            .nth(1)
            .unwrap()
            .split(" | ")
            .next()
            .unwrap();
        (list.split(", ").map(str::to_string).collect(), text)
    };
    let position = |list: &[String], id: &str| list.iter().position(|s| s == id);

    // (question, expected seed, best position allowed)
    let cases = [
        (
            "how is a test result propagated to linked cycles",
            "src/cycles.ts::recordInLinkedCycles",
            0,
        ),
        (
            "come accede l'atleta alle proprie schede",
            "src/athlete.ts::loadAthlete",
            1,
        ),
        (
            "come accede l'atleta alle proprie schede",
            "src/athlete.ts::visiblePlans",
            1,
        ),
        (
            "which plans can an athlete see",
            "src/athlete.ts::visiblePlans",
            1,
        ),
    ];
    for (question, expected, max_pos) in cases {
        let (list, text) = seeds(question);
        let pos = position(&list, expected);
        assert!(
            pos.is_some_and(|p| p <= max_pos),
            "{question}: {expected} at {pos:?}\n{text}"
        );
        assert!(!text.contains("low_confidence"), "{question}\n{text}");
    }
    let (list, _) = seeds("come accede l'atleta alle proprie schede");
    assert!(
        position(&list, "src/oauth.ts::validatePkce").is_none(),
        "{list:?}"
    );

    // Mostly unknown words: the answer says it is unsure instead of pretending.
    let (_, text) = seeds("athlete quantum flux capacitor warp");
    assert!(
        text.contains("low_confidence: true") && text.contains("unmatched: quantum"),
        "{text}"
    );
}

#[test]
fn explore_seed_review_cases() {
    let repo = TempRepo::new(
        "exploreseeds2",
        &[(
            "src/a.ts",
            "export function parseConfig(text: string) { return text; }\n\
             export function load() { return parseConfig(''); }\n\
             export class Store {\n  /** Deletes a user. */\n  remove() {}\n}\n\
             export function audit() {\n  // TODO: remove legacy auth hack\n  return 1;\n}\n\
             /** Max retries */\nexport const MAX = 3, handler = () => 0;\n"
                .into(),
        )],
    );
    // A relation word does not count as an unmatched term.
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "what uses parseConfig" }),
    );
    assert!(ok && !text.contains("low_confidence"), "{text}");

    let doc = |id: &str| symbol_in(&repo, id)["doc"].clone();
    assert_eq!(doc("src/a.ts::Store::remove"), "Deletes a user.");
    assert!(
        doc("src/a.ts::Store").is_null(),
        "a class does not take its member's doc"
    );
    assert!(
        doc("src/a.ts::audit").is_null(),
        "a TODO is not a description"
    );
    assert!(
        doc("src/a.ts::handler").is_null(),
        "the comment belongs to the whole statement"
    );
}

/// Runs `codenav serve <args>` with `tools/call` requests (name, arguments) and returns
/// each call's text and whether it was an error.
fn serve_calls(args: &[&std::ffi::OsStr], calls: &[(&str, Value)]) -> Vec<(bool, String)> {
    let mut child = codenav()
        .arg("serve")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        for (i, (name, arguments)) in calls.iter().enumerate() {
            let r = json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":name,"arguments":arguments}});
            writeln!(stdin, "{r}").unwrap();
        }
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), calls.len());
    lines
        .iter()
        .map(|l| {
            let r = &l["result"];
            (
                r["isError"] == false,
                r["content"][0]["text"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn one_server_answers_about_several_projects() {
    let other = TempRepo::new(
        "multi-b",
        &[("lib/tools.py", "def sharpen():\n    pass\n".into())],
    );
    let third = TempRepo::new(
        "multi-c",
        &[("x.py", "def only_in_third():\n    pass\n".into())],
    );
    let poly = fixture().as_os_str();
    let b = other.0.as_os_str();
    let b_name = other.0.file_name().unwrap().to_str().unwrap().to_string();
    let search = |q: &str, project: Option<&str>| {
        let mut a = json!({ "query": q, "format": "json" });
        if let Some(p) = project {
            a["project"] = json!(p);
        }
        ("search_symbols", a)
    };

    let r = serve_calls(
        &[poly, b],
        &[
            ("list_projects", json!({ "format": "json" })),
            search("sharpen", Some(&b_name)),
            search("sharpen", None),
            search("ItemStore", None),
            search("sharpen", Some(other.0.to_str().unwrap())),
            search("x", Some("nope")),
            search("only_in_third", Some(third.0.to_str().unwrap())),
        ],
    );
    let projects: Value = serde_json::from_str(&r[0].1).unwrap();
    let list = projects["projects"].as_array().unwrap();
    assert_eq!(list.len(), 2, "{projects:#}");
    assert_eq!(list[0]["name"], "poly");
    assert_eq!(list[0]["default"], true);
    assert_eq!(list[1]["name"], b_name.as_str());
    assert_eq!(list[1]["loaded"], false, "loaded on first use");
    assert!(
        r[1].0 && r[1].1.contains("lib/tools.py::sharpen"),
        "{}",
        r[1].1
    );
    let default: Value = serde_json::from_str(&r[2].1).unwrap();
    assert_eq!(
        default["total_matches"], 0,
        "the default is the first project: {default:#}"
    );
    assert!(r[3].0 && r[3].1.contains("ItemStore"), "{}", r[3].1);
    assert!(
        r[4].0 && r[4].1.contains("lib/tools.py::sharpen"),
        "by path: {}",
        r[4].1
    );
    assert!(
        !r[5].0 && r[5].1.contains("unknown project `nope`"),
        "{}",
        r[5].1
    );
    assert!(!r[6].0 && r[6].1.contains("--any-project"), "{}", r[6].1);

    // One graph in memory at a time: switching drops and reloads, answers stay right.
    let max1: &std::ffi::OsStr = "--max-loaded".as_ref();
    let one: &std::ffi::OsStr = "1".as_ref();
    let r = serve_calls(
        &[poly, b, max1, one],
        &[
            search("ItemStore", None),
            search("sharpen", Some(&b_name)),
            search("ItemStore", None),
            ("list_projects", json!({ "format": "json" })),
        ],
    );
    assert!(
        r[0].1.contains("ItemStore") && r[1].1.contains("sharpen") && r[2].1.contains("ItemStore")
    );
    let projects: Value = serde_json::from_str(&r[3].1).unwrap();
    let loaded: Vec<bool> = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["loaded"].as_bool().unwrap())
        .collect();
    assert_eq!(loaded, vec![true, false], "{projects:#}");

    // Listing does not switch: after a call on b, b is the active one.
    let r = serve_calls(
        &[poly, b, max1, one],
        &[
            search("sharpen", Some(&b_name)),
            ("list_projects", json!({ "format": "json" })),
        ],
    );
    let projects: Value = serde_json::from_str(&r[1].1).unwrap();
    assert_eq!(projects["projects"][1]["active"], true, "{projects:#}");
    assert_eq!(projects["projects"][0]["loaded"], false, "{projects:#}");

    // --any-project opens other repositories by absolute path, but only repositories.
    let any: &std::ffi::OsStr = "--any-project".as_ref();
    let not_repo = TempRepo::new("multi-d", &[("y.py", "def y():\n    pass\n".into())]);
    std::fs::create_dir_all(third.0.join(".git")).unwrap();
    let r = serve_calls(
        &[poly, any],
        &[
            search("only_in_third", Some(third.0.to_str().unwrap())),
            search("y", Some(not_repo.0.to_str().unwrap())),
            search("y", Some("relative/path")),
            ("list_projects", json!({ "format": "json" })),
        ],
    );
    assert!(
        r[0].0 && r[0].1.contains("x.py::only_in_third"),
        "{}",
        r[0].1
    );
    assert!(
        !r[1].0 && r[1].1.contains("is not a repository"),
        "{}",
        r[1].1
    );
    assert!(!r[2].0 && r[2].1.contains("absolute path"), "{}", r[2].1);
    let projects: Value = serde_json::from_str(&r[3].1).unwrap();
    assert_eq!(
        projects["projects"].as_array().unwrap().len(),
        2,
        "no entry for failures: {projects:#}"
    );
    assert!(
        !not_repo.0.join(".codenav").exists(),
        "nothing indexed in a non-repository"
    );
}

#[test]
fn common_methods_need_their_type_nearby() {
    let repo = TempRepo::new(
        "commonmethods",
        &[(
            "src/lib.rs",
            "pub struct WGraph { adj: Vec<u32> }\n\
             impl WGraph {\n    pub fn new() -> WGraph { WGraph { adj: Vec::new() } }\n    pub fn len(&self) -> usize { 0 }\n}\n\
             pub fn plain(xs: Vec<u32>) -> usize { xs.len() }\n\
             pub fn uses_graph() -> usize { let g = WGraph::new(); g.len() }\n\
             pub struct Stats { communities: Vec<u32> }\n\
             pub fn counts(s: &Stats) -> usize { s.communities.len() }\n"
                .into(),
        ), ("src/communities.rs", "pub fn len() -> usize { 0 }\n".into())],
    );
    let calls = |id: &str| symbol_in(&repo, id)["outgoing"]["calls"].to_string();
    assert!(
        !calls("src/lib.rs::plain").contains("WGraph::len"),
        "a Vec's len is not WGraph's"
    );
    assert!(
        calls("src/lib.rs::uses_graph").contains("src/lib.rs::WGraph::len"),
        "the type is named"
    );
    // `s.communities` is a field, not the module `communities`.
    assert!(
        !calls("src/lib.rs::counts").contains("communities.rs"),
        "{}",
        calls("src/lib.rs::counts")
    );
}

#[test]
fn common_method_evidence_review_cases() {
    let repo = TempRepo::new(
        "commonmethods2",
        &[
            (
                "src/lib.rs",
                "pub struct WGraph;\nimpl WGraph {\n    pub fn new() -> WGraph { WGraph }\n    pub fn len(&self) -> usize { 0 }\n}\n\
                 pub struct Foo;\nimpl Foo {\n    pub fn m(&self) -> usize { let g = WGraph::new(); g.len() }\n}\n\
                 pub trait Container { fn items(&self) -> usize { 0 } }\n\
                 pub struct Bag;\nimpl Container for Bag {}\nimpl Bag {\n    pub fn f(&self) -> usize { self.items() }\n}\n\
                 pub fn via_path() { crate::store::load(); }\n"
                    .into(),
            ),
            ("src/store.rs", "pub fn load() {}\n".into()),
            (
                "py/service.py",
                "from cache import Cache\nimport pkg.utils\n\nclass Service:\n    def make(self):\n        return Cache()\n\n    def lookup(self, d, k):\n        return d.get(k)\n\n    def helper(self):\n        return pkg.utils.helper()\n\n\
                 data = {}\nvalue = data.get('x')\n\ndef uses_cache(c: Cache):\n    return c.get('k')\n"
                    .into(),
            ),
            ("py/cache.py", "class Cache:\n    def get(self, k):\n        return k\n".into()),
            ("py/pkg/utils.py", "def helper():\n    pass\n".into()),
            ("js/a.ts", "export class Repo { load() {} }\n".into()),
            ("js/b.ts", "import { Repo } from './a';\nexport function use(r: any) { r.load(); }\n".into()),
        ],
    );
    let calls = |id: &str| symbol_in(&repo, id)["outgoing"]["calls"].to_string();
    // A method in an `impl` block: its own body names WGraph.
    assert!(
        calls("src/lib.rs::Foo::m").contains("WGraph::len"),
        "{}",
        calls("src/lib.rs::Foo::m")
    );
    // `self.items()` reaches the trait's default method (the receiver is known).
    assert!(
        calls("src/lib.rs::Bag::f").contains("Container::items"),
        "{}",
        calls("src/lib.rs::Bag::f")
    );
    // A multi-segment Rust path still names the module.
    assert!(
        calls("src/lib.rs::via_path").contains("src/store.rs::load"),
        "{}",
        calls("src/lib.rs::via_path")
    );
    // Cache is named in another method only: d.get() is a dict's.
    assert!(
        !calls("py/service.py::Service::lookup").contains("Cache"),
        "{}",
        calls("py/service.py::Service::lookup")
    );
    // A dotted module path the file imports.
    assert!(
        calls("py/service.py::Service::helper").contains("py/pkg/utils.py::helper"),
        "{}",
        calls("py/service.py::Service::helper")
    );
    // Top-level code: a mention inside a function does not count.
    assert!(
        !calls("py/service.py").contains("Cache::get"),
        "{}",
        calls("py/service.py")
    );
    // The type named in the annotation: linked, as inferred.
    let c = symbol_in(&repo, "py/service.py::uses_cache");
    assert!(
        c["outgoing"]["calls"]
            .to_string()
            .contains("\"confidence\":\"inferred\""),
        "{c:#}"
    );
    // `r: any` names no type: `r.load()` is not guessed to be Repo's.
    assert!(
        !calls("js/b.ts::use").contains("Repo::load"),
        "{}",
        calls("js/b.ts::use")
    );
}

#[test]
fn local_packages_resolve_across_a_monorepo() {
    let repo = TempRepo::new(
        "monorepo",
        &[
            ("package.json", r#"{"private":true,"workspaces":["packages/*"]}"#.into()),
            (
                "packages/utils/package.json",
                r#"{"name":"@acme/utils","main":"dist/index.js"}"#.into(),
            ),
            ("packages/utils/src/index.ts", "export function helper() { return 1; }\n".into()),
            ("packages/utils/src/strings.ts", "export function shout(s: string) { return s; }\n".into()),
            ("packages/app/package.json", r#"{"name":"@acme/app"}"#.into()),
            (
                "packages/app/src/main.ts",
                "import { helper } from '@acme/utils';\nimport { shout } from '@acme/utils/strings';\n\
                 import React from 'react';\nexport function run() { helper(); shout('x'); }\n"
                    .into(),
            ),
            ("crates/core/Cargo.toml", "[package]\nname = \"acme-core\"\n".into()),
            ("crates/core/src/lib.rs", "pub fn start() {}\n".into()),
            ("crates/cli/Cargo.toml", "[package]\nname = \"acme-cli\"\n".into()),
            ("crates/cli/src/main.rs", "use acme_core::start;\nfn main() { start(); }\n".into()),
        ],
    );
    let main = symbol_in(&repo, "packages/app/src/main.ts");
    let imports = main["outgoing"]["imports"].to_string();
    assert!(imports.contains("packages/utils/src/index.ts"), "{main:#}");
    assert!(
        imports.contains("packages/utils/src/strings.ts"),
        "{main:#}"
    );
    assert!(
        imports.contains("ext:react"),
        "real packages stay external: {main:#}"
    );
    let run = symbol_in(&repo, "packages/app/src/main.ts::run");
    assert_eq!(
        run["outgoing"]["calls"],
        json!([
            { "id": "packages/utils/src/index.ts::helper", "call_sites": [4] },
            { "id": "packages/utils/src/strings.ts::shout", "call_sites": [4] }
        ]),
        "exact calls: {run:#}"
    );
    let cli = symbol_in(&repo, "crates/cli/src/main.rs::main");
    assert_eq!(
        cli["outgoing"]["calls"],
        json!([{ "id": "crates/core/src/lib.rs::start", "call_sites": [2] }]),
        "{cli:#}"
    );

    // Served together, an external package of one project points to the project that has it.
    let app = TempRepo::new(
        "monorepo-app",
        &[(
            "src/a.ts",
            "import { helper } from '@acme/utils';\nexport function a() { helper(); }\n".into(),
        )],
    );
    let r = serve_calls(
        &[app.0.as_os_str(), repo.0.as_os_str()],
        &[
            (
                "get_symbol",
                json!({ "id": "ext:@acme/utils", "include_code": false, "format": "json" }),
            ),
            ("list_projects", json!({ "format": "json" })),
        ],
    );
    let ext: Value = serde_json::from_str(&r[0].1).unwrap();
    let monorepo_name = repo.0.file_name().unwrap().to_str().unwrap();
    assert_eq!(ext["provided_by_project"], monorepo_name, "{ext:#}");
    let projects: Value = serde_json::from_str(&r[1].1).unwrap();
    assert!(
        projects["projects"][1]["packages"]
            .to_string()
            .contains("@acme/utils"),
        "{projects:#}"
    );
}

#[test]
fn local_package_review_cases() {
    let repo = TempRepo::new(
        "monorepo2",
        &[
            // Workspaces declared: only packages/* count.
            ("package.json", r#"{"private":true,"workspaces":["packages/*"]}"#.into()),
            (
                "packages/utils/package.json",
                r#"{"name":"@acme/utils","exports":{".":"./dist/index.js","./str":"./dist/strings/index.js"}}"#.into(),
            ),
            ("packages/utils/src/index.ts", "export function helper() {}\n".into()),
            ("packages/utils/src/strings/index.ts", "export function shout() {}\n".into()),
            ("tools/gen/package.json", r#"{"name":"gen"}"#.into()),
            ("tools/gen/index.ts", "export function gen() {}\n".into()),
            // A test shim named like a real package, outside the workspaces.
            ("tests/fixtures/react-shim/package.json", r#"{"name":"react"}"#.into()),
            ("tests/fixtures/react-shim/index.ts", "export default {};\n".into()),
            (
                "packages/app/src/main.ts",
                "import { shout } from '@acme/utils/str';\nimport React from 'react';\nimport { gen } from 'gen';\n\
                 export function run() { shout(); gen(); }\n"
                    .into(),
            ),
            // Two crates, one with a module named like the other's item.
            ("crates/core/Cargo.toml", "[package]\nname = \"acme-core\" # core\n".into()),
            ("crates/core/src/lib.rs", "pub fn start() {}\n".into()),
            ("crates/cli/Cargo.toml", "[package]\nname = \"acme-cli\"\n".into()),
            ("crates/cli/src/start.rs", "pub fn start() {}\n".into()),
            ("crates/cli/src/main.rs", "mod start;\nuse acme_core::start;\nfn main() { start(); }\n".into()),
        ],
    );
    let main = symbol_in(&repo, "packages/app/src/main.ts");
    let imports = main["outgoing"]["imports"].to_string();
    assert!(
        imports.contains("packages/utils/src/strings/index.ts"),
        "exports subpath: {main:#}"
    );
    assert!(
        imports.contains("ext:react"),
        "a test shim is not react: {main:#}"
    );
    assert!(
        imports.contains("ext:gen"),
        "not a declared workspace: {main:#}"
    );
    let cli = symbol_in(&repo, "crates/cli/src/main.rs::main");
    assert!(
        cli["outgoing"]["calls"]
            .to_string()
            .contains("crates/core/src/lib.rs::start"),
        "{cli:#}"
    );

    // Editing a manifest makes the index stale.
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(repo.0.join("tools/gen/package.json"), r#"{"name":"gen2"}"#).unwrap();
    let out = codenav()
        .args(["tool", "graph_overview"])
        .arg(&repo.0)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("stale"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Duplicate names are not resolved.
    let dup = TempRepo::new(
        "monorepo-dup",
        &[
            ("a/package.json", r#"{"name":"shared"}"#.into()),
            ("a/index.ts", "export function x() {}\n".into()),
            ("b/package.json", r#"{"name":"shared"}"#.into()),
            ("b/index.ts", "export function x() {}\n".into()),
            (
                "c/main.ts",
                "import { x } from 'shared';\nexport function m() { x(); }\n".into(),
            ),
        ],
    );
    let m = symbol_in(&dup, "c/main.ts");
    assert!(
        m["outgoing"]["imports"].to_string().contains("ext:shared"),
        "{m:#}"
    );

    // A Python import named like a crate of another served project: not provided by it.
    let py = TempRepo::new(
        "monorepo-py",
        &[("m.py", "import acme_core\n\ndef f():\n    pass\n".into())],
    );
    let r = serve_calls(
        &[py.0.as_os_str(), repo.0.as_os_str()],
        &[(
            "get_symbol",
            json!({ "id": "ext:acme_core", "include_code": false, "format": "json" }),
        )],
    );
    let ext: Value = serde_json::from_str(&r[0].1).unwrap();
    assert!(ext.get("provided_by_project").is_none(), "{ext:#}");
}

#[test]
fn explore_matches_synonyms_with_embeddings() {
    let repo = TempRepo::new(
        "synonyms",
        &[
            (
                "src/plans.ts",
                "export function loadAthletePlans(id: string) { return [id]; }\n\
                 export function validatePkce(v: string) { return v; }\n\
                 export function computeStats() { return 0; }\n"
                    .into(),
            ),
            (
                // A tiny static embedding table: question words near code words.
                "vectors.vec",
                "8 4\nload 1 0 0 0\nretrieve 0.95 0.05 0 0\nathlete 0 1 0 0\ntrainee 0.05 0.95 0 0\n\
                 plans 0 0 1 0\nschedules 0 0 0.95 0.05\nvalidate 0 0 0 1\nbanana 0.5 0.5 0.5 0.5\n"
                    .into(),
            ),
        ],
    );
    let explore = |embeddings: bool| -> (bool, String) {
        let mut cmd = codenav();
        cmd.args([
            "tool",
            "explore",
            r#"{"question":"retrieve the trainee schedules","depth":1}"#,
        ])
        .arg(&repo.0);
        if embeddings {
            cmd.arg("--embeddings").arg(repo.0.join("vectors.vec"));
        }
        let out = cmd.output().unwrap();
        let text = if out.status.success() {
            &out.stdout
        } else {
            &out.stderr
        };
        (
            out.status.success(),
            String::from_utf8_lossy(text).into_owned(),
        )
    };

    // Without a model no word of the question appears in the code.
    let (ok, text) = explore(false);
    assert!(!ok && text.contains("no node matches"), "{text}");

    let (ok, text) = explore(true);
    assert!(ok, "{text}");
    let seeds = text.lines().find(|l| l.starts_with("Traversal:")).unwrap();
    assert!(
        seeds.contains("seeds: src/plans.ts::loadAthletePlans"),
        "{text}"
    );
    assert!(seeds.contains("synonyms: on"), "{text}");
    assert!(!text.contains("low_confidence"), "{text}");
    assert!(!seeds.contains("validatePkce"), "{text}");

    assert!(
        text.contains("matched through synonyms: retrieve ~ load"),
        "{text}"
    );

    // A model file without any vector is an error; other tools never load it.
    std::fs::write(repo.0.join("bad.vec"), "only words here\n").unwrap();
    let run = |tool: &str| {
        codenav()
            .args(["tool", tool, r#"{"question":"load"}"#])
            .arg(&repo.0)
            .arg("--embeddings")
            .arg(repo.0.join("bad.vec"))
            .output()
            .unwrap()
    };
    let out = run("explore");
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("no word vectors")
    );
    assert!(run("graph_overview").status.success());
}

/// Several occurrences of one relation: a single sure one makes the edge sure.
#[test]
fn merged_edges_keep_the_best_confidence() {
    let repo = TempRepo::new(
        "confmerge",
        &[(
            "a.py",
            "class A:\n    def helper(self):\n        pass\n\n    def run(self, other):\n        other.helper()\n        self.helper()\n"
                .into(),
        )],
    );
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "a.py::A::run", "include_code": false, "format": "json" }),
    );
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["outgoing"]["calls"],
        json!([{ "id": "a.py::A::helper", "count": 2, "call_sites": [6, 7] }]),
        "{v:#}"
    );
}

#[test]
fn explore_question_returns_relevant_subgraph() {
    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "how does UserService create users" }),
    );
    assert!(ok, "{text}");
    let seeds = text.lines().find(|l| l.starts_with("Traversal:")).unwrap();
    assert!(
        seeds.contains("py/app/services/users.py::UserService::create"),
        "{text}"
    );
    for expected in [
        "calls → py/app/models.py::User",
        "calls → py/app/services/users.py::UserService::notify",
        "py/app/models.py::Base",
    ] {
        assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
    }
    assert!(!text.contains("TRUNCATED"), "{text}");
}

#[test]
fn explore_refuses_ambiguous_names_and_honours_seeds() {
    let (ok, text) = tool_text("explore", json!({ "question": "load" }));
    assert!(!ok);
    assert!(
        text.contains("ItemStore::load") && text.contains("Repository::load"),
        "{text}"
    );

    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "store", "seeds": ["Store", "missing"], "depth": 1 }),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("★ goapp/internal/store/store.go::Store (struct)"),
        "{text}"
    );
    assert!(text.contains("seed `missing` skipped"), "{text}");
}

#[test]
fn explore_dfs_follows_callers_and_respects_budget() {
    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "chi chiama refresh?", "mode": "dfs", "direction": "in", "edge_kinds": ["calls"] }),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("★ ios/Sources/App/ViewModel.swift::ViewModel::refresh"),
        "{text}"
    );
    assert!(
        text.contains("called_by ← ios/Sources/App/ViewModel.swift::ViewModel::reset"),
        "{text}"
    );

    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "Profile component", "token_budget": 200 }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("[!] TRUNCATED"), "{text}");
    assert!(text.len() <= 200 * 3, "output too long: {}", text.len());
}

#[test]
fn runtime_globals_are_nodes_and_explore_starts_from_their_users() {
    let repo = TempRepo::new(
        "globals",
        &[
            (
                "src/useStoredState.ts",
                "export type StorageArea = \"local\" | \"session\";\n\
                 export function useStoredState(key: string, area: StorageArea) {\n\
                 \x20 return area === \"local\" ? localStorage.getItem(key) : sessionStorage.getItem(key);\n}\n\
                 export function saveStoredState(key: string, value: string) {\n\
                 \x20 localStorage.setItem(key, value);\n}\n"
                    .into(),
            ),
            (
                "src/Panel.tsx",
                "export function Panel() {\n\
                 \x20 const open = window.sessionStorage.getItem(\"panel\");\n\
                 \x20 return <div>{open}</div>;\n}\n"
                    .into(),
            ),
            (
                "src/session.ts",
                "export class SessionState { user = \"\"; }\n\
                 export interface SessionUserState { id: string }\n\
                 export function sessionState(): SessionState { return new SessionState(); }\n\
                 export interface FormState { ok: boolean }\n\
                 export function rememberFailure(state: FormState) { return state.ok; }\n\
                 export async function loadUser() { return fetch(\"/api/user\"); }\n"
                    .into(),
            ),
            // A definition of a global's name in the file wins: not a use of the global.
            (
                "src/nav.ts",
                "export const navigator = { go() {} };\nexport function move() { navigator.go(); }\n"
                    .into(),
            ),
            // Imports, parameters, locals and members named like a global are not uses;
            // `window.fetch()` and optional chains are.
            (
                "src/ext.ts",
                "import { window } from \"vscode\";\n\
                 export function notify() { window.showInformationMessage(\"hi\"); }\n\
                 export function save(document: { save(): void }) { document.save(); }\n\
                 export function text(editor: any) { return editor.document.getText(); }\n"
                    .into(),
            ),
            (
                "src/web.ts",
                "export function load() { return window.fetch(\"/x\"); }\n\
                 export function peek() { return window?.localStorage?.getItem(\"k\"); }\n\
                 export function local() { const process = { run() {} }; process.run(); }\n"
                    .into(),
            ),
            // Same names in another language do not hide the JS globals.
            ("tools/fetch.py", "def fetch():\n    pass\n".into()),
        ],
    );
    let neighbors = |id: &str| {
        let (ok, text) = tool_text_in(
            &repo.0,
            "get_neighbors",
            json!({ "id": id, "direction": "in", "format": "json" }),
        );
        assert!(ok, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let mut ids: Vec<String> = v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(
        neighbors("global:localStorage"),
        vec![
            "src/useStoredState.ts::saveStoredState",
            "src/useStoredState.ts::useStoredState",
            "src/web.ts::peek"
        ]
    );
    // `window.sessionStorage.getItem()`: the most specific global.
    assert_eq!(
        neighbors("global:sessionStorage"),
        vec![
            "src/Panel.tsx::Panel",
            "src/useStoredState.ts::useStoredState"
        ]
    );
    assert_eq!(
        neighbors("global:fetch"),
        vec!["src/session.ts::loadUser", "src/web.ts::load"]
    );
    for absent in [
        "global:navigator",
        "global:document",
        "global:process",
        "global:window",
    ] {
        let (ok, text) = tool_text_in(&repo.0, "get_symbol", json!({ "id": absent }));
        assert!(!ok, "{absent}: {text}");
    }

    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "where is UI state remembered in localStorage or sessionStorage" }),
    );
    assert!(ok, "{text}");
    let seeds = text
        .lines()
        .find_map(|l| l.split_once("seeds: ").map(|(_, s)| s.to_string()))
        .unwrap();
    for user in ["useStoredState", "saveStoredState", "Panel"] {
        assert!(seeds.contains(&format!("::{user}")), "{seeds}");
    }
    // `session` alone (in `sessionStorage`) no longer pulls in the session state names.
    for unrelated in ["sessionState", "SessionState", "SessionUserState"] {
        assert!(
            !seeds.contains(&format!("::{unrelated},"))
                && !seeds.ends_with(&format!("::{unrelated}")),
            "{seeds}"
        );
    }
}

#[test]
fn impact_too_long_for_the_budget_starts_with_a_summary() {
    // A utility used by 96 files in 12 directories, most of them through a wrapper.
    let mut files = vec![(
        "src/lib/dates.ts".to_string(),
        "export function formatDate(d: Date): string { return d.toISOString(); }\n".to_string(),
    )];
    for i in 0..96 {
        let dir = format!("src/app/area{}", i % 12);
        files.push((
            format!("{dir}/page{i}.ts"),
            format!(
                "import {{ formatDate }} from \"../../lib/dates\";\n\
                 export function renderPage{i}(d: Date) {{ return formatDate(d); }}\n\
                 export function headerOf{i}(d: Date) {{ return renderPage{i}(d); }}\n"
            ),
        ));
    }
    files.push((
        "test/dates.test.ts".to_string(),
        "import { formatDate } from \"../src/lib/dates\";\n\
         export function checksFormat() { return formatDate(new Date()); }\n"
            .to_string(),
    ));
    let refs: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    let repo = TempRepo::new("impact-summary", &refs);

    let (ok, text) = tool_text_in(
        &repo.0,
        "impact_analysis",
        json!({ "id": "src/lib/dates.ts" }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("by_directory:"), "{text}");
    for i in 0..12 {
        assert!(
            text.contains(&format!("src/app/area{i}")),
            "area{i}: {text}"
        );
    }
    assert!(text.contains("test_files: [test/dates.test.ts]"), "{text}");
    for i in 0..96 {
        assert!(
            text.contains(&format!("called_by: renderPage{i}")),
            "renderPage{i}: {text}"
        );
    }
    // `limit` bounds the summary too.
    let (_, limited) = tool_text_in(
        &repo.0,
        "impact_analysis",
        json!({ "id": "src/lib/dates.ts", "limit": 10, "token_budget": 200 }),
    );
    assert!(limited.contains("truncated: true"), "{limited}");
    assert!(!limited.contains("renderPage20 "), "{limited}");
    // JSON keeps its shape.
    let (ok, json_text) = tool_text_in(
        &repo.0,
        "impact_analysis",
        json!({ "id": "src/lib/dates.ts", "format": "json" }),
    );
    assert!(ok);
    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert!(v.get("by_file").is_some() && v.get("by_directory").is_none());
    // A short answer is unchanged.
    let (_, short) = tool_text_in(
        &repo.0,
        "impact_analysis",
        json!({ "id": "src/app/area0/page0.ts::headerOf0" }),
    );
    assert!(
        short.contains("by_file:") && !short.contains("by_directory"),
        "{short}"
    );
}

/// A throwaway repository with the given files, removed on drop.
struct TempRepo(std::path::PathBuf);

impl TempRepo {
    fn new(name: &str, files: &[(&str, String)]) -> TempRepo {
        let dir = std::env::temp_dir().join(format!("codenav-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, content) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        TempRepo(dir)
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn explore_budget_holds_for_hub_nodes() {
    let mut src = String::from("def hub():\n    pass\n");
    for i in 0..1500 {
        src.push_str(&format!("def caller_{i}():\n    hub()\n"));
    }
    let repo = TempRepo::new("hub", &[("m.py", src)]);
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "hub", "token_budget": 200 }),
    );
    assert!(ok, "{text}");
    assert!(
        text.len() <= 200 * 3,
        "budget exceeded: {} bytes\n{text}",
        text.len()
    );
    assert!(text.contains("[!] TRUNCATED"), "{text}");

    // Absurd budgets are clamped instead of overflowing.
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "hub", "token_budget": u64::MAX, "depth": 1 }),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("more edges"),
        "edge list per node is capped: {text}"
    );
}

#[test]
fn explore_dfs_finds_shortest_distances() {
    let src = "def s():\n    a()\n    b()\n\ndef a():\n    c()\n\ndef c():\n    x()\n\n\
               def b():\n    x()\n\ndef x():\n    y()\n\ndef y():\n    pass\n";
    let repo = TempRepo::new("dfs", &[("m.py", src.to_string())]);
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "s", "seeds": ["m.py::s"], "mode": "dfs", "edge_kinds": ["calls"], "depth": 3 }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("[2] m.py::x (function)"), "{text}");
    assert!(text.contains("[3] m.py::y (function)"), "{text}");
}

#[test]
fn explore_seed_selection_edge_cases() {
    // Words found only in paths do not add unrelated seeds.
    let (_, base) = tool_text(
        "explore",
        json!({ "question": "how does UserService create users" }),
    );
    let (_, with_path_word) = tool_text(
        "explore",
        json!({ "question": "how does UserService create users in src app" }),
    );
    let seeds = |t: &str| {
        t.lines()
            .find(|l| l.starts_with("Traversal:"))
            .unwrap()
            .to_string()
    };
    assert_eq!(
        seeds(&base),
        seeds(&with_path_word).replace("in src app", "")
    );

    // A bare suffix is not a file lookup.
    let (_, text) = tool_text("explore", json!({ "question": "ts" }));
    assert!(!text.contains("seeds: web/src/lib/api.ts\n"), "{text}");

    // Questions made only of relation words are rejected.
    let (ok, text) = tool_text("explore", json!({ "question": "who calls" }));
    assert!(!ok && text.contains("no term naming code"), "{text}");

    // Blank seeds fall back to the question.
    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "UserService", "seeds": " , " }),
    );
    assert!(
        ok && text.contains("★ py/app/services/users.py::UserService (class)"),
        "{text}"
    );

    // Wrong argument types are errors, not silent defaults.
    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "UserService", "depth": "3" }),
    );
    assert!(
        !ok && text.contains("`depth` must be a non-negative integer"),
        "{text}"
    );
    let (ok, text) = tool_text(
        "explore",
        json!({ "question": "UserService", "seeds": [1] }),
    );
    assert!(
        !ok && text.contains("`seeds` must contain strings"),
        "{text}"
    );
    let (ok, _) = tool_text(
        "explore",
        json!({ "question": "UserService", "mode": "DFS" }),
    );
    assert!(ok);
}

#[test]
fn explore_prefers_exact_names() {
    let src = "def resolve():\n    pass\n\ndef resolve_imports():\n    resolve()\n\n\
               def resolve_names():\n    resolve_imports()\n\ndef resolve_types():\n    resolve_imports()\n";
    let repo = TempRepo::new("exact", &[("m.py", src.to_string())]);
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "who calls resolve" }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("★ m.py::resolve (function)"), "{text}");
}

#[test]
fn every_structured_tool_respects_token_budget() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let calls = [
        ("graph_overview", json!({ "top": 50 })),
        ("module_graph", json!({ "depth": 3 })),
        ("search_symbols", json!({ "query": "e", "limit": 200 })),
        ("get_symbol", json!({ "id": "src/indexer.rs::Builder" })),
        (
            "get_neighbors",
            json!({ "id": "src/indexer.rs::Builder", "depth": 2 }),
        ),
        ("file_outline", json!({ "path": "src/indexer.rs" })),
        ("impact_analysis", json!({ "id": "src/graph.rs::Graph" })),
        ("explore", json!({ "question": "how is the graph built" })),
        (
            "get_community",
            json!({ "id": "src/graph.rs::Graph", "limit": 200 }),
        ),
        (
            "audit_edges",
            json!({ "confidence": "exact", "limit": 500 }),
        ),
        (
            "tests_for",
            json!({ "id": "src/graph.rs::Graph", "depth": 8 }),
        ),
        ("insights", json!({ "top": 50 })),
        (
            "find_cycles",
            json!({ "edge_kinds": ["imports", "calls", "references"], "min_confidence": "ambiguous" }),
        ),
    ];
    let mut truncated = 0;
    for (name, mut args) in calls {
        args["token_budget"] = json!(200);
        let (ok, text) = tool_text_in(repo, name, args.clone());
        assert!(ok, "{name}: {text}");
        let text = text.trim_end();
        // Small outputs may fit, up to the soft margin; the others must announce the cut
        // and stay within the budget itself.
        let Some(notice) = text.lines().find(|l| l.starts_with("[!] TRUNCATED")) else {
            assert!(
                text.len() <= 200 * 3 * 5 / 4,
                "{name}: {} bytes\n{text}",
                text.len()
            );
            continue;
        };
        assert!(
            text.len() <= 200 * 3,
            "{name}: {} bytes\n{text}",
            text.len()
        );
        truncated += 1;

        // Nearly the whole graph may be more than the maximum: then none is suggested.
        if notice.contains("the full output exceeds the max token_budget=") {
            continue;
        }
        // The suggested budget really shows everything.
        let suggested: usize = notice
            .split("token_budget=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("{name}: no suggested budget in `{notice}`"));
        args["token_budget"] = json!(suggested);
        let (ok, full) = tool_text_in(repo, name, args);
        assert!(
            ok && !full.contains("[!] TRUNCATED"),
            "{name} with {suggested}: {full}"
        );
    }
    assert!(
        truncated >= 6,
        "only {truncated} tools were cut at a 200-token budget"
    );
}

/// The budget is soft: an answer up to 25% over it comes back whole, a longer one is cut.
#[test]
fn near_miss_results_are_returned_whole() {
    // An outline and a line range that are both about 15% over the default budget (the
    // outline smaller than its file, so that it is not replaced by a note).
    let handlers: String = (0..78)
        .map(|i| {
            format!(
                "def handler_{i}(request):\n    \"\"\"Answers the request.\"\"\"\n    \
                 data = request.json()\n    return data\n\n"
            )
        })
        .collect();
    let totals: String = (0..150)
        .map(|i| format!("total_{i:03} = add(first_{i:03}, second_{i:03})\n"))
        .collect();
    let repo = TempRepo::new(
        "soft-budget",
        &[("handlers.py", handlers), ("totals.py", totals)],
    );
    let run = |name: &str, mut args: Value, budget: Option<usize>| {
        if let Some(b) = budget {
            args["token_budget"] = json!(b);
        }
        let (ok, text) = tool_text_in(&repo.0, name, args);
        assert!(ok, "{name}: {text}");
        text.trim_end().to_string()
    };
    let calls = [
        ("file_outline", json!({ "path": "handlers.py" })),
        (
            "read_code",
            json!({ "file": "totals.py", "start_line": 1, "end_line": 150 }),
        ),
    ];
    for (name, args) in calls {
        let full = run(name, args.clone(), Some(100_000));
        // With the default budget: over it, within the margin, whole.
        assert!(
            full.len() > 2000 * 3 && full.len() <= 2000 * 3 * 5 / 4,
            "{name}: {} bytes",
            full.len()
        );
        assert_eq!(run(name, args.clone(), None), full, "{name}");
        // The near misses of the issue: 6%, 10%, 12% and 21% over the budget.
        for percent in [6, 10, 12, 21] {
            let budget = full.len() * 100 / (100 + percent) / 3;
            assert!(full.len() > budget * 3);
            assert_eq!(
                run(name, args.clone(), Some(budget)),
                full,
                "{name} {percent}%"
            );
        }
        // 30% over: cut within the budget, with the notice and a budget that shows all.
        let budget = full.len() * 100 / 130 / 3;
        let cut = run(name, args.clone(), Some(budget));
        let notice = cut.lines().find(|l| l.starts_with("[!] TRUNCATED"));
        let notice = notice.unwrap_or_else(|| panic!("{name}: not cut\n{cut}"));
        assert!(cut.len() <= budget * 3, "{name}: {} bytes", cut.len());
        let suggested = format!("token_budget={} would show all", full.len().div_ceil(3));
        assert!(notice.contains(&suggested), "{name}: {notice}");
        // A structured answer names what was cut: here an outline keeps every name.
        assert_eq!(
            notice.contains("; cut: symbol details. "),
            name == "file_outline",
            "{name}: {notice}"
        );
    }
}

/// A copy of the `tests/fixtures/outline` repository, with an index of its own.
fn outline_fixture(name: &str) -> TempRepo {
    let repo = TempRepo::new(name, &[]);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/outline");
    copy_tree(&fixture, &repo.0);
    repo
}

/// `file_outline` of `path` in `repo` as text, with `detail` if given.
fn outline_text(repo: &TempRepo, path: &str, detail: Option<&str>) -> String {
    let mut args = json!({ "path": path });
    if let Some(d) = detail {
        args["detail"] = json!(d);
    }
    let (ok, text) = tool_text_in(&repo.0, "file_outline", args);
    assert!(ok, "{path}: {text}");
    text.trim_end().to_string()
}

#[test]
fn file_outline_names_symbols_relative_to_the_file() {
    let repo = outline_fixture("outline-names");
    let text = outline_text(&repo, "src/shapes.ts", None);
    // The path is written in the header and in the line saying how ids are made, not
    // once per symbol; the other files keep their paths.
    assert!(
        text.starts_with("file: src/shapes.ts\n")
            && text.contains("\nsymbol_ids: src/shapes.ts::<name>\n"),
        "{text}"
    );
    assert_eq!(text.matches("src/shapes.ts").count(), 2, "{text}");
    assert!(text.contains("\n  - name: regular; kind: function; lines: 45-52; "));
    assert!(text.contains("\n      - name: Polygon::moved; kind: method; lines: 38-41; "));
    assert!(text.contains("\nimports: [src/geometry.ts]\nimported_by: [src/render.ts]"));
    // `<file>::<name>` is the id other tools take.
    let (ok, symbol) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "src/shapes.ts::Polygon::moved", "include_code": false }),
    );
    assert!(ok && symbol.starts_with("id: src/shapes.ts::Polygon::moved\n"));

    // The JSON answer has the same fields.
    let (ok, json_text) = tool_text_in(
        &repo.0,
        "file_outline",
        json!({ "path": "src/shapes.ts", "format": "json" }),
    );
    assert!(ok, "{json_text}");
    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(v["symbol_ids"], "src/shapes.ts::<name>");
    let polygon = &v["symbols"][4];
    assert_eq!(
        (&polygon["name"], &polygon["kind"]),
        (&json!("Polygon"), &json!("class"))
    );
    assert_eq!(polygon["members"][3]["name"], "Polygon::moved");
    assert_eq!(polygon["fields"], json!(["name", "points"]));
    assert!(
        polygon.get("id").is_none() && v.get("note").is_none(),
        "{v}"
    );
}

#[test]
fn file_outline_detail_levels_and_short_signatures() {
    let repo = outline_fixture("outline-detail");
    // Signatures (the default) stop before the body of one-line definitions and
    // leave the docs out.
    let signatures = outline_text(&repo, "src/shapes.ts", None);
    assert_eq!(
        outline_text(&repo, "src/shapes.ts", Some("signatures")),
        signatures
    );
    for line in [
        "  - name: circleArea; kind: function; lines: 7-7; signature: circleArea = (r: number): number",
        "  - name: perimeter; kind: function; lines: 11-11; signature: function perimeter(sides: number[]): number",
        "      - name: Polygon::corners; kind: method; lines: 24-24; signature: corners(): number",
    ] {
        assert!(
            signatures.lines().any(|l| l == line),
            "{line}\n{signatures}"
        );
    }
    for body in ["square(r)", "reduce(", "this.points", "#ffffff", "doc:"] {
        assert!(!signatures.contains(body), "{body}\n{signatures}");
    }
    // A long constant is clipped at a fixed width.
    let palette = signatures
        .lines()
        .find(|l| l.contains("signature: PALETTE = {"))
        .unwrap();
    assert!(
        palette.ends_with('…') && !palette.contains("white"),
        "{palette}"
    );

    // Names: no signatures.
    let names = outline_text(&repo, "src/shapes.ts", Some("names"));
    assert!(
        names
            .lines()
            .any(|l| l == "  - name: circleArea; kind: function; lines: 7-7"),
        "{names}"
    );
    assert!(
        !names.contains("signature:") && !names.contains("doc:"),
        "{names}"
    );
    assert!(names.len() < signatures.len());

    // Full: whole signatures and docs (and here the note: it is larger than the file).
    let full = outline_text(&repo, "src/shapes.ts", Some("full"));
    for part in [
        "signature: circleArea = (r: number): number =>;",
        "doc: The area of a circle of radius `r`.",
        "white: \"#ffffff\" }",
        "\nnote: file is ",
    ] {
        assert!(full.contains(part), "{part}\n{full}");
    }

    // Related files: by default not those already listed as imports or importers.
    assert!(signatures.ends_with("\nrelated_files: []"), "{signatures}");
    for file in ["src/render.ts", "src/geometry.ts"] {
        assert!(
            full.contains(&format!("\n  - file: {file}; uses: ")),
            "{full}"
        );
    }

    let (ok, text) = tool_text_in(
        &repo.0,
        "file_outline",
        json!({ "path": "src/shapes.ts", "detail": "all" }),
    );
    assert!(
        !ok && text.contains("detail must be names, signatures or full, got `all`"),
        "{text}"
    );
}

#[test]
fn file_outline_lists_fewer_related_files_by_default() {
    // Thirty files call `core.py` without importing it; one imports it too.
    let mut files = vec![(
        "core.py",
        "def shared_helper(value):\n    \"\"\"Doubles the value.\"\"\"\n    result = value * 2\n    \
         return result\n"
            .to_string(),
    )];
    let callers: Vec<String> = (0..30).map(|i| format!("caller_{i:02}.py")).collect();
    for (i, name) in callers.iter().enumerate() {
        let body = format!("def use_{i}():\n    return shared_helper({i})\n");
        files.push((name.as_str(), body));
    }
    files.push((
        "importer.py",
        "from core import shared_helper\n\ndef twice():\n    return shared_helper(shared_helper(1))\n"
            .to_string(),
    ));
    let repo = TempRepo::new("outline-related", &files);
    let related = |detail: &str| -> Vec<String> {
        let (ok, text) = tool_text_in(
            &repo.0,
            "file_outline",
            json!({ "path": "core.py", "detail": detail, "format": "json" }),
        );
        assert!(ok, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let list = v["related_files"].as_array().unwrap();
        list.iter()
            .map(|f| f["file"].as_str().unwrap().to_string())
            .collect()
    };
    // Up to 25 either way; by default without the file already among the importers.
    let full = related("full");
    assert_eq!(full.len(), 25);
    assert_eq!(full[0], "importer.py");
    assert_eq!(full[1..], callers[..24]);
    assert_eq!(related("signatures"), callers[..25]);
}

#[test]
fn file_outline_is_never_larger_than_a_small_file() {
    let repo = outline_fixture("outline-small");
    let size = |path: &str| std::fs::read_to_string(repo.0.join(path)).unwrap().len();
    for path in [
        "src/geometry.ts",
        "src/format.ts",
        "src/render.ts",
        "src/shapes.ts",
    ] {
        let text = outline_text(&repo, path, None);
        assert!(
            text.len() <= size(path),
            "{path}: {} bytes\n{text}",
            text.len()
        );
    }

    // Too small for an outline: the header, the note, which says how to get it, and the
    // importers, which reading the file does not tell; the names do not fit too.
    let geometry = outline_text(&repo, "src/geometry.ts", None);
    let note = "read_code is cheaper; detail=signatures shows the whole outline";
    assert!(
        geometry.starts_with("file: src/geometry.ts\nlines: ")
            && geometry.contains("\nnote: file is ")
            && geometry.ends_with(&format!("{note}\nimported_by: [src/shapes.ts]")),
        "{geometry}"
    );
    assert!(!geometry.contains("symbols"), "{geometry}");
    // Its names fit: they come with the note.
    let format = outline_text(&repo, "src/format.ts", None);
    assert!(format.contains(note), "{format}");
    assert!(
        format.ends_with(
            "symbols:\n  - name: money; kind: function; lines: 1-1\n  \
             - name: percent; kind: function; lines: 3-3\n  \
             - name: ratio; kind: function; lines: 5-5"
        ),
        "{format}"
    );
    // A detail asked for is honoured, with the note.
    let asked = outline_text(&repo, "src/geometry.ts", Some("signatures"));
    assert!(
        asked.contains("read_code is cheaper\nsymbol_ids: src/geometry.ts::<name>\n")
            && asked.contains("imported_by: [src/shapes.ts]"),
        "{asked}"
    );
    let (ok, json_text) = tool_text_in(
        &repo.0,
        "file_outline",
        json!({ "path": "src/geometry.ts", "format": "json" }),
    );
    assert!(ok, "{json_text}");
    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert!(v["note"].as_str().unwrap().ends_with(note), "{v}");
    assert!(
        v.get("symbols").is_none() && v.get("imports").is_none(),
        "{v}"
    );
    assert_eq!(v["imported_by"], json!(["src/shapes.ts"]), "{v}");
    // Files larger than their outline get no note.
    for path in ["src/render.ts", "src/shapes.ts"] {
        assert!(!outline_text(&repo, path, None).contains("note:"), "{path}");
    }
}

#[test]
fn file_outline_over_the_budget_keeps_the_importers() {
    // Two modules of 90 functions and a type each: one imported by 3 files, the other by
    // 120 in 6 directories.
    let module = |name: &str| -> String {
        let functions: String = (0..90)
            .map(|i| {
                format!(
                    "export function {name}{i:02}(first: number, second: number): number {{\n  \
                     const total = first + second;\n  const scaled = total * {i};\n  \
                     return Math.round(scaled);\n}}\n"
                )
            })
            .collect();
        format!("export interface Pair {{\n  left: number;\n  right: number;\n}}\n{functions}")
    };
    let mut files = vec![
        ("src/few.ts".to_string(), module("few")),
        ("src/many.ts".to_string(), module("many")),
    ];
    for i in 0..3 {
        files.push((
            format!("app/few{i}.ts"),
            format!(
                "import {{ few0{i} }} from \"../src/few\";\nexport const f{i} = few0{i}(1, 2);\n"
            ),
        ));
    }
    for i in 0..120 {
        files.push((
            format!("app/area{}/user{i:03}.ts", i % 6),
            format!(
                "import {{ many00 }} from \"../../src/many\";\nexport const u{i} = many00({i}, 2);\n"
            ),
        ));
    }
    let refs: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    let repo = TempRepo::new("outline-budget", &refs);
    let outline = |path: &str, detail: Option<&str>, budget: usize| {
        let mut args = json!({ "path": path, "token_budget": budget });
        if let Some(d) = detail {
            args["detail"] = json!(d);
        }
        let (ok, text) = tool_text_in(&repo.0, "file_outline", args);
        assert!(ok, "{text}");
        text.trim_end().to_string()
    };
    let few = "\nimported_by: [app/few0.ts, app/few1.ts, app/few2.ts]\n";

    // Over the budget: the importers, then every symbol by name.
    let full = outline("src/few.ts", None, 100_000);
    let cut = outline("src/few.ts", None, 2000);
    assert!(
        cut.contains(&format!("{few}symbol_ids: src/few.ts::<name>\nsymbols:\n")),
        "{cut}"
    );
    assert!(cut.contains("name: few89;") && !cut.contains("signature: "));
    let notice = cut.lines().next().unwrap();
    assert!(
        notice.contains("; cut: symbol details. ")
            && notice.ends_with("or use get_symbol on the members you need."),
        "{notice}"
    );
    // The budget it suggests shows the whole outline, signatures and all.
    let suggested = suggested_budget(&cut);
    assert_eq!(suggested, full.len().div_ceil(3));
    assert_eq!(outline("src/few.ts", None, suggested), full);
    // Around the threshold, 25% over the budget: whole just above, by name just below.
    let threshold = (full.len() * 4).div_ceil(5 * 3);
    assert_eq!(outline("src/few.ts", None, threshold + 1), full);
    let below = outline("src/few.ts", None, threshold - 1);
    assert!(below.contains(few) && below.contains("name: few89;"));
    assert_eq!(suggested_budget(&below), suggested);
    // Then the names are cut, never the importers.
    let less = outline("src/few.ts", None, 600);
    assert!(less.contains(few) && less.len() <= 600 * 3, "{less}");
    assert!(
        less.contains("; cut: symbol details, symbols (") && !less.contains("name: few89;"),
        "{less}"
    );
    let least = outline("src/few.ts", None, 200);
    assert!(
        least.contains(few.trim_end()) && least.len() <= 200 * 3,
        "{least}"
    );

    // Many importers: how many and where, with room for the symbols.
    let many = outline("src/many.ts", None, 2000);
    assert!(
        many.contains("\nimported_by_count: 120\nimported_by_directory:")
            && many.contains("app/area5: 20 files")
            && many.contains("name: many89;"),
        "{many}"
    );
    assert!(
        many.contains("; cut: importer names, symbol details. "),
        "{many}"
    );
    let least = outline("src/many.ts", None, 200);
    assert!(
        least.contains("imported_by_count: 120") && least.len() <= 200 * 3,
        "{least}"
    );

    // A detail asked for is kept: the importers first, then the symbols that fit.
    let asked = outline("src/few.ts", Some("signatures"), 2000);
    assert!(
        asked.contains(few) && asked.contains("signature: ") && !asked.contains("name: few89;"),
        "{asked}"
    );
    let notice = asked.lines().next().unwrap();
    assert!(
        notice.contains("; cut: symbols (") && notice.contains("pass detail=names"),
        "{notice}"
    );
    let names = outline("src/few.ts", Some("names"), 600);
    assert!(
        names.contains(few) && names.contains("; cut: symbols ("),
        "{names}"
    );

    // JSON has no budget and keeps its shape.
    let v = json_in(
        &repo,
        "file_outline",
        json!({ "path": "src/many.ts", "token_budget": 200 }),
    );
    assert_eq!(v["imported_by"].as_array().unwrap().len(), 120);
    assert!(v["symbols"][1]["signature"].is_string(), "{v:#}");
}

#[test]
fn file_outline_of_a_small_file_prefers_importers_to_names() {
    let pad = format!("// {}\n", "-".repeat(85));
    let repo = TempRepo::new(
        "outline-importers",
        &[
            (
                "lib.ts",
                format!("{pad}{pad}export const inc = (a: number): number => a + 1;\n"),
            ),
            (
                "wide.ts",
                format!(
                    "{pad}{pad}export const wide = (first: number, second: number, third: number, \
                     fourth: number): number => first;\n"
                ),
            ),
            (
                "consumers/a_rather_long_importer_name.ts",
                "import { inc } from \"../lib\";\nimport { wide } from \"../wide\";\n\n\
                 export const two = () => wide(inc(inc(0)), 0, 0, 0);\n"
                    .to_string(),
            ),
        ],
    );
    let size = |path: &str| std::fs::read_to_string(repo.0.join(path)).unwrap().len();
    let importers = "\nimported_by: [consumers/a_rather_long_importer_name.ts]";

    // Room for the importers or the names, not both: the importers, which the file does
    // not tell.
    let lib = outline_text(&repo, "lib.ts", None);
    let names = "\nsymbol_ids: lib.ts::<name>\nsymbols:\n  - name: inc; kind: function; lines: 3-3";
    assert!(
        lib.ends_with(importers) && !lib.contains("symbols"),
        "{lib}"
    );
    assert!(lib.len() <= size("lib.ts"), "{lib}");
    assert!(lib.len() - importers.len() + names.len() <= size("lib.ts"));
    assert!(lib.len() + names.len() > size("lib.ts"));

    // Room for both: the names, then the importers, as in the whole outline.
    let wide = outline_text(&repo, "wide.ts", None);
    assert!(
        wide.contains("shows the whole outline\nsymbol_ids: wide.ts::<name>\n")
            && wide.ends_with(&format!(
                "  - name: wide; kind: function; lines: 3-3{importers}"
            )),
        "{wide}"
    );
    assert!(wide.len() <= size("wide.ts"), "{wide}");
}

#[test]
fn read_code_is_budgeted_and_clips_long_lines() {
    let repo = TempRepo::new(
        "minified",
        &[("min.js", format!("var a = {};\n", "1+".repeat(250_000)))],
    );
    let (ok, text) = tool_text_in(
        &repo.0,
        "read_code",
        json!({ "file": "min.js", "token_budget": 200 }),
    );
    assert!(ok, "{text}");
    assert!(text.len() <= 600, "{} bytes", text.len());
    assert!(text.contains("…[+"), "{text}");
}

#[test]
fn text_and_json_formats() {
    let (ok, text) = tool_text("get_symbol", json!({ "id": "UserService::create" }));
    assert!(ok, "{text}");
    assert!(
        text.starts_with("id: py/app/services/users.py::UserService::create\n"),
        "{text}"
    );
    assert!(
        text.contains("  calls:\n    - id: py/app/models.py::User\n      call_sites: [7]\n"),
        "{text}"
    );
    assert!(text.contains("code: |\n      6 |     def create"), "{text}");

    let (ok, json_text) = tool_text(
        "get_symbol",
        json!({ "id": "UserService::create", "format": "json" }),
    );
    assert!(ok);
    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(v["kind"], "method");

    let (ok, text) = tool_text("graph_overview", json!({ "format": "xml" }));
    assert!(
        !ok && text.contains("format must be text or json"),
        "{text}"
    );

    let (ok, text) = tool_text(
        "read_code",
        json!({ "file": "py/app/models.py", "start_line": 1, "end_line": 2 }),
    );
    assert!(
        ok && text.starts_with("py/app/models.py\n    1 | class Base:"),
        "{text}"
    );
}

#[test]
fn tool_takes_the_path_positionally_or_as_a_flag() {
    let run = |args: &[&std::ffi::OsStr]| -> (Option<i32>, String) {
        let out = codenav().arg("tool").args(args).output().unwrap();
        let text = if out.status.success() {
            &out.stdout
        } else {
            &out.stderr
        };
        (
            out.status.code(),
            String::from_utf8_lossy(text).into_owned(),
        )
    };
    let f = fixture().as_os_str();
    // Not `graph_overview`: it says when the index was built, and another test may build the
    // one of the shared fixture again between two runs.
    let name: &std::ffi::OsStr = "module_graph".as_ref();
    let empty: &std::ffi::OsStr = "{}".as_ref();
    let flag: &std::ffi::OsStr = "--path".as_ref();
    let positional = run(&[name, empty, f]);
    assert_eq!(positional.0, Some(0), "{}", positional.1);
    assert_eq!(run(&[name, empty, flag, f]), positional);
    assert_eq!(run(&[name, flag, f]), positional);
    // Without JSON, a single extra argument is the path, as for `index PATH`.
    assert_eq!(run(&[name, f]), positional);

    // Both at once is a usage error.
    assert_eq!(run(&[name, empty, f, flag, f]).0, Some(2));

    // Bad arguments fail before indexing anything.
    let dir = TempRepo::new("toolargs", &[("a.py", "def f():\n    pass\n".into())]);
    let d = dir.0.as_os_str();
    for bad in ["[1]", "{oops"] {
        let (code, text) = run(&[name, bad.as_ref(), d]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("must be a JSON object"), "{text}");
    }
    assert!(!dir.0.join(".codenav").exists(), "nothing was indexed");
}

/// Sends JSON-RPC requests to `codenav serve` on the fixture and returns the responses.
fn mcp_session(requests: &[Value]) -> Vec<Value> {
    let mut child = codenav()
        .arg("serve")
        .arg(fixture())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        for r in requests {
            writeln!(stdin, "{r}").unwrap();
        }
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Text of a tool called through `codenav serve`, and whether it succeeded.
fn mcp_tool(name: &str, args: &Value) -> (bool, String) {
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": name, "arguments": args } });
    let result = mcp_session(&[call])[0]["result"].clone();
    let text = result["content"][0]["text"].as_str().unwrap().to_string();
    (result["isError"] == false, text)
}

const SERVICE: &str = "web/src/lib/api.ts";

#[test]
fn a_target_is_accepted_under_the_names_other_tools_give_it() {
    let file = |key: &str| json!({ key: SERVICE });
    let lines = |key: &str| json!({ key: SERVICE, "start_line": 1, "end_line": 2 });
    for (tool, given, documented) in [
        ("impact_analysis", file("path"), file("id")),
        ("tests_for", file("path"), file("id")),
        (
            "get_symbol",
            json!({ "name": "UserService" }),
            json!({ "id": "UserService" }),
        ),
        ("get_neighbors", file("file"), file("id")),
        ("get_community", file("symbol"), file("id")),
        ("read_code", lines("path"), lines("file")),
        ("file_outline", file("file"), file("path")),
    ] {
        let expected = tool_text(tool, documented);
        assert!(expected.0, "{tool}: {}", expected.1);
        assert_eq!(tool_text(tool, given.clone()), expected, "{tool}");
        let (ok, text) = mcp_tool(tool, &given);
        assert_eq!(
            (ok, text.trim_end()),
            (true, expected.1.trim_end()),
            "{tool}"
        );
    }
}

#[test]
fn a_target_given_twice_is_the_documented_one_or_an_error() {
    let lines = json!({ "file": SERVICE, "end_line": 2 });
    let mut both = lines.clone();
    both["path"] = json!("other.ts");
    let (ok, text) = tool_text("read_code", both);
    assert!(ok, "{text}");
    assert_eq!(
        text,
        format!(
            "note: `path` ignored: `file` is given\n{}",
            tool_text("read_code", lines).1
        )
    );

    let args = json!({ "path": SERVICE, "symbol": "UserService" });
    for (ok, text) in [
        tool_text("get_symbol", args.clone()),
        mcp_tool("get_symbol", &args),
    ] {
        assert!(
            !ok && text.contains("`path`") && text.contains("`symbol`"),
            "{text}"
        );
        assert!(text.contains("pass only `id`"), "{text}");
    }
}

#[test]
fn a_missing_target_names_the_unknown_arguments_received() {
    for (tool, args, message) in [
        (
            "get_symbol",
            json!({ "target": "x", "depth": 1 }),
            "missing required argument `id` (got `target`, `depth`)",
        ),
        (
            "impact_analysis",
            json!({ "depth": 1 }),
            "missing required argument `id`",
        ),
        (
            "explore",
            json!({ "query": "helper", "seeds": [] }),
            "missing required argument `question` (got `query`)",
        ),
        ("explore", json!({}), "missing required argument `question`"),
        (
            "find_paths",
            json!({ "source": "a", "to": "b" }),
            "missing required argument `from` (got `source`)",
        ),
        (
            "find_usages",
            json!({ "symbol": "x" }),
            "pass `name`, or a field as `of` (got `symbol`)",
        ),
        (
            "get_community",
            json!({ "number": 1 }),
            "pass `id` (a node in the community) or `community` (its number) (got `number`)",
        ),
    ] {
        assert_eq!(mcp_tool(tool, &args), (false, message.to_string()));
        let (ok, text) = tool_text(tool, args);
        assert!(!ok && text.contains(message), "{tool}: {text}");
    }
}

/// A valid call of every tool.
fn tool_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("graph_overview", json!({ "top": 3 })),
        ("module_graph", json!({ "depth": 2 })),
        ("get_community", json!({ "path": SERVICE })),
        ("explore", json!({ "seeds": ["UserService"] })),
        ("search_symbols", json!({ "query": "UserService" })),
        ("find_usages", json!({ "name": "id" })),
        ("get_symbol", json!({ "symbol": "UserService" })),
        ("get_neighbors", json!({ "id": "UserService" })),
        (
            "find_paths",
            json!({ "from": "UserService", "to": SERVICE }),
        ),
        ("file_outline", json!({ "file": SERVICE })),
        ("list_projects", json!({})),
        ("diff_impact", json!({ "path": "web" })),
        ("insights", json!({ "top": 2 })),
        (
            "tests_for",
            json!({ "id": SERVICE, "min_confidence": "exact" }),
        ),
        ("find_cycles", json!({ "level": "file" })),
        ("audit_edges", json!({ "path": "web" })),
        (
            "impact_analysis",
            json!({ "id": SERVICE, "min_confidence": "exact" }),
        ),
        ("read_code", json!({ "file": SERVICE, "end_line": 3 })),
        ("reindex", json!({})),
    ]
}

#[test]
fn unknown_arguments_are_noted_first_by_every_tool() {
    let request = |id: usize, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let mut requests = vec![request(0, "tools/list", json!({}))];
    let calls = tool_calls();
    for (tool, args) in &calls {
        let mut plain = args.clone();
        plain["token_budget"] = json!(4000);
        let mut noted = plain.clone();
        noted["dept"] = json!(3);
        noted["kind"] = json!("x");
        let mut as_json = noted.clone();
        as_json["format"] = json!("json");
        for args in [plain, noted, as_json] {
            let params = json!({ "name": tool, "arguments": args });
            requests.push(request(requests.len(), "tools/call", params));
        }
    }
    let answers = mcp_session(&requests);
    let listed = answers[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(listed.len(), calls.len(), "a tool is not tried");

    let note = "unknown and ignored: `dept`, `kind`";
    for (answers, (tool, _)) in answers[1..].chunks(3).zip(&calls) {
        let text = |i: usize| answers[i]["result"]["content"][0]["text"].as_str().unwrap();
        let ok = |i: usize| answers[i]["result"]["isError"] == false;
        assert!(ok(0) && ok(1), "{tool}: {} {}", text(0), text(1));
        assert!(!text(0).contains("unknown and"), "{tool}: {}", text(0));
        let first = format!("note: {note}\n");
        assert!(text(1).starts_with(&first), "{tool}: {}", text(1));
        if !matches!(*tool, "explore" | "read_code") {
            let v: Value = serde_json::from_str(text(2)).unwrap();
            let noted = v["note"].as_str().unwrap_or_default();
            assert!(noted.starts_with(note), "{tool}: {v}");
        }
    }

    // The same from the command line, after where the symbol was found.
    let args = json!({ "id": "web/src/gone.ts::UserService", "dept": 1 });
    let (ok, text) = tool_text("get_symbol", args);
    let first = text.lines().next().unwrap();
    assert!(ok && first.starts_with("note: resolved to "), "{text}");
    assert!(first.ends_with("; unknown and ignored: `dept`"), "{text}");
}

#[test]
fn mcp_resources_and_prompts() {
    let lines = mcp_session(&[
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"resources/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"codenav://overview"}}),
        json!({"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"codenav://insights"}}),
        json!({"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"codenav://nope"}}),
        json!({"jsonrpc":"2.0","id":6,"method":"prompts/list"}),
        json!({"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"architecture-review","arguments":{"focus":"py/app"}}}),
        json!({"jsonrpc":"2.0","id":8,"method":"prompts/get","params":{"name":"other"}}),
    ]);
    let caps = &lines[0]["result"]["capabilities"];
    assert!(
        caps["resources"].is_object() && caps["prompts"].is_object(),
        "{caps}"
    );

    let resources = lines[1]["result"]["resources"].as_array().unwrap();
    let uris: Vec<&str> = resources
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    for uri in [
        "codenav://overview",
        "codenav://modules",
        "codenav://insights",
        "codenav://cycles",
        "codenav://audit",
    ] {
        assert!(uris.contains(&uri), "{uris:?}");
    }

    // Every listed resource can be read; the overview carries the index state.
    let overview = &lines[2]["result"]["contents"][0];
    assert_eq!(overview["uri"], "codenav://overview");
    assert!(
        overview["text"].as_str().unwrap().contains("index:"),
        "{overview}"
    );
    let insights = lines[3]["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(insights.contains("suggested_questions"), "{insights}");
    assert_eq!(lines[4]["error"]["code"], -32002, "{}", lines[4]);

    let prompts = lines[5]["result"]["prompts"].as_array().unwrap();
    assert_eq!(prompts[0]["name"], "architecture-review");
    let text = lines[6]["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(
        text.contains("`py/app`") && text.contains("find_cycles"),
        "{text}"
    );
    assert_eq!(lines[7]["error"]["code"], -32602, "{}", lines[7]);

    // Invalid parameters are errors, not silent defaults; backticks don't break the prompt.
    let lines = mcp_session(&[
        json!({"jsonrpc":"2.0","id":1,"method":"resources/read","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"prompts/get","params":{"name":"architecture-review","arguments":{"focus":42}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"architecture-review","arguments":{"focus":"a`b"}}}),
    ]);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["error"]["code"], -32602, "{}", lines[0]);
    assert_eq!(lines[1]["error"]["code"], -32602, "{}", lines[1]);
    let text = lines[2]["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("`ab`"), "{text}");

    // The other resources read without errors too.
    let reads: Vec<Value> = uris
        .iter()
        .enumerate()
        .map(|(i, uri)| json!({"jsonrpc":"2.0","id":i,"method":"resources/read","params":{"uri":uri}}))
        .collect();
    let responses = mcp_session(&reads);
    assert_eq!(responses.len(), uris.len());
    for r in responses {
        assert!(
            r.get("error").is_none() && r["result"]["contents"][0]["text"].is_string(),
            "{r}"
        );
    }
}

#[test]
fn mcp_stdio_handshake() {
    let mut child = codenav()
        .arg("serve")
        .arg(fixture())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_symbols","arguments":{"query":"ItemStore"}}}),
    ];
    {
        let stdin = child.stdin.as_mut().unwrap();
        for r in &requests {
            writeln!(stdin, "{r}").unwrap();
        }
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "notifications must not be answered");
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "codenav");
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "explore"));
    let get_symbol = tools.iter().find(|t| t["name"] == "get_symbol").unwrap();
    let props = &get_symbol["inputSchema"]["properties"];
    assert!(props["token_budget"].is_object() && props["format"].is_object());
    let text = lines[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("ios/Sources/App/Model.swift::ItemStore"),
        "{text}"
    );
}

/// The repository of the unknown-id checks: `isFixed` lives in `src/use.ts` only,
/// `load` in three files, and `src/types.ts` defines neither.
fn relocation_repo(name: &str) -> TempRepo {
    let load = "export function load() { return 1 }\n";
    TempRepo::new(
        name,
        &[
            (
                "src/types.ts",
                "export interface Machine { name: string; still: boolean }\n".into(),
            ),
            (
                "src/use.ts",
                "import { Machine } from \"./types\";\n\
                 export function isFixed(m: Machine) { return m.still === true }\n\
                 export function isFree(m: Machine) { return !isFixed(m) }\n"
                    .into(),
            ),
            (
                "src/use.test.ts",
                "import { isFixed } from \"./use\";\n\
                 test(\"fixed\", () => { isFixed({ name: \"a\", still: true }) })\n"
                    .into(),
            ),
            ("src/app/load.ts", load.into()),
            ("src/load.ts", load.into()),
            ("lib/deep/load.ts", load.into()),
        ],
    )
}

/// The id arguments of the tools that resolve a relocated name, for a node reference.
fn id_tools(id: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("get_symbol", json!({ "id": id })),
        ("get_neighbors", json!({ "id": id })),
        ("impact_analysis", json!({ "id": id })),
        ("tests_for", json!({ "id": id })),
        (
            "find_paths",
            json!({ "from": id, "to": "src/use.ts::isFree" }),
        ),
        (
            "find_paths",
            json!({ "from": "src/use.ts::isFree", "to": id }),
        ),
        ("get_community", json!({ "id": id })),
    ]
}

fn json_in(repo: &TempRepo, name: &str, mut args: Value) -> Value {
    args["format"] = json!("json");
    let (ok, text) = tool_text_in(&repo.0, name, args.clone());
    assert!(ok, "{name} {args}: {text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn an_id_with_the_wrong_file_resolves_with_a_note() {
    let repo = relocation_repo("relocated");
    let note = "resolved to src/use.ts::isFixed (not in src/types.ts)";

    // The issue's case: one call, the symbol and where it was found, first.
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "src/types.ts::isFixed" }),
    );
    assert!(ok, "{text}");
    assert!(
        text.starts_with(&format!("note: {note}\nid: src/use.ts::isFixed\n")),
        "{text}"
    );

    for (tool, args) in id_tools("src/types.ts::isFixed") {
        let wrong = json_in(&repo, tool, args.clone());
        assert_eq!(wrong["note"], note, "{tool}: {wrong}");
        assert_eq!(
            wrong.as_object().unwrap().keys().next().unwrap(),
            "note",
            "{tool}: the note comes first"
        );
        // Apart from the note, the answer is the one for the right id.
        let right = args.to_string().replace("src/types.ts", "src/use.ts");
        let right = json_in(&repo, tool, serde_json::from_str(&right).unwrap());
        let mut rest = wrong.clone();
        rest.as_object_mut().unwrap().shift_remove("note");
        assert_eq!(rest, right, "{tool}");
    }

    // Both ends of a path, each with its note.
    let paths = json_in(
        &repo,
        "find_paths",
        json!({ "from": "src/types.ts::isFree", "to": "src/gone.ts::isFixed" }),
    );
    assert_eq!(
        paths["note"],
        "resolved to src/use.ts::isFree (not in src/types.ts); \
         resolved to src/use.ts::isFixed (not in src/gone.ts)",
        "{paths}"
    );
    assert_eq!(paths["paths"].as_array().unwrap().len(), 1, "{paths}");
}

/// `shared` of `src/core.ts` called from forty files: answers about it exceed a small
/// budget. `src/types.ts` does not define it.
fn crowded_repo(name: &str) -> TempRepo {
    let mut files = vec![
        (
            "src/types.ts".to_string(),
            "export type Id = string\n".to_string(),
        ),
        (
            "src/core.ts".to_string(),
            "export function shared() { return 1 }\n".to_string(),
        ),
    ];
    for i in 0..40 {
        files.push((
            format!("src/area{}/caller{i}.ts", i % 4),
            format!(
                "import {{ shared }} from \"../core\";\n\
                 export function caller{i}() {{ return shared() }}\n"
            ),
        ));
    }
    let files: Vec<(&str, String)> = files.iter().map(|(p, s)| (p.as_str(), s.clone())).collect();
    TempRepo::new(name, &files)
}

#[test]
fn a_cut_answer_keeps_the_resolution_note_first() {
    let repo = crowded_repo("relocated-cut");
    let note = "note: resolved to src/core.ts::shared (not in src/types.ts)";
    let cut = |tool: &str, id: &str| {
        let (ok, text) = tool_text_in(&repo.0, tool, json!({ "id": id, "token_budget": 300 }));
        assert!(ok, "{tool}: {text}");
        assert!(text.starts_with("[!] TRUNCATED: showing"), "{tool}: {text}");
        text
    };

    // With and without a summary for long answers: the note is the first line shown.
    for tool in ["impact_analysis", "get_neighbors", "get_symbol"] {
        let text = cut(tool, "src/types.ts::shared");
        assert_eq!(text.lines().nth(1), Some(note), "{tool}: {text}");
    }

    // The summary keeps its own note and its data: the answer for the right id, after
    // the resolution note.
    let wrong = cut("impact_analysis", "src/types.ts::shared");
    let right = cut("impact_analysis", "src/core.ts::shared");
    let shown = |text: &str| text.lines().skip(1).map(str::to_string).collect::<Vec<_>>();
    let (wrong, right) = (shown(&wrong), shown(&right));
    assert!(wrong[1].starts_with("target:"), "{wrong:?}");
    assert!(
        wrong.iter().any(|l| l.starts_with("note: summary first")),
        "{wrong:?}"
    );
    assert!(wrong.len() > 5, "{wrong:?}");
    // The same lines as the right id, as far as the budget goes after the note.
    assert_eq!(wrong[1..], right[..wrong.len() - 1], "{wrong:?}\n{right:?}");
}

#[test]
fn an_owner_that_is_not_a_file_is_suggested_not_resolved() {
    let repo = TempRepo::new(
        "relocated-owner",
        &[(
            "src/server.ts",
            "export class Server {\n  run() { return 1 }\n}\n".into(),
        )],
    );
    for (tool, args) in id_tools("Client::run") {
        // The other end of a path does not exist here: the unknown id fails first or alone.
        let (ok, text) = tool_text_in(&repo.0, tool, args);
        assert!(!ok, "{tool}: {text}");
        if tool != "find_paths" {
            assert!(
                text.contains(
                    "no node matches `Client::run`; did you mean: src/server.ts::Server::run"
                ),
                "{tool}: {text}"
            );
        }
    }
    // The member without its owner, in the file given, still resolves.
    let v = json_in(&repo, "get_symbol", json!({ "id": "src/server.ts::run" }));
    assert_eq!(v["note"], "resolved to src/server.ts::Server::run", "{v}");
    assert_eq!(v["id"], "src/server.ts::Server::run", "{v}");
}

/// `Which` is a type of `src/a.ts`; `src/c.ts` uses it for a field called `which`.
#[test]
fn an_id_in_the_case_given_is_not_a_field_in_another_case() {
    let repo = TempRepo::new(
        "relocated-case",
        &[
            (
                "src/a.ts",
                "export type Which = \"missing\" | \"fix\" | \"all\";\n".into(),
            ),
            (
                "src/c.ts",
                "import { type Which } from \"./a\";\n\n\
                 export type Options = { which: Which; note?: string };\n"
                    .into(),
            ),
        ],
    );
    for (id, node, note) in [
        (
            "src/c.ts::Which",
            "src/a.ts::Which",
            "resolved to src/a.ts::Which (not in src/c.ts)",
        ),
        (
            "src/c.ts::which",
            "src/c.ts::Options::which",
            "resolved to src/c.ts::Options::which",
        ),
        (
            "src/c.ts::WHICH",
            "src/a.ts::Which",
            "resolved to src/a.ts::Which (not in src/c.ts; its name differs in case)",
        ),
    ] {
        let v = json_in(&repo, "get_symbol", json!({ "id": id }));
        assert_eq!((&v["id"], &v["note"]), (&json!(node), &json!(note)), "{v}");
    }
}

#[test]
fn fields_of_other_files_do_not_hide_a_symbol_in_another_case() {
    let field = |ty: &str, name: &str| format!("export type {ty} = {{ {name}: number }};\n");
    let config = "export class Config { x = 1; }\n".to_string();
    let user = "import { Config } from \"./a\";\n\
                export function run(c: Config) { return c; }\n"
        .to_string();
    let own = (
        "hidden-own",
        vec![
            ("src/c.ts", "export function Load() { return 1; }\n".into()),
            ("src/d.ts", field("Opts", "load")),
        ],
        "src/c.ts::load",
        "resolved to src/c.ts::Load (its name differs in case)",
    );
    let elsewhere = "resolved to src/a.ts::Config (not in src/d.ts; its name differs in case)";
    let one_field = (
        "hidden-by-one",
        vec![
            ("src/a.ts", config.clone()),
            ("src/b.ts", field("B", "config")),
            ("src/d.ts", user.clone()),
        ],
        "src/d.ts::config",
        elsewhere,
    );
    let two_fields = (
        "hidden-by-two",
        vec![
            ("src/a.ts", config),
            ("src/b.ts", field("B", "config")),
            ("src/c.ts", field("C", "config")),
            ("src/d.ts", user),
        ],
        "src/d.ts::config",
        elsewhere,
    );
    for (name, files, id, note) in [own, one_field, two_fields] {
        let repo = TempRepo::new(name, &files);
        let v = json_in(&repo, "get_symbol", json!({ "id": id }));
        assert_eq!(v["note"], note, "{name}: {v}");
    }
}

#[test]
fn notes_do_not_deny_the_file_the_symbol_is_in() {
    let repo = relocation_repo("relocated-tail");
    for id in ["use.ts::isFixed", "::isFixed"] {
        let v = json_in(&repo, "get_symbol", json!({ "id": id }));
        assert_eq!(v["note"], "resolved to src/use.ts::isFixed", "{id}: {v}");
    }
}

#[test]
fn an_id_without_a_name_is_refused_as_malformed() {
    let repo = relocation_repo("malformed");
    for (tool, args) in id_tools("src/types.ts::") {
        let (ok, text) = tool_text_in(&repo.0, tool, args);
        assert!(!ok, "{tool}: {text}");
        assert!(
            text.contains("malformed id `src/types.ts::`: no name after `::`"),
            "{tool}: {text}"
        );
        assert!(!text.contains("closest names"), "{tool}: {text}");
    }
}

#[test]
fn right_ids_and_bare_names_resolve_without_a_note() {
    let repo = relocation_repo("unrelocated");
    for id in ["src/use.ts::isFixed", "isFixed"] {
        for (tool, args) in id_tools(id) {
            let v = json_in(&repo, tool, args);
            assert!(v.get("note").is_none(), "{tool} {id}: {v}");
        }
    }
    let (ok, text) = tool_text_in(&repo.0, "get_symbol", json!({ "id": "load" }));
    assert!(
        !ok && text.contains("`load` is ambiguous (3 matches)"),
        "{text}"
    );
}

#[test]
fn an_id_with_several_namesakes_lists_them_nearest_first() {
    let repo = relocation_repo("namesakes");
    for (tool, args) in id_tools("src/app/types.ts::load") {
        let (ok, text) = tool_text_in(&repo.0, tool, args);
        assert!(!ok, "{tool}: {text}");
        assert!(
            text.contains(
                "no node matches `src/app/types.ts::load`; did you mean:\n\
                 src/app/load.ts::load\nsrc/load.ts::load\nlib/deep/load.ts::load"
            ),
            "{tool}: {text}"
        );
    }
}

#[test]
fn an_id_with_several_namesakes_resolves_to_the_one_the_file_uses() {
    let create = |arg: &str| format!("export function createStyle({arg}) {{ return 1 }}\n");
    let repo = TempRepo::new(
        "namesake-used",
        &[
            ("src/a.ts", create("name: string")),
            ("src/b.ts", create("id: number")),
            (
                "src/c.ts",
                "import { createStyle } from \"./a\";\n\n\
                 export function run() {\n  return createStyle(\"x\");\n}\n"
                    .into(),
            ),
            ("src/d.ts", "export const other = 1;\n".into()),
        ],
    );
    let paths = json!({ "from": "src/c.ts::run", "to": "src/c.ts::createStyle" });
    let others = id_tools("src/c.ts::createStyle").into_iter();
    for (tool, args) in others
        .filter(|(tool, _)| *tool != "find_paths")
        .chain([("find_paths", paths)])
    {
        let v = json_in(&repo, tool, args);
        // tests_for adds that no test was found.
        let note = v["note"].as_str().unwrap_or_default();
        assert_eq!(
            note.split("; ").next(),
            Some("resolved to src/a.ts::createStyle (not in src/c.ts)"),
            "{tool}: {v}"
        );
    }
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "src/d.ts::createStyle" }),
    );
    assert!(
        !ok && text.contains("did you mean:\nsrc/a.ts::createStyle\nsrc/b.ts::createStyle"),
        "{text}"
    );
}

#[test]
fn an_id_missing_from_its_file_lists_the_closest_names() {
    let repo = relocation_repo("closest");
    for (tool, args) in id_tools("src/use.ts::isFixd") {
        let (ok, text) = tool_text_in(&repo.0, tool, args);
        assert!(!ok, "{tool}: {text}");
        assert!(
            text.contains(
                "`src/use.ts` has no symbol `isFixd`; closest names there: isFixed, isFree"
            ),
            "{tool}: {text}"
        );
    }
    let (ok, text) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "src/gone.ts::nothing" }),
    );
    assert!(
        !ok && text.contains("no node matches `src/gone.ts::nothing`; use search_symbols"),
        "{text}"
    );
}

#[test]
fn tools_without_a_note_name_the_relocated_symbol() {
    let repo = relocation_repo("strict");
    let (ok, text) = tool_text_in(
        &repo.0,
        "file_outline",
        json!({ "path": "src/types.ts::isFixed" }),
    );
    assert!(!ok, "{text}");
    assert!(
        text.contains("no node matches `src/types.ts::isFixed`; did you mean: src/use.ts::isFixed"),
        "{text}"
    );
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "seeds": ["src/types.ts::isFixed", "src/use.ts::isFree"] }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("did you mean: src/use.ts::isFixed"), "{text}");
}

/// The repository of issue #66, plus a file using a `still` that is not `Machine`'s.
fn usages_repo(name: &str) -> TempRepo {
    TempRepo::new(
        name,
        &[
            (
                "src/types.ts",
                "export interface Machine { name: string; still: boolean }\n\
                 export const SHEETS = { pullup_bar: \"bar.png\", bench: \"bench.png\" };\n"
                    .into(),
            ),
            (
                "src/use.ts",
                "import { Machine, SHEETS } from \"./types\";\n\
                 export function isFixed(m: Machine) { return m.still === true; }\n\
                 export function barSheet() { return SHEETS.pullup_bar; }\n\
                 export function build(): Machine { return { name: \"leg press\", still: true }; }\n"
                    .into(),
            ),
            (
                "src/water.ts",
                "export function calm(w: { still: boolean }) {\n  const { still } = w;\n  return still ? \"still\" : \"waves\";\n}\n"
                    .into(),
            ),
        ],
    )
}

#[test]
fn find_usages_groups_member_uses_by_symbol() {
    let repo = usages_repo("usages");
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "still" }));
    assert!(ok, "{text}");
    assert_eq!(
        text.trim_end(),
        "name: still\n\
         usages:\n  \
           - in: src/use.ts::isFixed; kind: read; lines: 2; of: Machine; confidence: inferred\n  \
           - in: src/use.ts::build; kind: write (object literal); lines: 4; of: Machine; confidence: inferred\n  \
           - in: src/water.ts::calm; kind: read (destructuring); lines: 2\n  \
           - in: src/water.ts::calm; kind: string; lines: 3\n\
         declared_in:\n  \
           - in: src/types.ts::Machine; lines: 1\n  \
           - in: src/water.ts::calm; lines: 1"
    );
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "pullup_bar" }));
    assert!(ok, "{text}");
    assert!(
        text.contains("usages:\n  - in: src/use.ts::barSheet; kind: read; lines: 3; of: SHEETS\n")
            && text.ends_with("declared_in:\n  - in: src/types.ts::SHEETS; lines: 2\n"),
        "{text}"
    );
}

#[test]
fn find_usages_of_an_owner_lists_the_uses_linked_to_its_field() {
    let repo = usages_repo("usages-of");
    let expected = |of: &str| {
        format!(
            "name: still\n\
             of: {of}\n\
             note: files that do not reference src/types.ts::Machine were not searched: call \
             without `of` for the uses there\n\
             usages:\n  \
               - in: src/use.ts::isFixed; kind: read; lines: 2; confidence: inferred\n  \
               - in: src/use.ts::build; kind: write; lines: 4; confidence: inferred\n\
             declared_in:\n  \
               - in: src/types.ts::Machine; lines: 1\n"
        )
    };
    let machine = "src/types.ts::Machine";
    let still = "src/types.ts::Machine::still";
    for (args, of) in [
        (json!({ "name": "still", "of": "Machine" }), machine),
        (json!({ "name": "still", "of": still }), still),
        (json!({ "of": still }), still),
    ] {
        let (ok, text) = tool_text_in(&repo.0, "find_usages", args);
        assert!(ok, "{text}");
        assert_eq!(text, expected(of));
    }
    // Without a name, `of` must be a field.
    for args in [json!({ "of": "Machine" }), json!({})] {
        let (ok, text) = tool_text_in(&repo.0, "find_usages", args);
        assert!(!ok, "{text}");
        assert!(text.contains("pass `name`, or a field as `of`"), "{text}");
    }
}

#[test]
fn find_usages_of_a_name_the_owner_lacks_searches_the_files_that_reference_it() {
    let repo = usages_repo("usages-of-other");
    // An owner named in the wrong file resolves, with the note first.
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "pullup_bar", "of": "src/use.ts::SHEETS" }),
    );
    assert!(ok, "{text}");
    assert!(text.starts_with("note: "), "{text}");
    assert!(text.contains("src/types.ts::SHEETS"), "{text}");
    // A name the owner does not declare: said, with the uses in the referencing files.
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "name", "of": "SHEETS", "format": "json" }),
    );
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["note"],
        "\"name\" is not a field of src/types.ts::SHEETS in the graph: these are uses of the name in the files that reference it; \
         the other files were not searched: call without `of` for the uses there"
    );
    assert_eq!(
        v["usages"],
        json!([{
            "in": "src/use.ts::build",
            "kind": "write (object literal)",
            "lines": "4",
            "of": "Machine",
            "confidence": "inferred"
        }])
    );
    // The fields of inline types are not in the graph either.
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "still", "of": "calm" }),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("note: \"still\" is not a field of src/water.ts::calm in the graph")
            && text.contains("src/water.ts::calm; kind: read (destructuring); lines: 2")
            && text.contains("declared_in:\n  - in: src/water.ts::calm; lines: 1")
            && !text.contains("isFixed"),
        "{text}"
    );
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "nowhere" }));
    assert!(ok, "{text}");
    assert!(
        text.contains("note: \"nowhere\" is not used as a member, key or string in JS/TS, Python and Rust files\nusages: []"),
        "{text}"
    );
}

#[test]
fn find_usages_in_python_and_rust() {
    let repo = TempRepo::new(
        "usages-py-rs",
        &[
            (
                "m.py",
                "class Config:\n    still: bool = False\n\n    def load(self, raw):\n        self.still = raw[\"still\"]\n        return dict(still=self.still)\n\n\
                 def dump(c):\n    return {\"still\": c.still}\n"
                    .into(),
            ),
            (
                "lib.rs",
                "pub struct Pose { pub still: bool }\n\nimpl Pose {\n    pub fn new() -> Pose { Pose { still: true } }\n    pub fn moving(&self) -> bool { !self.still }\n}\n"
                    .into(),
            ),
        ],
    );
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "still" }));
    assert!(ok, "{text}");
    assert_eq!(
        text.trim_end(),
        "name: still\n\
         usages:\n  \
           - in: lib.rs::Pose::new; kind: write (struct literal); lines: 4; of: Pose; confidence: inferred\n  \
           - in: lib.rs::Pose::moving; kind: read; lines: 5; of: Pose\n  \
           - in: m.py::Config::load; kind: write; lines: 5; of: Config\n  \
           - in: m.py::Config::load; kind: read; lines: 5\n  \
           - in: m.py::Config::load; kind: keyword argument; lines: 6\n  \
           - in: m.py::Config::load; kind: read; lines: 6; of: Config\n  \
           - in: m.py::dump; kind: write (dict literal); lines: 9\n  \
           - in: m.py::dump; kind: read; lines: 9\n\
         declared_in:\n  \
           - in: lib.rs::Pose; lines: 1\n  \
           - in: m.py::Config; lines: 2"
    );
}

#[test]
fn find_usages_lists_at_most_limit_groups() {
    let src: String = (0..5)
        .map(|i| format!("export function f{i}(o: any) {{ return o.still; }}\n"))
        .collect();
    let repo = TempRepo::new("usages-limit", &[("a.ts", src)]);
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "still", "limit": 2, "format": "json" }),
    );
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["usages"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(
        v["note"],
        "showing 2 of 5 usage groups: raise limit for more, or pass `of` to narrow"
    );
}

/// `Machine` declaring `still`, and `n` functions reading it.
fn machine_users_repo(name: &str, n: usize) -> TempRepo {
    let src: String =
        std::iter::once("export interface Machine { still: boolean }\n".to_string())
            .chain((0..n).map(|i| {
                format!("export function useMachine{i}(m: Machine) {{ return m.still; }}\n")
            }))
            .collect();
    TempRepo::new(name, &[("a.ts", src)])
}

#[test]
fn find_usages_with_of_does_not_suggest_it() {
    let repo = machine_users_repo("usages-limit-of", 5);
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "still", "of": "Machine", "limit": 2, "format": "json" }),
    );
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    let note = v["note"].as_str().unwrap();
    assert!(
        note.ends_with("; showing 2 of 5 usage groups: raise limit for more"),
        "{note}"
    );

    let repo = machine_users_repo("usages-cut-of", 200);
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "still", "of": "Machine", "token_budget": 1000 }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("would show all; or lower limit"), "{text}");
    assert!(!text.contains("pass `of`"), "{text}");
}

/// A name declared by many types: `n` interfaces declaring `id`, and `n` functions using it.
fn many_declarations_repo(name: &str, n: usize) -> TempRepo {
    let types: String = (0..n)
        .map(|i| format!("export interface Record{i} {{ id: string }}\n"))
        .collect();
    let uses: String = (0..n)
        .map(|i| format!("export function readRecord{i}(r: any) {{ return r.id; }}\n"))
        .collect();
    TempRepo::new(name, &[("a_types.ts", types), ("b_uses.ts", uses)])
}

#[test]
fn find_usages_limits_declarations_too() {
    let repo = many_declarations_repo("usages-limit-declared", 3);
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "id", "limit": 2, "format": "json" }),
    );
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["usages"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["declared_in"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(
        v["note"],
        "showing 2 of 3 usage groups and 2 of 3 declaring symbols: raise limit for more, or pass `of` to narrow"
    );
}

#[test]
fn a_cut_find_usages_drops_declarations_before_usages() {
    let repo = many_declarations_repo("usages-cut", 60);
    let (ok, text) = tool_text_in(
        &repo.0,
        "find_usages",
        json!({ "name": "id", "token_budget": 1000 }),
    );
    assert!(ok, "{text}");
    assert!(text.contains("), declared_in."), "{text}");
    assert!(!text.contains("declared_in:"), "{text}");
    assert!(
        text.contains("would show all; or lower limit, or pass `of` to narrow"),
        "{text}"
    );
    assert!(
        text.contains("usages:\n  - in: b_uses.ts::readRecord0; kind: read; lines: 1\n"),
        "{text}"
    );
}

/// Two functions called `far`: one imported directly, through a barrel and by default, and
/// called several times on one line; one used by nobody.
fn far_repo(name: &str) -> TempRepo {
    TempRepo::new(
        name,
        &[
            (
                "s/sel.ts",
                "export function far(a) { return a; }\nexport default far;\n".into(),
            ),
            ("s/index.ts", "export * from \"./sel\";\n".into()),
            (
                "s/a.ts",
                "import { far } from \"./sel\";\n// far is not used here\n\
                 export function a() { return far(3) + far(4); }\n"
                    .into(),
            ),
            (
                "s/b.ts",
                "import {\n  far,\n} from \"./index\";\nexport function b(list) {\n  \
                 return list\n    .concat(far(1));\n}\n"
                    .into(),
            ),
            (
                "s/sel.test.ts",
                "import far from \"./sel\";\ntest(\"far\", () => { far(1); });\n".into(),
            ),
            ("t/other.ts", "export function far() {}\n".into()),
        ],
    )
}

#[test]
fn find_usages_lists_apart_the_uses_of_symbols_with_the_name() {
    let repo = far_repo("usages-symbols");
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "far" }));
    assert!(ok, "{text}");
    // The name is a string in the test, and each function is listed with its id.
    assert_eq!(
        text.trim_end(),
        "name: far\n\
         note: no uses found of 1 of the 2 symbols called \"far\", but the graph does not link \
         every use (Swift functions passed as values, variables of a Python module, types in \
         Rust macros): check with grep\n\
         usages:\n  \
           - in: s/sel.test.ts; kind: string; lines: 2\n\
         symbols:\n  \
           - id: s/sel.ts::far\n    \
             kind: function\n    \
             uses:\n      \
               - in: s/a.ts; kind: import; lines: 1\n      \
               - in: s/a.ts::a; kind: call; lines: 3\n      \
               - in: s/b.ts; kind: import; lines: 2\n      \
               - in: s/b.ts::b; kind: call; lines: 6\n      \
               - in: s/sel.test.ts; kind: import; lines: 1; confidence: inferred\n      \
               - in: s/sel.test.ts; kind: call; lines: 2\n  \
           - id: t/other.ts::far\n    \
             kind: function\n    \
             uses: []"
    );
    // With `of`, only the symbols in it.
    let (_, v) = usages_in(&repo.0, json!({ "name": "far", "of": "t/other.ts" }));
    assert_eq!(
        v["symbols"],
        json!([{ "id": "t/other.ts::far", "kind": "function", "uses": [] }])
    );
}

/// `codenav uses` with `args` in `root`: its exit code and output.
fn uses_in(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = codenav()
        .arg("uses")
        .args(args)
        .arg("--path")
        .arg(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code(), text)
}

const FAR: &str = "s/sel.ts::far";

#[test]
fn uses_lists_the_lines_using_each_name() {
    let repo = far_repo("uses");
    // One line for two calls; no comment, re-export or namesake; a name not found does not
    // stop the others.
    let (code, text) = uses_in(&repo.0, &[FAR, "nowhere", "b"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(
        text,
        "s/sel.ts::far: 6 uses in 3 files\n\
         s/sel.ts:1: export function far(a) { return a; }  [definition]\n\
         s/a.ts:1: import { far } from \"./sel\";\n\
         s/a.ts:3: export function a() { return far(3) + far(4); }\n\
         s/b.ts:2: far,\n\
         s/b.ts:6: .concat(far(1));\n\
         s/sel.test.ts:1: import far from \"./sel\";  [inferred]\n\
         s/sel.test.ts:2: test(\"far\", () => { far(1); });\n\
         \n\
         no node matches `nowhere`; use search_symbols to find valid ids\n\
         \n\
         s/b.ts::b: no uses found\n\
         s/b.ts:4: export function b(list) {  [definition]\n\
         note: the graph does not link every use (Swift functions passed as values, \
         variables of a Python module, types in Rust macros): check with grep\n"
    );
    let (code, text) = uses_in(&repo.0, &[FAR, "--no-tests"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.starts_with("s/sel.ts::far: 4 uses in 2 files (2 in tests left out)\n")
            && !text.contains("sel.test.ts"),
        "{text}"
    );
}

#[test]
fn uses_says_what_the_limit_leaves_out() {
    let repo = far_repo("uses-limit");
    let (code, text) = uses_in(&repo.0, &[FAR, "--limit", "3"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(text.lines().count(), 6, "{text}");
    assert!(
        text.ends_with("s/b.ts:2: far,\n… 3 more uses in 2 files: --limit 6 shows all\n"),
        "{text}"
    );
    let (_, text) = uses_in(&repo.0, &[FAR, "--limit", "6"]);
    assert!(!text.contains("--limit"), "{text}");
}

#[test]
fn uses_fails_only_when_no_name_is_resolved() {
    let repo = far_repo("uses-exit");
    // Two functions called `far`: the candidates to choose from.
    let (code, text) = uses_in(&repo.0, &["far", "nowhere"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("`far` is ambiguous (2 matches)")
            && text.contains("\ns/sel.ts::far\n")
            && text.contains("\nt/other.ts::far\n")
            && text.contains("\nno node matches `nowhere`"),
        "{text}"
    );
    assert_eq!(uses_in(&repo.0, &["far", "b"]).0, Some(0));
    // No name at all is a usage error.
    assert_eq!(uses_in(&repo.0, &[]).0, Some(2));
}

#[test]
fn uses_of_a_field_are_its_reads_and_writes() {
    let repo = usages_repo("uses-field");
    // The only field that is a node: a name is enough. `calm` has a `still` of its own.
    let (code, text) = uses_in(&repo.0, &["still", "leg press"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(
        text,
        "src/types.ts::Machine::still: 2 uses in 1 file\n\
         src/types.ts:1: export interface Machine { name: string; still: boolean }  [definition]\n\
         src/use.ts:2: export function isFixed(m: Machine) { return m.still === true; }  [inferred]\n\
         src/use.ts:4: export function build(): Machine { return { name: \"leg press\", still: true }; }  [inferred]\n\
         \n\
         no node matches `leg press`; use search_symbols to find valid ids; \
         \"leg press\" is used as a member, key or string: see find_usages\n"
    );
}

#[test]
fn uses_of_a_field_count_those_with_no_known_owner() {
    let repo = TempRepo::new(
        "uses-unattributed",
        &[(
            "a.ts",
            "export interface Machine { still: boolean }\n\
             export function known(m: Machine) { return m.still; }\n\
             export function guess(v: any) { return v.still; }\n"
                .into(),
        )],
    );
    let (code, text) = uses_in(&repo.0, &["Machine::still"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.ends_with(
            "note: 1 use of \"still\" with no known owner, maybe of this field: \
             codenav tool find_usages '{\"of\":\"a.ts::Machine::still\"}'\n"
        ),
        "{text}"
    );
}

#[test]
fn uses_shows_the_line_with_the_name_and_shortens_long_ones() {
    let repo = TempRepo::new(
        "uses-lines",
        &[(
            "a.ts",
            format!(
                "export class Box {{\n  farFrom(n: number) {{ return this; }}\n  all() {{\n    \
                 return this\n      .farFrom(1);\n  }}\n}}\n\
                 export function long(b: Box) {{ return [{}b.farFrom(2)]; }}\n",
                "0, ".repeat(300)
            ),
        )],
    );
    let (code, text) = uses_in(&repo.0, &["Box::farFrom"]);
    assert_eq!(code, Some(0), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    // The call starts at the line of `this`.
    assert_eq!(lines[2], "a.ts:5: .farFrom(1);", "{text}");
    assert!(
        lines[3].starts_with("a.ts:8: …") && lines[3].contains("b.farFrom(2)]; }"),
        "{text}"
    );
    assert!(lines[3].len() < 200, "{text}");
}

#[test]
fn uses_left_out_are_not_missing_ones() {
    let repo = TempRepo::new(
        "uses-only-tests",
        &[
            ("a.ts", "export function far() {}\n".into()),
            (
                "a.test.ts",
                "import { far } from \"./a\";\ntest(\"x\", () => { far(); });\n".into(),
            ),
        ],
    );
    let (_, text) = uses_in(&repo.0, &["far", "--no-tests"]);
    assert_eq!(
        text,
        "a.ts::far: no uses found (2 in tests left out)\n\
         a.ts:1: export function far() {}  [definition]\n"
    );
}

#[test]
fn uses_lists_every_call_of_a_chain() {
    let repo = TempRepo::new(
        "uses-chain",
        &[(
            "a.ts",
            "export class Sum {\n  @log(\"add\")\n  add(n: number): Sum { return this; }\n}\n\
             export function u(q: Sum) {\n  q\n    // add the first\n    .add(1)\n    \
             .add(2)\n    .add(3);\n}\n"
                .into(),
        )],
    );
    let (_, text) = uses_in(&repo.0, &["Sum::add"]);
    assert_eq!(
        text,
        "a.ts::Sum::add: 3 uses in 1 file\n\
         a.ts:3: add(n: number): Sum { return this; }  [definition]\n\
         a.ts:8: .add(1)  [inferred]\n\
         a.ts:9: .add(2)  [inferred]\n\
         a.ts:10: .add(3);  [inferred]\n"
    );
    // The limit counts the lines listed.
    let (_, text) = uses_in(&repo.0, &["Sum::add", "--limit", "2"]);
    assert!(
        text.ends_with(
            "a.ts:9: .add(2)  [inferred]\n… 1 more use in 1 file: --limit 3 shows all\n"
        ),
        "{text}"
    );
}

#[test]
fn uses_shows_the_calls_of_an_alias() {
    let filler = "x".repeat(200);
    let long = format!("export const text = (s = '{filler}') => runA(s);\n");
    let repo = indexed(
        "uses-alias",
        &[
            ("a.ts", "export function run(s?: string): any {}\n"),
            ("b.ts", "export class Job { run() {} }\n"),
            (
                "p.ts",
                "import { run as runA } from './a';\nexport function page() {\n  runA()\n    .run();\n}\n",
            ),
            (
                "q.ts",
                &format!("import {{ run as runA }} from './a';\n{long}"),
            ),
        ],
    );
    let (_, text) = uses_in(&repo.0, &["a.ts::run"]);
    // `.run()` is of what `runA()` returns.
    assert!(text.starts_with("a.ts::run: 4 uses in 2 files\n"), "{text}");
    assert!(text.contains("\np.ts:3: runA()\n"), "{text}");
    assert!(
        text.contains("\nq.ts:2: …") && text.contains("x') => runA(s);\n"),
        "{text}"
    );
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "run" }));
    assert!(
        ok && text.contains("page") && text.contains("text"),
        "{text}"
    );
}

#[test]
fn uses_shows_the_calls_by_the_name_of_a_reexport_or_a_default_import() {
    let repo = indexed(
        "uses-renamed",
        &[
            ("a.ts", "export function run(): any {}\n"),
            ("b.ts", "export default function start(): any {}\n"),
            ("index.ts", "export { run as go } from './a';\n"),
            (
                "q.ts",
                "import { go } from './index';\nexport function q() {\n  go()\n    .then()\n    .run();\n}\n",
            ),
            (
                "d.ts",
                "import begin from './b';\nexport function d() {\n  begin()\n    .start();\n}\n",
            ),
        ],
    );
    let (_, text) = uses_in(&repo.0, &["a.ts::run", "b.ts::start"]);
    assert!(text.contains("\nq.ts:3: go()"), "{text}");
    assert!(text.contains("\nd.ts:3: begin()"), "{text}");
}

/// The lines `codenav uses` lists for `name`: `file:line`, without the definition.
fn use_lines(repo: &TempRepo, name: &str) -> Vec<String> {
    let (code, text) = uses_in(&repo.0, &[name]);
    assert_eq!(code, Some(0), "{text}");
    let uses = text.lines().skip(1).filter(|l| !l.contains("[definition]"));
    uses.map(|l| l.split(": ").next().unwrap().to_string())
        .filter(|l| l != "note")
        .collect()
}

#[test]
fn uses_tells_the_calls_of_a_function_from_the_members_with_its_name() {
    let run = "export function run(x?: any): any {}\nexport const q: any = 1;\n";
    let cases = [
        // The issue: by the name of a re-export, then by its own.
        (
            "import { go } from './index';",
            "go()\n    .then()\n    .run()",
            vec![3],
        ),
        (
            "import { run } from './b';",
            "run()\n    .then()\n    .run()",
            vec![3],
        ),
        // A member of a value, in the same expression.
        (
            "import { go, q } from './index';",
            "go(q\n    .run())",
            vec![3],
        ),
        (
            "import { go } from './index';",
            "go(go())\n    .run()",
            vec![3],
        ),
        // Through the module it is a use, alone or not.
        ("import * as b from './b';", "b\n    .run()", vec![4]),
        (
            "import * as b from './b';\nimport { go } from './index';",
            "go(b\n    .run())",
            vec![4, 5],
        ),
        (
            "import * as b from './b';\nimport { go } from './index';",
            "go(b\n    .run())\n    .run()",
            vec![4, 5],
        ),
    ];
    for (imports, chain, expected) in cases {
        let user = format!("{imports}\nexport function chain() {{\n  {chain};\n}}\n");
        let repo = indexed(
            "uses-members",
            &[
                ("b.ts", run),
                ("index.ts", "export { run as go, q } from './b';\n"),
                ("q.ts", &user),
            ],
        );
        let calls = use_lines(&repo, "b.ts::run").into_iter();
        let calls: Vec<String> = calls.filter(|l| l != "q.ts:1" && l != "q.ts:2").collect();
        let expected: Vec<String> = expected.iter().map(|l| format!("q.ts:{l}")).collect();
        assert_eq!(calls, expected, "{user}");
    }
}

#[test]
fn uses_keeps_a_member_when_the_call_by_name_is_of_another() {
    let repo = indexed(
        "uses-namesake",
        &[
            ("b.ts", "export function run(x?: any): any {}\n"),
            (
                "q.ts",
                "import * as b from './b';\nfunction run(x: any) {}\n\
                 export function chain() {\n  run(b\n    .run());\n}\n",
            ),
        ],
    );
    let lines = use_lines(&repo, "b.ts::run");
    assert!(lines.contains(&"q.ts:5".to_string()), "{lines:?}");
}

#[test]
fn uses_lists_a_default_import_under_what_the_module_exports() {
    let far = "export function far() { return 1; }\n";
    let import = "import far from './index';\nexport function user() { return far(); }\n";
    let import_file = &import.replace("index", "a");
    let own = |default: &str| format!("{far}{default}\n");
    // The files, and whether `far` of `a.ts` may be the default import of `u.ts`.
    let cases: [(String, &str, &str, bool); 13] = [
        (
            own("export default function other() {}"),
            "",
            import_file,
            false,
        ),
        (
            own("const other = 1;\nexport { other as default };"),
            "",
            import_file,
            false,
        ),
        (
            own("export { x as default } from './x';"),
            "",
            import_file,
            false,
        ),
        (own("export default far;"), "", import_file, true),
        (own("export { far as default };"), "", import_file, true),
        // Not known.
        (own("export default memo(far);"), "", import_file, true),
        (
            own("export default pkg;\nimport pkg from 'pkg';"),
            "",
            import_file,
            true,
        ),
        (own(""), "", import_file, true),
        // Through a barrel.
        (
            own("export default function other() {}"),
            "export { default } from './a';\nexport * from './a';\n",
            import,
            false,
        ),
        (
            own("export default function other() {}"),
            "import it from './a';\nexport * from './a';\nexport default it;\n",
            import,
            false,
        ),
        (
            own("export default memo(far);"),
            "export { default } from './a';\nexport * from './a';\n",
            import,
            true,
        ),
        (
            own("export default function other() {}"),
            "export { far as default } from './a';\nexport * from './a';\n",
            import,
            true,
        ),
        // Two files passing each other's default on.
        (
            own("export { default } from './index';"),
            "export { default } from './a';\nexport * from './a';\n",
            import,
            false,
        ),
    ];
    for (a, index, user, expected) in cases {
        let repo = indexed(
            "uses-default",
            &[
                ("a.ts", &a),
                ("index.ts", index),
                ("x.ts", "export const x = 1;\n"),
                ("u.ts", user),
            ],
        );
        let lines = use_lines(&repo, "a.ts::far");
        let listed = lines.contains(&"u.ts:1".to_string());
        assert_eq!(listed, expected, "{a}\n{index}\n{lines:?}");
    }
    // It is listed under the other.
    let repo = indexed(
        "uses-default",
        &[
            ("a.ts", &own("export default function other() {}")),
            ("u.ts", import_file),
        ],
    );
    assert_eq!(use_lines(&repo, "a.ts::other"), ["u.ts:1", "u.ts:2"]);
}

#[test]
fn uses_reads_the_files_as_they_are_now() {
    let repo = far_repo("uses-edit");
    assert_eq!(uses_in(&repo.0, &[FAR]).0, Some(0));
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(
        repo.0.join("s/a.ts"),
        "\n\nimport { far } from \"./sel\";\nexport function a() {\n  return far(5);\n}\n",
    )
    .unwrap();
    let (_, text) = uses_in(&repo.0, &[FAR]);
    assert!(
        text.contains("\ns/a.ts:3: import { far } from \"./sel\";\ns/a.ts:5: return far(5);\n")
            && !text.contains("far(3)"),
        "{text}"
    );
}

#[test]
fn a_reader_that_stops_early_is_not_an_error_for_uses() {
    let src: String = (0..3000)
        .map(|i| format!("export function user{i}() {{ return target(); }}\n"))
        .collect();
    let repo = TempRepo::new(
        "uses-early",
        &[("a.ts", format!("export function target() {{}}\n{src}"))],
    );
    let mut child = codenav()
        .args(["uses", "target", "--limit", "3000", "--path"])
        .arg(&repo.0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && !errors.contains("pipe"), "{errors}");
}

#[test]
fn an_empty_find_usages_points_to_the_symbol_with_the_name() {
    let repo = far_repo("usages-symbols-empty");
    std::fs::remove_file(repo.0.join("s/sel.test.ts")).unwrap();
    std::fs::remove_file(repo.0.join("t/other.ts")).unwrap();
    let (usages, v) = usages_in(&repo.0, json!({ "name": "far", "limit": 1 }));
    assert!(usages.is_empty(), "{v}");
    assert_eq!(
        v["note"],
        "\"far\" is not used as a member, key or string in JS/TS, Python and Rust files; \
         the uses of the symbol called \"far\" are in `symbols`; \
         showing 1 of 4 groups of symbol uses: raise limit for more, or pass `of` to narrow"
    );
    assert_eq!(v["symbols"][0]["uses"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["symbols"][0]["more_uses"], 3, "{v}");
}

#[test]
fn find_usages_says_that_an_unused_symbol_may_have_uses() {
    let repo = TempRepo::new(
        "usages-symbols-unlinked",
        &[(
            "far.swift",
            "func far() {}\nfunc f() -> () -> Void { return far }\n".into(),
        )],
    );
    let (usages, v) = usages_in(&repo.0, json!({ "name": "far" }));
    assert!(usages.is_empty(), "{v}");
    assert_eq!(v["symbols"][0]["uses"], json!([]), "{v}");
    assert_eq!(
        v["note"],
        "\"far\" is not used as a member, key or string in JS/TS, Python and Rust files; \
         no uses found of the symbol called \"far\", but the graph does not link every use \
         (Swift functions passed as values, variables of a Python module, types in Rust \
         macros): check with grep"
    );
}

/// The files importing the symbol `id`, with the confidence when it is not exact.
fn importers(repo: &TempRepo, name: &str, id: &str) -> Vec<String> {
    let (_, v) = usages_in(&repo.0, json!({ "name": name }));
    let symbols = v["symbols"].as_array().unwrap();
    let symbol = symbols.iter().find(|s| s["id"] == id).unwrap();
    let uses = symbol["uses"].as_array().unwrap();
    uses.iter()
        .filter(|u| u["kind"] == "import")
        .map(|u| {
            let label = u["confidence"].as_str().unwrap_or("exact");
            format!("{} {label}", u["in"].as_str().unwrap())
        })
        .collect()
}

#[test]
fn imports_are_followed_through_exports_of_an_imported_name() {
    let repo = TempRepo::new(
        "usages-symbols-exported",
        &[
            ("sel.ts", "export function far() {}\n".into()),
            (
                "barrel.ts",
                "import { far } from \"./sel\";\nexport { far };\n".into(),
            ),
            ("use.ts", "import { far } from \"./barrel\";\n".into()),
        ],
    );
    assert_eq!(
        importers(&repo, "far", "sel.ts::far"),
        ["barrel.ts exact", "use.ts exact"]
    );
}

#[test]
fn a_barrel_with_its_own_symbol_does_not_pass_on_the_namesake() {
    let repo = TempRepo::new(
        "usages-symbols-own",
        &[
            ("sel.ts", "export function far() {}\n".into()),
            (
                "barrel.ts",
                "export * from \"./sel\";\nexport function far() {}\n".into(),
            ),
            ("use.ts", "import { far } from \"./barrel\";\n".into()),
        ],
    );
    assert!(importers(&repo, "far", "sel.ts::far").is_empty());
    assert_eq!(importers(&repo, "far", "barrel.ts::far"), ["use.ts exact"]);
}

#[test]
fn imports_are_followed_by_the_name_a_reexport_gives() {
    let repo = indexed(
        "usages-renamed",
        &[
            (
                "a.ts",
                "export function run() {}\nexport function x() {}\nexport default function start() {}\n",
            ),
            // Two renames in a row, one of them in a cycle.
            ("one.ts", "export { run as go } from './a';\n"),
            (
                "two.ts",
                "import { go } from './one';\nexport { go as last };\nexport { back as go } from './two';\n",
            ),
            ("u1.ts", "import { go } from './one';\ngo();\n"),
            ("u2.ts", "import { last as l } from './two';\nl();\n"),
            // `run` is `x` here, whatever `export *` passes on.
            (
                "other.ts",
                "export { x as run } from './a';\nexport * from './a';\n",
            ),
            ("u3.ts", "import { run } from './other';\nrun();\n"),
            (
                "u4.ts",
                "import { a } from './none';\nimport begin from './a';\nbegin();\n",
            ),
            ("s.rs", "pub fn far() {}\npub fn near() {}\n"),
            ("lib.rs", "mod s;\nmod p;\nmod t;\nmod u;\n"),
            (
                "p.rs",
                "pub use crate::s::far as f;\npub use crate::s::near as far;\n",
            ),
            ("t.rs", "use crate::p::f;\n"),
            ("u.rs", "use crate::p::far;\n"),
        ],
    );
    assert_eq!(
        importers(&repo, "run", "a.ts::run"),
        ["two.ts exact", "u1.ts exact", "u2.ts exact"]
    );
    assert_eq!(importers(&repo, "x", "a.ts::x"), ["u3.ts exact"]);
    assert_eq!(importers(&repo, "start", "a.ts::start"), ["u4.ts inferred"]);
    assert_eq!(importers(&repo, "far", "s.rs::far"), ["t.rs exact"]);
    assert_eq!(importers(&repo, "near", "s.rs::near"), ["u.rs exact"]);
}

#[test]
fn an_import_from_two_files_with_the_name_is_ambiguous() {
    let repo = TempRepo::new(
        "usages-symbols-two-files",
        &[
            ("Cargo.toml", "[package]\nname = \"zz\"\n".into()),
            ("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n".into()),
            ("src/a.rs", "pub fn far() {}\npub struct A;\n".into()),
            ("src/b.rs", "pub fn far() {}\n".into()),
            ("src/c.rs", "use crate::{a::A, b::far};\n".into()),
        ],
    );
    for id in ["src/a.rs::far", "src/b.rs::far"] {
        assert_eq!(importers(&repo, "far", id), ["src/c.rs ambiguous"], "{id}");
    }
}

#[test]
fn find_usages_has_no_symbols_for_files_modules_and_other_cases() {
    let repo = TempRepo::new(
        "usages-no-symbols",
        &[
            ("src/lib.rs", "pub mod still;\npub struct Still;\n".into()),
            (
                "src/still.rs",
                "pub struct Pose { pub still: bool }\n".into(),
            ),
        ],
    );
    let (_, v) = usages_in(&repo.0, json!({ "name": "still" }));
    assert!(v.get("symbols").is_none(), "{v}");
}

#[test]
fn find_usages_counts_constructor_parameter_properties_as_fields() {
    let repo = TempRepo::new(
        "usages-param-props",
        &[(
            "err.ts",
            "export class ApiError extends Error {\n  constructor(message: string, public code: number) {\n    super(message);\n  }\n}\n\
             export function show(e: ApiError) { return e.code; }\n"
                .into(),
        )],
    );
    let usage = "- in: err.ts::show; kind: read; lines: 6";
    for (args, declared) in [
        (json!({ "name": "code" }), "err.ts::ApiError::constructor"),
        (
            json!({ "name": "code", "of": "ApiError" }),
            "err.ts::ApiError",
        ),
    ] {
        let (ok, text) = tool_text_in(&repo.0, "find_usages", args);
        assert!(ok, "{text}");
        assert!(text.contains(usage), "{text}");
        assert!(
            text.ends_with(&format!("declared_in:\n  - in: {declared}; lines: 2\n")),
            "{text}"
        );
    }
}

/// `find_usages` as JSON: `in kind lines of confidence` of each usage (`-`: not given).
fn usages_in(root: &Path, args: Value) -> (Vec<String>, Value) {
    let mut args = args;
    args["format"] = json!("json");
    let (ok, text) = tool_text_in(root, "find_usages", args);
    assert!(ok, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    let shown = |u: &Value| {
        let part = |key: &str| u[key].as_str().unwrap_or("-").to_string();
        ["in", "kind", "lines", "of", "confidence"]
            .map(part)
            .join(" | ")
    };
    let usages = v["usages"].as_array().unwrap().iter().map(shown).collect();
    (usages, v)
}

#[test]
fn find_usages_tells_the_owners_apart() {
    let repo = TempRepo::new(
        "usages-owners",
        &[
            (
                "a.ts",
                "export interface Cat { legs: number }\nexport interface Dog { legs: number }\n\
                 export function both(c: Cat, d: Dog) { return c.legs; }\n\
                 export function cat(c: Cat) { return c.legs; }\n\
                 export class Bird {\n  legs = 2;\n  walk() {\n    this.legs = 1;\n    return this.legs +\n      this.legs;\n  }\n}\n"
                    .into(),
            ),
            (
                "b.ts",
                "export interface Cat { legs: number }\n\
                 export function other(c: Cat) { return c.legs; }\n"
                    .into(),
            ),
        ],
    );
    // Same-named owners are told by id, and an ambiguous use has all of them.
    let (usages, _) = usages_in(&repo.0, json!({ "name": "legs" }));
    assert_eq!(
        usages,
        [
            "a.ts::both | read | 3 | a.ts::Cat, Dog | ambiguous",
            "a.ts::cat | read | 4 | a.ts::Cat | inferred",
            "a.ts::Bird::walk | write | 8 | Bird | -",
            "a.ts::Bird::walk | read | 9, 10 | Bird | -",
            "b.ts::other | read | 2 | b.ts::Cat | inferred",
        ]
    );
    let (usages, _) = usages_in(&repo.0, json!({ "name": "legs", "of": "Dog" }));
    assert_eq!(usages, ["a.ts::both | read | 3 | - | ambiguous"]);
    // `of` a file: every field with that name declared in it.
    let (usages, v) = usages_in(&repo.0, json!({ "name": "legs", "of": "a.ts" }));
    assert_eq!(
        usages,
        [
            "a.ts::both | read | 3 | a.ts::Cat, Dog | ambiguous",
            "a.ts::cat | read | 4 | a.ts::Cat | inferred",
            "a.ts::Bird::walk | write | 8 | Bird | -",
            "a.ts::Bird::walk | read | 9, 10 | Bird | -",
        ]
    );
    assert_eq!(v["declared_in"].as_array().unwrap().len(), 3, "{v}");
}

#[test]
fn the_owner_shown_by_find_usages_can_be_passed_as_of() {
    let repo = TempRepo::new(
        "usages-owner-ref",
        &[
            (
                "conf.py",
                "SHEETS = {\"bar\": {\"ink\": 1}}\n\n\ndef ink():\n    return SHEETS[\"bar\"][\"ink\"]\n"
                    .into(),
            ),
            (
                "theme.ts",
                "export const COLORS = { dark: { ink: 1 } };\nexport const dark = () => COLORS.dark.ink;\n"
                    .into(),
            ),
        ],
    );
    let (usages, _) = usages_in(&repo.0, json!({ "name": "ink" }));
    assert_eq!(
        usages,
        [
            "conf.py::ink | read | 5 | SHEETS::bar | -",
            "theme.ts::dark | read | 2 | COLORS::dark | -",
        ]
    );
    for (of, usage) in [
        ("SHEETS::bar", "conf.py::ink | read | 5 | - | -"),
        ("COLORS::dark", "theme.ts::dark | read | 2 | - | -"),
        ("COLORS", "theme.ts::dark | read | 2 | - | -"),
    ] {
        let (usages, _) = usages_in(&repo.0, json!({ "name": "ink", "of": of }));
        assert_eq!(usages, [usage], "{of}");
    }
    // SHEETS, a Python constant, is not a node: the field is.
    let (usages, _) = usages_in(&repo.0, json!({ "name": "bar" }));
    assert_eq!(
        usages,
        ["conf.py::ink | read | 5 | conf.py::SHEETS::bar | -"]
    );
    let (usages, _) = usages_in(&repo.0, json!({ "of": "conf.py::SHEETS::bar" }));
    assert_eq!(usages, ["conf.py::ink | read | 5 | - | -"]);
}

#[test]
fn find_usages_says_when_the_language_has_no_fields() {
    let repo = TempRepo::new(
        "usages-go",
        &[(
            "m.go",
            "package m\n\ntype Machine struct{ Still bool }\n\nfunc Fixed(m Machine) bool { return m.Still }\n"
                .into(),
        )],
    );
    let (usages, v) = usages_in(&repo.0, json!({ "name": "Still", "of": "Machine" }));
    assert!(usages.is_empty(), "{v}");
    assert_eq!(
        v["note"],
        "the fields of m.go::Machine are not in the graph, and only JS/TS, Python and Rust files are searched: use grep"
    );
}

#[test]
fn find_usages_of_a_field_lists_apart_those_with_no_known_owner() {
    let guesses: String = (0..40)
        .map(|i| format!("export function guess{i}(v: any) {{ return v.level; }}\n"))
        .collect();
    let repo = TempRepo::new(
        "usages-unattributed",
        &[
            (
                "src/types.ts",
                "export interface Machine {\n  still: boolean;\n  level: number;\n  theme: {\n    \
                 ink: string;\n  };\n}\n\
                 export interface Pose {\n  still: boolean;\n}\n"
                    .into(),
            ),
            (
                "src/use.ts",
                "import { Machine, Pose } from \"./types\";\n\
                 export function fixed(m: Machine) {\n  return m.still;\n}\n\
                 export function posed(p: Pose) {\n  return p.still && !p.still;\n}\n\
                 export function guess(v: any) {\n  v.still();\n  return v.still || pick(v, \"still\") ||\n    \
                 v.still || v.ink;\n}\n\
                 export function pick(v: any, key: string) { return v[key]; }\n"
                    .into(),
            ),
            // Nothing here comes from the file of the types.
            (
                "src/apart.ts",
                "export function apart(v: any) { return v.still; }\n".into(),
            ),
            (
                "src/many.ts",
                format!(
                    "import {{ Machine }} from \"./types\";\n{guesses}\
                     export function first(m: Machine) {{ return m.level; }}\n"
                ),
            ),
        ],
    );
    let find = |args: Value| {
        let (ok, text) = tool_text_in(&repo.0, "find_usages", args);
        assert!(ok, "{text}");
        text
    };
    let expected = |of: &str| {
        format!(
            "name: still\n\
             of: {of}\n\
             note: files that do not reference src/types.ts::Machine were not searched: call \
             without `of` for the uses there; `unattributed` uses have no known owner, some may \
             be of this field; 1 use of other owners left out\n\
             usages:\n  \
               - in: src/use.ts::fixed; kind: read; lines: 3; confidence: inferred\n\
             declared_in:\n  \
               - in: src/types.ts::Machine; lines: 2\n\
             unattributed:\n  \
               - in: src/use.ts::guess; kind: call; lines: 9\n  \
               - in: src/use.ts::guess; kind: read; lines: 10, 11\n  \
               - in: src/use.ts::guess; kind: string; lines: 10\n"
        )
    };
    let machine = "src/types.ts::Machine";
    let still = "src/types.ts::Machine::still";
    assert_eq!(
        find(json!({ "name": "still", "of": machine })),
        expected(machine)
    );
    // What references the owner may use the field.
    assert_eq!(find(json!({ "of": still })), expected(still));
    let ink = find(json!({ "of": "src/types.ts::Machine::theme::ink" }));
    assert!(
        ink.contains("unattributed:\n  - in: src/use.ts::guess; kind: read; lines: 11\n"),
        "{ink}"
    );

    // `limit` holds for each section, and a cut answer loses the unattributed uses first.
    let level = json!({ "name": "level", "of": "Machine", "limit": 3 });
    let text = find(level);
    assert!(
        text.contains("; showing 3 of 40 unattributed groups: raise limit for more"),
        "{text}"
    );
    assert_eq!(text.matches("many.ts::guess").count(), 3, "{text}");
    let text = find(json!({ "name": "level", "of": "Machine", "token_budget": 300 }));
    let notice = text.lines().next().unwrap();
    assert!(notice.contains("unattributed"), "{text}");
    assert!(
        text.contains("src/many.ts::first") && text.contains("declared_in:"),
        "{text}"
    );
    assert!(text.matches("many.ts::guess").count() < 40, "{text}");
    // What was not searched is said even in the shortest answer.
    let text = find(json!({ "name": "level", "of": "Machine", "token_budget": 200 }));
    assert!(text.starts_with("[!] TRUNCATED"), "{text}");
    assert!(
        text.contains(
            "note: files that do not reference src/types.ts::Machine were not searched: call \
             without `of`"
        ),
        "{text}"
    );
}

#[test]
fn find_usages_linked_to_a_field_need_no_file() {
    let repo = usages_repo("usages-no-files");
    let (graph, _) = codenav::indexer::index_with(&repo.0, &Default::default()).unwrap();
    std::fs::remove_dir_all(repo.0.join("src")).unwrap();
    let find = |name: &str, of: Option<&str>| {
        let of = of.map(|id| graph.by_id[id]);
        codenav::usages::find_usages(&graph, &repo.0, name, of, 100)
    };
    let usages = |name, of| find(name, of)["usages"].as_array().unwrap().len();
    assert_eq!(
        find("still", Some("src/types.ts::Machine"))["note"],
        "files that do not reference src/types.ts::Machine were not searched: call without `of` \
         for the uses there; 2 of the 2 files that reference it could not be read: their \
         unattributed uses are missing"
    );
    assert_eq!(usages("still", Some("src/types.ts::Machine")), 2);
    assert_eq!(usages("still", Some("src/types.ts::Machine::still")), 2);
    assert_eq!(usages("pullup_bar", Some("src/types.ts::SHEETS")), 1);
    // Every use of a name is read from the files.
    assert_eq!(usages("still", None), 0);
}

#[test]
fn fields_are_one_line_of_their_owner() {
    let many: String = (0..20).map(|i| format!("  f{i}: number;\n")).collect();
    let repo = TempRepo::new(
        "field-lines",
        &[
            (
                "src/labels.ts",
                format!(
                    "export const LABELS = {{\n  \"two words\": 1,\n  \"a,b\": 2,\n  \"plain-key\": 3,\n  \
                     \"{}\": 4,\n}};\n",
                    "a sentence used as a key ".repeat(7)
                ),
            ),
            (
                "src/wide.ts",
                format!(
                    "export interface Wide {{\n{many}}}\n\
                     export interface Theme {{\n  name: string;\n  dark: {{\n    ink: string;\n  }};\n  \
                     last: number;\n}}\n\
                     export type Shape = {{ kind: \"a\"; side: number }} | {{ kind: \"b\"; radius: number }};\n"
                ),
            ),
            (
                "src/sheets.py",
                "SHEETS = {\n    \"bar\": \"a fairly long value, so that the outline is smaller\",\n    \
                 \"bench\": \"another long value, for the same reason as the one above\",\n}\n\n\n\
                 def first():\n    return SHEETS[\"bar\"]\n"
                    .into(),
            ),
        ],
    );
    let outline = |path: &str, detail: &str| {
        let args = json!({ "path": path, "detail": detail });
        let (ok, text) = tool_text_in(&repo.0, "file_outline", args);
        assert!(ok, "{text}");
        text
    };
    // Keys that are not plain names are quoted, and long ones count for the width.
    let odd = "fields: [\"two words\", \"a,b\", plain-key, …(+1)]";
    let text = outline("src/labels.ts", "signatures");
    assert!(text.contains(odd), "{text}");
    let args = json!({ "id": "src/labels.ts::LABELS", "include_code": false });
    let (ok, text) = tool_text_in(&repo.0, "get_symbol", args);
    assert!(ok && text.contains(odd), "{text}");

    let text = outline("src/wide.ts", "signatures");
    // Capped, with the count of the rest; nested fields after the direct ones; a name
    // declared twice once.
    for fields in [
        "fields: [f0, f1, f2, f3, f4, f5, f6, f7, f8, f9, f10, f11, …(+8)]",
        "fields: [name, dark, last, dark::ink]",
        "fields: [kind, side, radius]",
    ] {
        assert!(text.contains(fields), "{fields}\n{text}");
    }
    assert!(!text.contains("members:"), "{text}");
    assert!(!outline("src/wide.ts", "names").contains("fields"));
    // All of them, with their signatures, when asked for.
    let full = outline("src/wide.ts", "full");
    assert!(
        full.contains("- name: f19; signature: f19: number")
            && full.contains("- name: dark::ink; signature: ink: string"),
        "{full}"
    );
    // The keys of a constant without a node are listed by the file.
    let sheets = outline("src/sheets.py", "signatures");
    assert!(
        sheets.contains("\nfields: [SHEETS::bar, SHEETS::bench]\n"),
        "{sheets}"
    );

    let (ok, symbol) = tool_text_in(
        &repo.0,
        "get_symbol",
        json!({ "id": "src/wide.ts::Theme", "include_code": false }),
    );
    assert!(ok, "{symbol}");
    assert!(
        symbol.contains("\nfields: [name, dark, last, dark::ink]") && !symbol.contains("contains:"),
        "{symbol}"
    );
}

#[test]
fn fields_join_searches_without_taking_over() {
    let types: String = (0..30)
        .map(|i| format!("export interface T{i} {{\n  status: string;\n}}\n"))
        .collect();
    let functions: String = (0..4)
        .map(|i| format!("export function statusOf{i}(t: T{i}) {{ return t.status; }}\n"))
        .collect();
    let repo = TempRepo::new(
        "field-search",
        &[
            ("src/types.ts", types),
            (
                "src/use.ts",
                format!("import {{ T0, T1, T2, T3 }} from \"./types\";\n{functions}"),
            ),
            (
                "src/one.ts",
                "export interface One {\n  total: number;\n}\nexport function total() { return 1; }\n\
                 export function sum(o: One) { return o.total; }\n"
                    .into(),
            ),
        ],
    );
    let search = |args: Value| -> Vec<String> {
        let mut args = args;
        args["format"] = json!("json");
        let (ok, text) = tool_text_in(&repo.0, "search_symbols", args);
        assert!(ok, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["kind"].as_str().unwrap().to_string())
            .collect()
    };
    // The same name: the function first.
    assert_eq!(
        search(json!({ "query": "total" }))[..2],
        ["function", "field"]
    );
    // Many fields with the name leave room for the other matches.
    let kinds = search(json!({ "query": "status", "limit": 8 }));
    assert_eq!(kinds.len(), 8);
    assert_eq!(kinds.iter().filter(|k| *k == "field").count(), 4);
    assert!(
        search(json!({ "query": "status", "limit": 8, "kinds": ["field"] }))
            .iter()
            .all(|k| k == "field")
    );

    // A bare name is the symbol, not the field.
    let (ok, text) = tool_text_in(&repo.0, "get_symbol", json!({ "id": "total" }));
    assert!(ok && text.starts_with("id: src/one.ts::total\n"), "{text}");

    // explore draws the fields it starts from, and the others when asked for their edges.
    let explore = |args: Value| {
        let (ok, text) = tool_text_in(&repo.0, "explore", args);
        assert!(ok, "{text}");
        text
    };
    let text = explore(json!({ "question": "how does sum work" }));
    assert!(text.contains("::sum (function)"), "{text}");
    assert!(!text.contains("(field)"), "{text}");
    let text = explore(json!({ "question": "how does sum work", "edge_kinds": ["reads"] }));
    assert!(text.contains("One::total (field)"), "{text}");
}

#[test]
fn a_type_is_affected_through_its_fields() {
    // `guess` names two types with a `still`: its reads are `ambiguous`.
    let repo = TempRepo::new(
        "field-type-impact",
        &[
            (
                "src/types.ts",
                "export interface Machine { still: boolean }\nexport interface Pose { still: boolean }\n\
                 export const SHEETS = { bar: 1 };\n"
                    .into(),
            ),
            (
                "src/use.ts",
                "import { SHEETS } from \"./types\";\nexport function barSheet() { return SHEETS.bar; }\n"
                    .into(),
            ),
            (
                "src/guess.ts",
                "import { Machine, Pose } from \"./types\";\n\
                 export function guess(m: Machine, p: Pose) { return m.still || p.still; }\n"
                    .into(),
            ),
            (
                "test/use.test.ts",
                "import { barSheet } from \"../src/use\";\nexport function checks() { return barSheet(); }\n"
                    .into(),
            ),
        ],
    );
    let ask = |tool: &str, id: &str| {
        let args = json!({ "id": id, "min_confidence": "ambiguous" });
        let (ok, text) = tool_text_in(&repo.0, tool, args);
        assert!(ok, "{text}");
        text
    };
    let sheets = ask("impact_analysis", "src/types.ts::SHEETS");
    assert!(sheets.contains("barSheet (function)"), "{sheets}");
    assert!(ask("tests_for", "src/types.ts::SHEETS").contains("test/use.test.ts"));
    // From the field, the guessed readers too.
    let still = ask("impact_analysis", "src/types.ts::Machine::still");
    assert!(
        still.contains("guess (function) via read_by [depth 1, ambiguous]"),
        "{still}"
    );
}

#[test]
fn impact_analysis_starts_from_a_field() {
    let repo = usages_repo("field-impact");
    let impact = |id: &str| {
        let (ok, text) = tool_text_in(&repo.0, "impact_analysis", json!({ "id": id }));
        assert!(ok, "{text}");
        text
    };
    let still = impact("src/types.ts::Machine::still");
    assert!(
        still.contains("build (function) via written_by [depth 1, inferred]")
            && still.contains("isFixed (function) via read_by [depth 1, inferred]")
            && still.contains("affected_symbols: 2"),
        "{still}"
    );
    let key = impact("src/types.ts::SHEETS::pullup_bar");
    assert!(
        key.contains("barSheet (function) via read_by [depth 1]")
            && key.contains("affected_symbols: 1"),
        "{key}"
    );
}

#[test]
fn audit_edges_lists_field_accesses() {
    let repo = usages_repo("field-audit");
    let audit = |confidence: &str| {
        let (ok, text) = tool_text_in(
            &repo.0,
            "audit_edges",
            json!({ "confidence": confidence, "edge_kinds": ["reads", "writes"], "format": "json" }),
        );
        assert!(ok, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let inferred = audit("inferred");
    assert_eq!(
        inferred["totals_by_kind"]["reads"],
        json!({ "exact": 1, "inferred": 1 }),
        "{inferred:#}"
    );
    assert_eq!(
        inferred["by_file"],
        json!({ "src/use.ts": [
            "L2 isFixed reads → src/types.ts::Machine::still",
            "L4 build writes → src/types.ts::Machine::name",
            "L4 build writes → src/types.ts::Machine::still"
        ] })
    );
    assert_eq!(
        audit("exact")["by_file"],
        json!({ "src/use.ts": ["L3 barSheet reads → src/types.ts::SHEETS::pullup_bar"] })
    );
}

#[test]
fn explore_points_to_find_usages_for_members() {
    let repo = usages_repo("usages-explore");
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "where are the waves" }),
    );
    assert!(!ok, "{text}");
    assert!(
        text.contains("; \"waves\" is used as a member, key or string: see find_usages"),
        "{text}"
    );
    // A declared field is a starting point, with the code using it.
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "who reads the still field" }),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("seeds: src/types.ts::Machine::still")
            && text.contains("read_by ← src/use.ts::isFixed (inferred)")
            && !text.contains("low_confidence"),
        "{text}"
    );
    // A question naming nothing used anywhere gets no pointer.
    let (ok, text) = tool_text_in(
        &repo.0,
        "explore",
        json!({ "question": "who reads the gravel" }),
    );
    assert!(!ok, "{text}");
    assert!(!text.contains("find_usages"), "{text}");
}

#[test]
fn find_usages_reads_the_files_as_they_are_now() {
    let repo = usages_repo("usages-edit");
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "bench" }));
    assert!(ok, "{text}");
    assert!(!text.contains("usages:\n  -"), "{text}");
    // A use added after the index is found, in the symbol the re-index gives it.
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(
        repo.0.join("src/sheet.ts"),
        "import { SHEETS } from \"./types\";\nexport function benchSheet() {\n  return SHEETS.bench;\n}\n",
    )
    .unwrap();
    let (ok, text) = tool_text_in(&repo.0, "find_usages", json!({ "name": "bench" }));
    assert!(ok, "{text}");
    assert!(
        text.contains("usages:\n  - in: src/sheet.ts::benchSheet; kind: read; lines: 3"),
        "{text}"
    );
}

#[test]
fn an_empty_search_for_alternatives_suggests_one_name_at_a_time() {
    let repo = usages_repo("search-alternatives");
    for query in ["isFixed|build", "isFixed\\|build", "isFixed | build"] {
        let v = json_in(&repo, "search_symbols", json!({ "query": query }));
        assert_eq!(v["results"], json!([]), "{v}");
        assert!(
            v["note"].as_str().unwrap().ends_with(
                "`|` does not separate names: search for one at a time, or list the uses of all \
                 with `codenav uses isFixed build` in a shell"
            ),
            "{v}"
        );
    }
    let v = json_in(&repo, "search_symbols", json!({ "query": "gravel" }));
    assert!(!v["note"].as_str().unwrap().contains('|'), "{v}");
}

#[test]
fn search_symbols_points_to_find_usages_for_members() {
    let repo = usages_repo("usages-search");
    let (ok, text) = tool_text_in(&repo.0, "search_symbols", json!({ "query": "waves" }));
    assert!(ok, "{text}");
    assert!(
        text.contains(
            "note: no symbol named \"waves\"; no matches; \"waves\" is used as a member, key or string: see find_usages"
        ),
        "{text}"
    );
    // A declared field is found.
    let (ok, text) = tool_text_in(&repo.0, "search_symbols", json!({ "query": "still" }));
    assert!(ok, "{text}");
    assert!(
        text.contains("src/types.ts::Machine::still") && !text.contains("find_usages"),
        "{text}"
    );
    // A name used nowhere gets no pointer.
    let (ok, text) = tool_text_in(&repo.0, "search_symbols", json!({ "query": "gravel" }));
    assert!(ok, "{text}");
    assert!(
        text.contains("note: no symbol named \"gravel\"; no matches\n"),
        "{text}"
    );
}

/// What `impact_analysis` says depends on `id`, sorted: `user (function) via called_by [depth 1]`.
fn affected_by(repo: &TempRepo, id: &str) -> Vec<String> {
    let v = json_in(repo, "impact_analysis", json!({ "id": id }));
    let files = v["by_file"].as_object().unwrap().values();
    let mut affected: Vec<String> = files
        .flat_map(|symbols| symbols.as_array().unwrap())
        .map(|s| s.as_str().unwrap().to_string())
        .collect();
    affected.sort();
    affected
}

#[test]
fn a_rust_method_called_with_a_turbofish_is_linked() {
    let repo = indexed(
        "rust-turbofish",
        &[(
            "src/lib.rs",
            "pub struct S;\nimpl S {\n    pub fn pick<T: Default>(&self) -> T { T::default() }\n}\n\
             pub fn turbo(s: &S) -> u8 { s.pick::<u8>() }\npub fn plain(s: &S) -> u8 { s.pick() }\n\
             pub fn chain(s: &S) -> u8 {\n    s\n        .pick::<u8>()\n}\n",
        )],
    );
    assert_eq!(
        affected_by(&repo, "src/lib.rs::S::pick"),
        [
            "chain (function) via called_by [depth 1, inferred]",
            "plain (function) via called_by [depth 1, inferred]",
            "turbo (function) via called_by [depth 1, inferred]",
        ]
    );
    // The line of the name, not the one where the chain starts.
    let (_, text) = uses_in(&repo.0, &["S::pick"]);
    assert!(text.contains("\nsrc/lib.rs:9: .pick::<u8>()  "), "{text}");
}

#[test]
fn calls_through_an_alias_are_linked_in_python_and_rust() {
    let repo = indexed(
        "python-rust-alias",
        &[
            ("m.py", "def far():\n    return 1\n"),
            (
                "q.py",
                "from m import far as f\n\ndef user():\n    return f()\n",
            ),
            ("src/m.rs", "pub fn far() -> u8 { 1 }\n"),
            (
                "src/lib.rs",
                "mod m;\nuse m::far as f;\npub fn user() -> u8 { f() }\n",
            ),
        ],
    );
    for id in ["m.py::far", "src/m.rs::far"] {
        assert_eq!(
            affected_by(&repo, id),
            ["user (function) via called_by [depth 1]"],
            "{id}"
        );
    }
    let (_, text) = uses_in(&repo.0, &["m.py::far", "src/m.rs::far"]);
    assert!(text.contains("\nq.py:4: return f()\n"), "{text}");
    assert!(
        text.contains("\nsrc/lib.rs:3: pub fn user() -> u8 { f() }\n"),
        "{text}"
    );
}

#[test]
fn uses_of_rust_and_go_constants_are_references() {
    let repo = indexed(
        "rust-go-constants",
        &[
            ("go.mod", "module app\n"),
            (
                "src/lib.rs",
                "pub const LIMIT: usize = 3;\npub fn cap(n: usize) -> usize { n.min(LIMIT) }\n",
            ),
            (
                "a.go",
                "package a\n\nconst Limit = 3\n\nvar Names = []string{}\n\n\
                 func Cap(n int) int { return n + Limit }\n",
            ),
            (
                "b/b.go",
                "package b\n\nimport \"app\"\n\nfunc All() []string { return a.Names }\n",
            ),
        ],
    );
    for (id, user) in [
        ("src/lib.rs::LIMIT", "cap"),
        ("a.go::Limit", "Cap"),
        ("a.go::Names", "All"),
    ] {
        assert_eq!(
            affected_by(&repo, id),
            [format!("{user} (function) via referenced_by [depth 1]")],
            "{id}"
        );
    }
}

#[test]
fn a_function_passed_as_a_value_is_referenced() {
    let repo = indexed(
        "function-values",
        &[
            (
                "src/lib.rs",
                "pub fn far(n: u8) -> u8 { n }\npub fn user(xs: &[u8]) -> Vec<u8> {\n    \
                 far(1);\n    xs.iter().copied().map(far).collect()\n}\n\
                 pub fn hidden(far: fn()) { drop(far) }\n",
            ),
            (
                "a.go",
                "package a\n\nfunc Far(n int) int { return n }\n\n\
                 func User() func(int) int { return Far }\n",
            ),
            (
                "m.py",
                "def far(n): return n\ndef user(xs): return map(far, xs)\n\
                 def hidden(far): return far\ndef twice(xs): return far(1), map(far, xs)\n",
            ),
            (
                "s.ts",
                "export function far(n: number) { return n; }\nexport class Far {}\n",
            ),
            (
                "u.tsx",
                "import { far, Far } from \"./s\";\n\
                 export function User(xs: number[]) { return <a onClick={far} {...{ far }} />; }\n\
                 export function hidden(far: number) { return far; }\n\
                 export function twice(xs: number[]) { return far(1) + xs.map(far); }\n\
                 export function test(x: Far) { return x instanceof Far && [Far]; }\n",
            ),
        ],
    );
    let both = "user (function) via called_by [depth 1]";
    let affected = affected_by(&repo, "src/lib.rs::far");
    assert_eq!(affected, [both]);
    let referenced = |user: &str| [format!("{user} (function) via referenced_by [depth 1]")];
    assert_eq!(affected_by(&repo, "a.go::Far"), referenced("User"));
    let mut of_python = referenced("user").to_vec();
    of_python.insert(0, "twice (function) via called_by [depth 1]".to_string());
    assert_eq!(affected_by(&repo, "m.py::far"), of_python);
    let mut of_js = referenced("User").to_vec();
    of_js.push("twice (function) via called_by [depth 1]".to_string());
    assert_eq!(affected_by(&repo, "s.ts::far"), of_js);

    // A call and a value on one line are one line.
    let (_, text) = uses_in(&repo.0, &["s.ts::far", "s.ts::Far"]);
    assert_eq!(
        text,
        "s.ts::far: 3 uses in 1 file\n\
         s.ts:1: export function far(n: number) { return n; }  [definition]\n\
         u.tsx:1: import { far, Far } from \"./s\";\n\
         u.tsx:2: export function User(xs: number[]) { return <a onClick={far} {...{ far }} />; }\n\
         u.tsx:4: export function twice(xs: number[]) { return far(1) + xs.map(far); }\n\
         \n\
         s.ts::Far: 2 uses in 1 file\n\
         s.ts:2: export class Far {}  [definition]\n\
         u.tsx:1: import { far, Far } from \"./s\";\n\
         u.tsx:5: export function test(x: Far) { return x instanceof Far && [Far]; }\n"
    );
    let (_, text) = uses_in(&repo.0, &["src/lib.rs::far", "m.py::far"]);
    assert_eq!(
        text,
        "src/lib.rs::far: 2 uses in 1 file\n\
         src/lib.rs:1: pub fn far(n: u8) -> u8 { n }  [definition]\n\
         src/lib.rs:3: far(1);\n\
         src/lib.rs:4: xs.iter().copied().map(far).collect()\n\
         \n\
         m.py::far: 2 uses in 1 file\n\
         m.py:1: def far(n): return n  [definition]\n\
         m.py:2: def user(xs): return map(far, xs)\n\
         m.py:4: def twice(xs): return far(1), map(far, xs)\n"
    );
}

#[test]
fn naming_a_variant_is_a_use_of_the_rust_enum() {
    let repo = indexed(
        "rust-variants",
        &[
            ("src/k.rs", "pub enum Kind { A, B }\n"),
            (
                "src/lib.rs",
                "pub mod k;\nuse k::Kind::{A, B};\npub fn only() -> usize { let _x = A; 1 }\n\
                 pub fn full() -> usize { let _x = k::Kind::B; 1 }\n",
            ),
        ],
    );
    assert_eq!(
        affected_by(&repo, "src/k.rs::Kind"),
        [
            "full (function) via referenced_by [depth 1]",
            "only (function) via referenced_by [depth 1]",
        ]
    );
}

#[test]
fn a_call_in_the_arguments_of_a_rust_macro_is_linked() {
    let repo = indexed(
        "rust-macro-arguments",
        &[(
            "src/lib.rs",
            "pub fn inner() -> u8 { 1 }\npub fn outer() { println!(\"{}\", inner()); }\n\
             pub fn text() { println!(\"inner()\"); }\n\
             #[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn check() { assert_eq!(inner(), 1); }\n}\n",
        )],
    );
    assert_eq!(
        affected_by(&repo, "src/lib.rs::inner"),
        [
            "outer (function) via called_by [depth 1, inferred]",
            "tests::check (function) via called_by [depth 1, inferred]",
        ]
    );
}

#[test]
fn a_go_method_called_on_the_result_of_a_function_is_linked() {
    let source = "package a\n\ntype C struct{ n int }\n\nfunc New() *C { return &C{} }\n\n\
                  func (c *C) Add(n int) *C { c.n += n; return c }\n\n\
                  func User() *C {\n\treturn New().\n\t\tAdd(1)\n}\n";
    let repo = indexed("go-chain", &[("a.go", source)]);
    assert_eq!(
        affected_by(&repo, "a.go::C::Add"),
        ["User (function) via called_by [depth 1]"]
    );
    let (_, text) = uses_in(&repo.0, &["a.go::C::Add"]);
    assert!(text.contains("\na.go:11: Add(1)\n"), "{text}");
}
