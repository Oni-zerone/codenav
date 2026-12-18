import assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { test } from 'node:test';
import { CodeGraph, dirPrefix, EDGE_KINDS, GraphError, RawGraph, ViewParams } from '../src/graphModel';

// Two directories: src/api (server.rs -> handler) and src/db (store.rs), plus an external crate.
function sample(): RawGraph {
  return {
    version: 1,
    root: '/repo',
    indexed_at: 1_700_000_000,
    nodes: [
      { id: 'src/api/server.rs', kind: 'file', name: 'server.rs', file: 'src/api/server.rs', line: 1, end_line: 50 },
      { id: 'src/api/server.rs::Server', kind: 'struct', name: 'Server', file: 'src/api/server.rs', line: 3, end_line: 40, parent: 0 },
      { id: 'src/api/server.rs::Server::run', kind: 'method', name: 'run', file: 'src/api/server.rs', line: 10, end_line: 20, parent: 1 },
      { id: 'src/db/store.rs', kind: 'file', name: 'store.rs', file: 'src/db/store.rs', line: 1, end_line: 30 },
      { id: 'src/db/store.rs::Store', kind: 'struct', name: 'Store', file: 'src/db/store.rs', line: 2, end_line: 25, parent: 3 },
      { id: 'src/db/store.rs::Store::get', kind: 'method', name: 'get', file: 'src/db/store.rs', line: 5, end_line: 9, parent: 4 },
      { id: 'ext:serde', kind: 'external', name: 'serde', file: '', line: 0, end_line: 0 },
      { id: 'main.rs', kind: 'file', name: 'main.rs', file: 'main.rs', line: 1, end_line: 5 },
    ],
    edges: [
      { from: 0, to: 1, kind: 'contains', count: 1, line: 3 },
      { from: 1, to: 2, kind: 'contains', count: 1, line: 10 },
      { from: 3, to: 4, kind: 'contains', count: 1, line: 2 },
      { from: 4, to: 5, kind: 'contains', count: 1, line: 5 },
      { from: 0, to: 3, kind: 'imports', count: 1, line: 1 },
      { from: 2, to: 5, kind: 'calls', count: 3, line: 12 },
      { from: 1, to: 4, kind: 'references', count: 1, line: 4, ambiguous: true },
      { from: 3, to: 6, kind: 'imports', count: 1, line: 1 },
      { from: 7, to: 0, kind: 'imports', count: 1, line: 1 },
    ],
  };
}

const all = (over: Partial<ViewParams>): ViewParams => ({
  mode: 'modules',
  edgeKinds: [...EDGE_KINDS],
  showExternal: false,
  ...over,
});

test('parse rejects bad input and unsupported versions', () => {
  assert.throws(() => CodeGraph.parse('{'), GraphError);
  assert.throws(() => CodeGraph.parse('{"version":1}'), GraphError);
  assert.throws(() => CodeGraph.parse(JSON.stringify({ ...sample(), version: 6 })), /version 6/);
  assert.doesNotThrow(() => CodeGraph.parse(JSON.stringify({ ...sample(), version: 5 })));
  assert.doesNotThrow(() => CodeGraph.parse(JSON.stringify({ ...sample(), version: 4 })));
  assert.doesNotThrow(() => CodeGraph.parse(JSON.stringify({ ...sample(), version: 3 })));
  assert.doesNotThrow(() => CodeGraph.parse(JSON.stringify({ ...sample(), version: 2 })));
  assert.equal(CodeGraph.parse(JSON.stringify(sample())).size.files, 3);
});

test('dirPrefix', () => {
  assert.equal(dirPrefix('main.rs', 2), '.');
  assert.equal(dirPrefix('src/a/b/c.rs', 2), 'src/a');
  assert.equal(dirPrefix('src/a/b/c.rs', 1), 'src');
  assert.equal(dirPrefix('src/c.rs', 3), 'src');
});

test('symbolAt picks the innermost symbol, then the file', () => {
  const g = new CodeGraph(sample());
  assert.equal(g.symbolAt('src/api/server.rs', 12)?.id, 'src/api/server.rs::Server::run');
  assert.equal(g.symbolAt('src/api/server.rs', 30)?.id, 'src/api/server.rs::Server');
  assert.equal(g.symbolAt('src/api/server.rs', 45)?.id, 'src/api/server.rs');
  assert.equal(g.symbolAt('nope.rs', 1), undefined);
});

test('search ranks exact, prefix, substring, id', () => {
  const g = new CodeGraph(sample());
  // Name prefix matches come before matches on the id only (Server::run).
  const names = g.search('serv').map((n) => n.name);
  assert.deepEqual(names.slice(0, 2).sort(), ['Server', 'server.rs']);
  assert.equal(names[names.length - 1], 'run');
  assert.equal(g.search('store')[0].id, 'src/db/store.rs::Store');
  assert.deepEqual(g.search('  '), []);
});

test('module view aggregates edges between directories', () => {
  const g = new CodeGraph(sample());
  const v = g.build(all({ mode: 'modules', depth: 2 }), 100);
  assert.deepEqual(v.nodes.map((n) => n.id).sort(), ['dir:.', 'dir:src/api', 'dir:src/db']);
  const pairs = v.edges.map((e) => `${e.source}>${e.target}:${e.kind}:${e.count}`).sort();
  assert.deepEqual(pairs, [
    'dir:.>dir:src/api:imports:1',
    'dir:src/api>dir:src/db:calls:3',
    'dir:src/api>dir:src/db:imports:1',
    'dir:src/api>dir:src/db:references:1',
  ]);
  // The references edge is ambiguous, the others are not.
  assert.equal(v.edges.find((e) => e.kind === 'references')?.ambiguous, true);

  const withExt = g.build(all({ mode: 'modules', depth: 2, showExternal: true }), 100);
  assert.ok(withExt.edges.some((e) => e.source === 'dir:src/db' && e.target === 'ext:serde'));
});

test('file view nests files in directories and dims out-of-scope neighbours', () => {
  const g = new CodeGraph(sample());
  const v = g.build(all({ mode: 'files', dir: 'src/db' }), 100);
  const byId = new Map(v.nodes.map((n) => [n.id, n]));
  assert.equal(byId.get('src/db/store.rs')?.parent, 'dir:src/db');
  assert.equal(byId.get('src/db/store.rs')?.dim, false);
  assert.equal(byId.get('src/api/server.rs')?.dim, true);
  assert.equal(byId.has('main.rs'), false, 'main.rs is not a neighbour of src/db');
  assert.equal(v.title, 'Files in src/db');
});

test('file view nests directory groups and labels them relative to the parent group', () => {
  const raw = sample();
  raw.nodes.push(
    { id: 'src/a.rs', kind: 'file', name: 'a.rs', file: 'src/a.rs', line: 1, end_line: 1 },
    { id: 'src/x/y/z/deep.rs', kind: 'file', name: 'deep.rs', file: 'src/x/y/z/deep.rs', line: 1, end_line: 1 },
  );
  const v = new CodeGraph(raw).build(all({ mode: 'files' }), 100);
  const byId = new Map(v.nodes.map((n) => [n.id, n]));
  assert.equal(byId.get('dir:src')?.parent, undefined);
  assert.equal(byId.get('dir:src/api')?.parent, 'dir:src');
  assert.equal(byId.get('dir:src/api')?.label, 'api');
  // Intermediate directories without files get no group.
  assert.equal(byId.has('dir:src/x'), false);
  assert.equal(byId.get('dir:src/x/y/z')?.label, 'x/y/z');
  assert.equal(byId.get('dir:src/x/y/z')?.path, 'src/x/y/z');
  // Top-level files are not grouped.
  assert.equal(byId.get('main.rs')?.parent, undefined);
});

test('focus view walks the neighbourhood and nests symbols in files', () => {
  const g = new CodeGraph(sample());
  const v = g.build(all({ mode: 'focus', center: 'src/api/server.rs::Server::run', depth: 1 }), 100);
  const ids = v.nodes.map((n) => n.id).sort();
  // run: contained by Server, calls Store::get. Files appear as groups.
  assert.deepEqual(ids, [
    'src/api/server.rs',
    'src/api/server.rs::Server',
    'src/api/server.rs::Server::run',
    'src/db/store.rs',
    'src/db/store.rs::Store::get',
  ]);
  assert.equal(v.nodes.find((n) => n.focus)?.id, 'src/api/server.rs::Server::run');
  assert.equal(v.nodes.find((n) => n.id === 'src/db/store.rs::Store::get')?.parent, 'src/db/store.rs');

  const incoming = g.build(
    all({ mode: 'focus', center: 'src/db/store.rs::Store::get', direction: 'in', edgeKinds: ['calls'] }),
    100,
  );
  assert.deepEqual(incoming.edges.map((e) => `${e.source}>${e.target}`), [
    'src/api/server.rs::Server::run>src/db/store.rs::Store::get',
  ]);
});

test('focus view does not follow contains beyond the center', () => {
  const g = new CodeGraph(sample());
  // From Server::run at depth 2: Server is reached via contains, but its other children are not
  // pulled in through it, and the file is only a group.
  const v = g.build(all({ mode: 'focus', center: 'src/api/server.rs::Server::run', depth: 2 }), 100);
  assert.ok(!v.nodes.some((n) => n.id === 'ext:serde'));
  // Store is reached from Server via references at depth 2.
  assert.ok(v.nodes.some((n) => n.id === 'src/db/store.rs::Store'));
});

test('focus view truncates at maxNodes and reports it', () => {
  const g = new CodeGraph(sample());
  const v = g.build(all({ mode: 'focus', center: 'src/api/server.rs', depth: 3 }), 2);
  assert.ok(v.truncated);
  assert.equal(v.truncated!.shown, 2);
  assert.ok(v.truncated!.total > 2);
});

test('module view truncation keeps the most connected nodes', () => {
  const g = new CodeGraph(sample());
  const v = g.build(all({ mode: 'modules', depth: 2 }), 2);
  assert.deepEqual(v.nodes.map((n) => n.id).sort(), ['dir:src/api', 'dir:src/db']);
  assert.deepEqual(v.truncated, { shown: 2, total: 3 });
});

test('unknown focus center gives an empty view', () => {
  const g = new CodeGraph(sample());
  assert.equal(g.build(all({ mode: 'focus', center: 'missing' }), 10).nodes.length, 0);
});

test('details counts relations by kind', () => {
  const g = new CodeGraph(sample());
  const d = g.details('src/db/store.rs::Store::get')!;
  assert.deepEqual(d.incoming, { contains: 1, calls: 1 });
  assert.deepEqual(d.outgoing, {});
});

/** The sample as a v2 graph: api + main in community 0, db in community 1. */
function withCommunities(): RawGraph {
  const g = sample();
  g.version = 2;
  g.communities = [
    { label: 'src/api', size: 4 },
    { label: 'src/db', size: 3 },
  ];
  const of = [0, 0, 0, 1, 1, 1, undefined, 0];
  g.nodes.forEach((n, i) => {
    if (of[i] !== undefined) {
      n.community = of[i];
    }
  });
  return g;
}

test('views carry communities and list them for the legend', () => {
  const g = new CodeGraph(withCommunities());
  const files = g.build(all({ mode: 'files', showExternal: true }), 100);
  const byId = new Map(files.nodes.map((n) => [n.id, n]));
  assert.equal(byId.get('src/api/server.rs')?.community, 0);
  assert.equal(byId.get('src/db/store.rs')?.community, 1);
  assert.equal(byId.get('ext:serde')?.community, undefined);
  assert.deepEqual(files.communities, [
    { id: 0, label: 'src/api', size: 4 },
    { id: 1, label: 'src/db', size: 3 },
  ]);

  const focus = g.build(all({ mode: 'focus', center: 'src/db/store.rs::Store::get', depth: 1 }), 100);
  const f = new Map(focus.nodes.map((n) => [n.id, n]));
  assert.equal(f.get('src/db/store.rs::Store::get')?.community, 1);
  assert.equal(f.get('src/api/server.rs::Server::run')?.community, 0);
  assert.equal(f.get('src/api/server.rs')?.community, 0, 'enclosing file group');

  assert.deepEqual(g.details('src/db/store.rs::Store')?.community, { id: 1, label: 'src/db', size: 3 });
});

test('a module takes the most common community of its files', () => {
  const raw = withCommunities();
  // Two more files in src/db, one of them in community 0: db stays 1 (2 vs 1).
  raw.nodes.push(
    { id: 'src/db/a.rs', kind: 'file', name: 'a.rs', file: 'src/db/a.rs', line: 1, end_line: 1, community: 0 },
    { id: 'src/db/b.rs', kind: 'file', name: 'b.rs', file: 'src/db/b.rs', line: 1, end_line: 1, community: 1 },
  );
  const m = new CodeGraph(raw).build(all({ mode: 'modules', depth: 2 }), 100);
  const byId = new Map(m.nodes.map((n) => [n.id, n]));
  assert.equal(byId.get('dir:src/db')?.community, 1);
  assert.equal(byId.get('dir:src/api')?.community, 0);

  // A tie goes to the lower (larger) community.
  raw.nodes.pop();
  const tie = new CodeGraph(raw).build(all({ mode: 'modules', depth: 2 }), 100);
  assert.equal(tie.nodes.find((n) => n.id === 'dir:src/db')?.community, 0);
});

test('v1 graphs have no communities', () => {
  const g = new CodeGraph(sample());
  const view = g.build(all({ mode: 'files' }), 100);
  assert.equal(view.communities, undefined);
  assert.ok(view.nodes.every((n) => n.community === undefined));
  assert.equal(g.details('src/db/store.rs::Store')?.community, undefined);
});

const FIELD = 'src/db/store.rs::Store::size';

/** The sample as a v5 graph: Server::run reads and writes the new field Store::size. */
function withField(): CodeGraph {
  const g = sample();
  g.version = 5;
  const field = g.nodes.length;
  g.nodes.push({ id: FIELD, kind: 'field', name: 'size', file: 'src/db/store.rs', line: 3, end_line: 3, parent: 4 });
  g.edges.push(
    { from: 4, to: field, kind: 'contains', count: 1, line: 3 },
    { from: 2, to: field, kind: 'reads', count: 2, line: 13 },
    { from: 2, to: field, kind: 'writes', count: 1, line: 14 },
  );
  return CodeGraph.parse(JSON.stringify(g));
}

test('focus view hides fields unless asked', () => {
  const g = withField();
  const focus = (over: Partial<ViewParams>) => g.build(all({ mode: 'focus', depth: 1, ...over }), 100);
  const accesses = (over: Partial<ViewParams>) =>
    focus(over).edges.filter((e) => e.target === FIELD && e.kind !== 'contains').map((e) => `${e.source}:${e.kind}`);

  const store = 'src/db/store.rs::Store';
  const run = 'src/api/server.rs::Server::run';
  for (const center of [store, run]) {
    assert.ok(!focus({ center }).nodes.some((n) => n.id === FIELD));
    assert.deepEqual(accesses({ center }), []);
    assert.equal(focus({ center, showFields: true }).nodes.find((n) => n.id === FIELD)?.kind, 'field');
  }
  assert.deepEqual(accesses({ center: run, showFields: true }), [`${run}:reads`, `${run}:writes`]);
  assert.deepEqual(accesses({ center: run, showFields: true, edgeKinds: ['writes'] }), [`${run}:writes`]);
  // A field focused on explicitly is drawn anyway, with who uses it.
  assert.deepEqual(accesses({ center: FIELD }), [`${run}:reads`, `${run}:writes`]);
});

test('a hidden field does not count against maxNodes', () => {
  const g = withField();
  const params = all({ mode: 'focus', center: 'src/db/store.rs::Store::get', edgeKinds: ['calls', 'reads'], depth: 2 });
  assert.equal(g.build(params, 2).truncated, undefined);
  assert.deepEqual(g.build({ ...params, showFields: true }, 2).truncated, { shown: 2, total: 3 });
});

test('module and file views count fields and their accesses only when shown', () => {
  const g = withField();
  for (const mode of ['modules', 'files'] as const) {
    const accesses = (showFields: boolean) =>
      g
        .build(all({ mode, showFields }), 100)
        .edges.filter((e) => e.kind === 'reads' || e.kind === 'writes')
        .map((e) => `${e.kind}:${e.count}`);
    assert.deepEqual(accesses(false), [], mode);
    assert.deepEqual(accesses(true), ['reads:2', 'writes:1'], mode);
  }
  const size = (showFields: boolean) =>
    g.build(all({ mode: 'files', showFields }), 100).nodes.find((n) => n.id === 'src/db/store.rs')?.size;
  assert.equal(size(false), 2);
  assert.equal(size(true), 3);
});

test('search finds fields only when shown', () => {
  const g = withField();
  assert.deepEqual(g.search('size'), []);
  assert.deepEqual(g.search('size', 50, true).map((n) => n.id), [FIELD]);
});

test('symbolAt gives the owner of a field until fields are shown', () => {
  const g = withField();
  const at = (showFields?: boolean) => g.symbolAt('src/db/store.rs', 3, showFields)?.id;
  assert.equal(at(), 'src/db/store.rs::Store');
  assert.equal(at(false), 'src/db/store.rs::Store');
  assert.equal(at(true), FIELD);
});

test('details tell whether a symbol contains fields', () => {
  const g = withField();
  assert.equal(g.details('src/db/store.rs::Store')?.containsFields, true);
  // A type with only methods, the file around the type, a function that uses the field.
  for (const id of ['src/api/server.rs::Server', 'src/db/store.rs', 'src/api/server.rs::Server::run']) {
    assert.equal(g.details(id)?.containsFields, false, id);
  }
});

test('the webview knows every edge kind', () => {
  const source = (...file: string[]) => fs.readFileSync(path.join(__dirname, '..', '..', ...file), 'utf8');
  const [panel, script, css] = [source('src', 'graphPanel.ts'), source('media', 'main.js'), source('media', 'main.css')];
  for (const kind of EDGE_KINDS) {
    assert.ok(panel.includes(`type="checkbox" value="${kind}" checked`), `${kind} filter`);
    // The edge colour in the script and the swatch colour in the CSS are the same.
    const color = script.match(new RegExp(`EDGE_COLORS = \\{[^}]*\\b${kind}: '(#\\w+)'`))?.[1];
    assert.ok(color && css.includes(`.e-${kind} { background: ${color}; }`), `${kind} colour`);
  }
  assert.match(panel, /<input type="checkbox" id="showFields">/);
  assert.match(script, /showFields: false/);
});

test('v3 edge confidence marks guessed edges as ambiguous', () => {
  const raw = sample();
  raw.version = 3;
  raw.edges[6] = { from: 1, to: 4, kind: 'references', count: 1, line: 4, confidence: 'ambiguous' };
  raw.edges[5] = { ...raw.edges[5], confidence: 'inferred' };
  const g = CodeGraph.parse(JSON.stringify(raw));
  const view = g.build(all({ mode: 'focus', center: 'src/api/server.rs::Server', depth: 1 }), 100);
  const ref = view.edges.find((e) => e.kind === 'references');
  assert.equal(ref?.ambiguous, true);
  const calls = g.build(all({ mode: 'focus', center: 'src/api/server.rs::Server::run', depth: 1 }), 100);
  assert.equal(calls.edges.find((e) => e.kind === 'calls')?.ambiguous, undefined, 'inferred is not dashed');
});
