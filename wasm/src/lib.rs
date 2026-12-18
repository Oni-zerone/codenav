//! `graph.cnav` decoder for JavaScript hosts (the VS Code extension), built with
//! `cargo build -p codenav-wasm --release --target wasm32-unknown-unknown`.
//!
//! Plain exports, no bindings generator: the host copies the file into memory from
//! `alloc`, calls `decode`, reads the JSON it returns and frees both buffers with
//! `dealloc`.

use codenav::graph::Graph;

/// The graph in `data` (a `graph.cnav` file) as JSON, or `{"error": "…"}`.
pub fn decode_to_json(data: &[u8]) -> Vec<u8> {
    let json = Graph::from_bytes(data).and_then(|g| Ok(serde_json::to_vec(&g)?));
    json.unwrap_or_else(|e| {
        serde_json::to_vec(&serde_json::json!({ "error": format!("{e:#}") })).unwrap_or_default()
    })
}

/// A buffer of `len` bytes for the host to write into.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    let mut buffer = Vec::<u8>::with_capacity(len);
    let ptr = buffer.as_mut_ptr();
    std::mem::forget(buffer);
    ptr
}

/// Frees a buffer from `alloc` or `decode`.
///
/// # Safety
/// `ptr` and `len` must describe a buffer returned by `alloc(len)` or by `decode`, not
/// freed yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dealloc(ptr: *mut u8, len: usize) {
    drop(unsafe { Vec::from_raw_parts(ptr, 0, len) });
}

/// Decodes the `len` bytes at `ptr` (from `alloc`, which this frees) into JSON; returns
/// its address in the high 32 bits and its length in the low ones.
///
/// # Safety
/// `ptr` must come from `alloc(len)` and hold `len` initialized bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn decode(ptr: *mut u8, len: usize) -> u64 {
    let input = unsafe { Vec::from_raw_parts(ptr, len, len) };
    let json = decode_to_json(&input).into_boxed_slice();
    let (out_len, out_ptr) = (json.len(), Box::into_raw(json) as *mut u8);
    ((out_ptr as usize as u64) << 32) | out_len as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use codenav::graph::{Confidence, Edge, EdgeKind, Node, SymKind};
    use serde_json::{Value, json};

    fn decoded(data: &[u8]) -> Value {
        serde_json::from_slice(&decode_to_json(data)).unwrap()
    }

    /// The format version in the header of a binary file.
    fn version(data: &[u8]) -> u32 {
        u32::from_le_bytes(data[4..8].try_into().unwrap())
    }

    #[test]
    fn decodes_a_saved_graph_and_reports_errors() {
        let g = Graph::new(std::path::Path::new("/repo"));
        assert_eq!(decoded(&g.to_bytes().unwrap())["root"], "/repo");
        let err = decoded(b"nope");
        assert!(
            err["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{err}"
        );
    }

    #[test]
    fn decodes_fields_with_their_reads_and_writes() {
        let node = |name: &str, kind| Node {
            id: format!("a.ts::{name}"),
            kind,
            name: name.into(),
            file: "a.ts".into(),
            lang: None,
            line: 1,
            end_line: 1,
            signature: String::new(),
            doc: None,
            parent: None,
            community: None,
        };
        let edge = |from, kind, confidence| Edge {
            from,
            to: 0,
            kind,
            count: 1,
            confidence,
            line: 2,
            lines: vec![2],
        };
        let mut g = Graph::new(std::path::Path::new("/repo"));
        g.nodes = vec![
            node("still", SymKind::Field),
            node("reader", SymKind::Function),
            node("writer", SymKind::Function),
        ];
        g.edges = vec![
            edge(1, EdgeKind::Reads, Confidence::Exact),
            edge(2, EdgeKind::Writes, Confidence::Inferred),
        ];
        let data = g.to_bytes().unwrap();
        assert_eq!(version(&data), 5);
        let json = decoded(&data);
        assert_eq!(json["version"], 5);
        assert_eq!(json["nodes"][0]["kind"], "field");
        assert_eq!(
            json["edges"],
            json!([
                { "from": 1, "to": 0, "kind": "reads", "count": 1, "line": 2, "lines": [2] },
                { "from": 2, "to": 0, "kind": "writes", "count": 1, "confidence": "inferred",
                  "line": 2, "lines": [2] },
            ])
        );
    }

    #[test]
    fn decodes_a_v4_file() {
        let data = include_bytes!("../../tests/fixtures/graph-v4.cnav");
        assert_eq!(version(data), 4);
        let json = decoded(data);
        assert_eq!(json["nodes"].as_array().unwrap().len(), 13);
        assert_eq!(json["nodes"][3]["id"], "a.ts::Machine::run");
        assert_eq!(json["nodes"][3]["kind"], "method");
        assert_eq!(json["edges"].as_array().unwrap().len(), 15);
        assert_eq!(json["edges"][14]["kind"], "references");
        assert_eq!(json["communities"][1]["label"], "b.rs");
    }
}
