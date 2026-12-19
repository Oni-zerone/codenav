#!/usr/bin/env python3
"""Compare two versions of codenav on the same questions, over one or more repositories.

    bench/compare.py --old <codenav of the old version> --new <codenav of the new one> <repo>...

For example, 0.1.0 against the build of the working tree:

    cargo install codenav --version =0.1.0 --root /tmp/codenav-0.1.0
    cargo build --release
    bench/compare.py --old /tmp/codenav-0.1.0/bin/codenav --new target/release/codenav ~/code/some-repo

Each repository (a Git checkout) is cloned twice at its HEAD into a temporary directory, one clone per
version, so its own `.codenav/` is never touched and uncommitted changes are left out. Every call goes
through `codenav tool --no-refresh`. The samples are drawn with a fixed seed from the symbols both
versions have, so two runs ask the same questions.

What is measured, old against new:

- index: time of a full index (median of 7), size of the saved graph, nodes and edges by kind, time
  of one call from the saved index;
- file_outline of every file: size, answers cut by the budget, outlines larger than their file;
- get_symbol on 200 symbols: size, answers cut;
- impact_analysis and tests_for on 150 files and 150 symbols: size, answers cut, the test files
  found, and how many of them the default budget still names;
- impact_analysis on 80 types: symbols affected (fields count from 0.2.0);
- diff_impact on real ranges (HEAD~1 ... HEAD~30): size, and the files and test files of the full
  answer still named with the default budget;
- fields: search_symbols on 80 field names, and find_usages (new version only) against `grep -w`.
  The lines grep finds beyond find_usages include comments, strings and variables of the same name:
  it is a ceiling, not a measure of recall;
- ids naming the wrong file (`<file of the caller>::<name of the callee>`): resolved, right id
  suggested, resolved to another symbol, plain error;
- time of a call, per tool (median, one call at a time).

Sizes are characters of the answer (about 4 per token). The result is printed as JSON, one object per
repository, and written to `--out` when given. Python 3.9+, no dependencies.
"""
import argparse
import json
import os
import random
import re
import statistics as st
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

VERS = ["old", "new"]
FULL = 400000  # a budget large enough to show any answer whole
TEST_RE = re.compile(r"(\.test\.|\.spec\.|__tests__/|/tests?/|_test\.|/test_)")
SYMBOL_KINDS = {"function", "method", "type", "constant", "class", "interface", "struct", "enum", "trait"}
RANGES = [1, 2, 3, 5, 8, 13, 20, 30]


def trunc(s):
    return s.startswith("[!] TRUNCATED")


def err(s):
    return s.startswith("Error")


def med(xs):
    return round(st.median(xs), 1) if xs else None


def size_stats(outs):
    ls = [len(o) for o in outs]
    return {"n": len(outs), "total_chars": sum(ls), "median_chars": med(ls), "max_chars": max(ls, default=0),
            "truncated": sum(trunc(o) for o in outs), "errors": sum(err(o) for o in outs)}


class Bench:
    def __init__(self, bins, repo, work, jobs):
        self.bin = bins
        self.name = os.path.basename(os.path.abspath(repo))
        self.jobs = jobs
        self.root = {}
        for v in VERS:
            self.root[v] = os.path.join(work, f"{v}-{self.name}")
            subprocess.run(["git", "clone", "-q", "--local", os.path.abspath(repo), self.root[v]], check=True)

    def run(self, v, tool, args, refresh=False):
        cmd = [self.bin[v], "tool"] + ([] if refresh else ["--no-refresh"]) + [tool, json.dumps(args), self.root[v]]
        t = time.perf_counter()
        p = subprocess.run(cmd, capture_output=True, text=True)
        return p.stdout + p.stderr, time.perf_counter() - t

    def many(self, v, tool, argslist):
        with ThreadPoolExecutor(self.jobs) as ex:
            return [r[0] for r in ex.map(lambda a: self.run(v, tool, a), argslist)]

    def export(self, v):
        return json.loads(subprocess.run([self.bin[v], "export", self.root[v]], capture_output=True, text=True).stdout)

    def measure(self):
        R = {"repo": self.name}
        run, many, root = self.run, self.many, self.root

        # ---------- index
        idx = {}
        for v in VERS:
            wall = []
            for _ in range(7):
                t = time.perf_counter()
                p = subprocess.run([self.bin[v], "index", root[v]], capture_output=True, text=True)
                wall.append((time.perf_counter() - t) * 1000)
            ver = subprocess.run([self.bin[v], "--version"], capture_output=True, text=True).stdout.strip()
            idx[v] = {"version": ver, "index_ms": med(wall), "summary": (p.stdout + p.stderr).splitlines()[0],
                      "graph_bytes": os.path.getsize(os.path.join(root[v], ".codenav", "graph.cnav")),
                      "call_no_refresh_ms": med([run(v, "graph_overview", {})[1] * 1000 for _ in range(10)]),
                      "call_with_refresh_ms": med([run(v, "graph_overview", {}, refresh=True)[1] * 1000 for _ in range(10)])}
        R["index"] = idx

        G = {v: self.export(v) for v in VERS}
        for v in VERS:
            nk, ek = {}, {}
            for n in G[v]["nodes"]:
                nk[n["kind"]] = nk.get(n["kind"], 0) + 1
            for e in G[v]["edges"]:
                ek[e["kind"]] = ek.get(e["kind"], 0) + 1
            idx[v]["nodes_by_kind"], idx[v]["edges_by_kind"] = nk, ek

        ids = {v: {n["id"] for n in G[v]["nodes"]} for v in VERS}
        nodes = G["new"]["nodes"]
        files = sorted(n["id"] for n in nodes if n["kind"] == "file" and n["id"] in ids["old"])
        kind_of = {n["id"]: n["kind"] for n in nodes}
        syms = sorted(n["id"] for n in nodes if n["kind"] in SYMBOL_KINDS and n["id"] in ids["old"])
        rng = random.Random(42)
        sym_sample = rng.sample(syms, min(200, len(syms)))
        types = [s for s in syms if kind_of[s] in ("type", "class", "interface", "struct")]
        type_sample = rng.sample(types, min(80, len(types)))
        file_sample = rng.sample(files, min(150, len(files)))
        tests = [f for f in files if TEST_RE.search(f)]

        def tests_in(text):
            return {f for f in tests if f in text}

        # ---------- file_outline on every file
        fsize = {f: os.path.getsize(os.path.join(root["new"], f)) for f in files}
        out = {}
        for v in VERS:
            d = many(v, "file_outline", [{"path": f} for f in files])
            full = many(v, "file_outline", [{"path": f, "token_budget": FULL} for f in files])
            s = size_stats(d)
            s["full_total_chars"] = sum(len(x) for x in full)
            s["source_total_chars"] = sum(fsize.values())
            s["full_larger_than_file"] = sum(len(x) > fsize[f] for x, f in zip(full, files))
            s["default_larger_than_file"] = sum(len(x) > fsize[f] for x, f in zip(d, files))
            s["median_ratio_default_vs_file"] = round(st.median(len(x) / max(fsize[f], 1) for x, f in zip(d, files)), 3)
            out[v] = s
        names = many("new", "file_outline", [{"path": f, "detail": "names"} for f in files])
        if not all(err(x) for x in names):
            out["new_detail_names"] = size_stats(names)
        R["file_outline"] = out

        # ---------- get_symbol
        gs = {v: many(v, "get_symbol", [{"id": s} for s in sym_sample]) for v in VERS}
        out = {v: size_stats(gs[v]) for v in VERS}
        out["old_truncated_new_whole"] = sum(trunc(a) and not trunc(b) for a, b in zip(gs["old"], gs["new"]))
        R["get_symbol"] = out

        # ---------- impact_analysis and tests_for
        targets = file_sample + sym_sample[:150]
        for tool in ["impact_analysis", "tests_for"]:
            out, d, full = {}, {}, {}
            for v in VERS:
                d[v] = many(v, tool, [{"id": t} for t in targets])
                full[v] = many(v, tool, [{"id": t, "token_budget": FULL, "limit": 5000} for t in targets])
                out[v] = size_stats(d[v])
                out[v]["full_total_chars"] = sum(len(x) for x in full[v])
            found = {v: [tests_in(x) for x in full[v]] for v in VERS}
            for v in VERS:
                tot = sum(len(x) for x in found[v])
                vis = sum(len([t for t in x if t in dd]) for x, dd in zip(found[v], d[v]))
                out[v]["tests_found"] = tot
                out[v]["tests_named_with_default_budget"] = vis
            pairs = list(zip(found["old"], found["new"]))
            out["targets_with_different_tests"] = sum(a != b for a, b in pairs)
            out["tests_only_new"] = sum(len(b - a) for a, b in pairs)
            out["tests_only_old"] = sum(len(a - b) for a, b in pairs)
            out["old_truncated_new_whole"] = sum(trunc(a) and not trunc(b) for a, b in zip(d["old"], d["new"]))
            out["new_truncated_old_whole"] = sum(trunc(b) and not trunc(a) for a, b in zip(d["old"], d["new"]))
            R[tool] = out

        # ---------- impact of types
        def affected(text):
            m = re.search(r"affected_symbols: (\d+)", text)
            return int(m.group(1)) if m else 0

        ti = {v: [affected(x) for x in many(v, "impact_analysis", [{"id": t, "token_budget": FULL, "limit": 5000} for t in type_sample])] for v in VERS}
        R["impact_on_types"] = {"n": len(type_sample),
                                "more_affected_in_new": sum(b > a for a, b in zip(ti["old"], ti["new"])),
                                "fewer_affected_in_new": sum(b < a for a, b in zip(ti["old"], ti["new"])),
                                "affected_total_old": sum(ti["old"]), "affected_total_new": sum(ti["new"])}

        # ---------- diff_impact on real ranges
        def visible(f, text):
            # named whole, or in a summary line `<directory>: a.test.ts, b.test.ts`
            if f in text:
                return True
            d, b = os.path.split(f)
            return any(line.strip().startswith(d + ":") and b in line for line in text.splitlines())

        out = {}
        for k in RANGES:
            row = {}
            for v in VERS:
                dflt, secs = run(v, "diff_impact", {"base": f"HEAD~{k}"})
                full = run(v, "diff_impact", {"base": f"HEAD~{k}", "token_budget": FULL, "limit": 5000})[0]
                if err(full):
                    row[v] = {"error": full.strip()[:160]}
                    continue
                mentioned = [f for f in files if f in full]
                mtests = [f for f in mentioned if TEST_RE.search(f)]
                m = re.search(r"changed_files: (\d+)", full)
                row[v] = {"changed_files": int(m.group(1)) if m else None, "ms": round(secs * 1000),
                          "default_chars": len(dflt), "full_chars": len(full), "truncated": trunc(dflt),
                          "files_in_full": len(mentioned), "files_named_default": sum(visible(f, dflt) for f in mentioned),
                          "tests_in_full": len(mtests), "tests_named_default": sum(visible(f, dflt) for f in mtests)}
            out[f"HEAD~{k}"] = row
        R["diff_impact"] = out

        # ---------- fields
        field_names = sorted({n["name"] for n in nodes if n["kind"] == "field" and re.fullmatch(r"[A-Za-z_]\w{4,}", n["name"])})
        fsample = rng.sample(field_names, min(80, len(field_names)))
        out = {"fields_in_graph": {v: idx[v]["nodes_by_kind"].get("field", 0) for v in VERS}, "names_sampled": len(fsample)}
        if fsample:
            for v in VERS:
                ss = many(v, "search_symbols", [{"query": n, "kinds": ["field"]} for n in fsample])
                out[f"search_symbols_{v}_finds_the_field"] = sum("kind: field" in s and "match: exact" in s for s in ss)
            src = {}
            for f in files:
                with open(os.path.join(root["new"], f), encoding="utf-8", errors="replace") as fh:
                    src[f] = fh.read().splitlines()
            fu = many("new", "find_usages", [{"name": n, "token_budget": FULL, "limit": 5000} for n in fsample])
            rep = hit = grep_lines = grep_files = cov_files = 0
            for n, text in zip(fsample, fu):
                rx = re.compile(r"\b" + re.escape(n) + r"\b")
                truth = {(f, i + 1) for f, ls in src.items() for i, line in enumerate(ls) if rx.search(line)}
                got = set()
                for m in re.finditer(r"- in: ([^;:\n]+)(?:::[^;\n]*)?; kind: [^;\n]*; lines: ([\d, ]+)", text):
                    got.update((m.group(1).strip(), int(x)) for x in m.group(2).split(",") if x.strip())
                rep += len(got)
                hit += len(got & truth)
                grep_lines += len(truth)
                tf = {f for f, _ in truth}
                grep_files += len(tf)
                cov_files += len(tf & {f for f, _ in got})
            out["find_usages"] = {"errors": sum(err(s) for s in fu), "truncated": sum(trunc(s) for s in fu),
                                  "median_chars": med([len(s) for s in fu]), "lines_reported": rep,
                                  "lines_reported_containing_the_name": hit, "grep_lines": grep_lines,
                                  "grep_files": grep_files, "grep_files_covered": cov_files}
        R["fields"] = out

        # ---------- ids naming the wrong file
        cand = set()
        for e in G["new"]["edges"]:
            if e["kind"] not in ("calls", "references"):
                continue
            a, b = nodes[e["from"]], nodes[e["to"]]
            if b["kind"] not in SYMBOL_KINDS or not a.get("file") or a["file"] == b.get("file"):
                continue
            wrong = f"{a['file']}::{b['name']}"
            if wrong not in ids["new"] and wrong not in ids["old"] and b["id"] in ids["old"]:
                cand.add((wrong, b["id"]))
        bad = rng.sample(sorted(cand), min(120, len(cand)))
        out = {"n": len(bad)}
        for v in VERS:
            res = many(v, "get_symbol", [{"id": w, "include_code": False} for w, _ in bad])
            ok = sum(not err(s) and f"id: {t}\n" in s for s, (_, t) in zip(res, bad))
            sugg = sum(err(s) and t in s for s, (_, t) in zip(res, bad))
            other = sum(not err(s) and f"id: {t}\n" not in s for s, (_, t) in zip(res, bad))
            out[v] = {"resolved_to_the_right_symbol": ok, "error_suggesting_the_right_id": sugg,
                      "resolved_to_another_symbol": other, "plain_error": len(bad) - ok - sugg - other}
        R["wrong_file_id"] = out

        # ---------- time of a call, one at a time
        calls = {"file_outline": [{"path": f} for f in file_sample[:25]],
                 "get_symbol": [{"id": s} for s in sym_sample[:25]],
                 "impact_analysis": [{"id": t} for t in file_sample[:25]],
                 "tests_for": [{"id": t} for t in file_sample[:25]],
                 "search_symbols": [{"query": s.split("::")[-1]} for s in sym_sample[:25]]}
        R["call_ms_median"] = {tool: {v: med([run(v, tool, a)[1] * 1000 for a in al]) for v in VERS} for tool, al in calls.items()}
        return R


def main():
    ap = argparse.ArgumentParser(description="Compare two versions of codenav on the same questions.")
    ap.add_argument("--old", required=True, help="codenav binary of the old version")
    ap.add_argument("--new", required=True, help="codenav binary of the new version")
    ap.add_argument("--out", help="write the JSON result to this file as well")
    ap.add_argument("--jobs", type=int, default=4, help="calls in parallel where time is not measured (default 4)")
    ap.add_argument("repos", nargs="+", help="Git checkouts to measure on")
    a = ap.parse_args()
    bins = {"old": os.path.abspath(a.old), "new": os.path.abspath(a.new)}
    results = []
    with tempfile.TemporaryDirectory(prefix="codenav-bench-") as work:
        for repo in a.repos:
            print(f"measuring on {repo}…", file=sys.stderr)
            results.append(Bench(bins, repo, work, a.jobs).measure())
    text = json.dumps(results, indent=1)
    if a.out:
        with open(a.out, "w") as fh:
            fh.write(text + "\n")
    print(text)


if __name__ == "__main__":
    main()
