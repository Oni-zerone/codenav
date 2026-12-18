import assert from 'node:assert/strict';
import * as path from 'node:path';
import { test } from 'node:test';

interface Params {
  mode: string;
  edgeKinds: string[];
  showFields?: boolean;
}
interface State {
  params: Params;
  layout: string;
  history: Params[];
}

// A plain webview script: not compiled, so loaded from media/.
const { restoreState } = require(path.join(__dirname, '..', '..', 'media', 'savedState.js')) as {
  restoreState(defaults: State, saved: Partial<State> | undefined, fieldEdgeKinds: string[]): State;
};

const defaults: State = {
  params: { mode: 'modules', edgeKinds: ['calls', 'reads', 'writes', 'contains'], showFields: false },
  layout: 'fcose',
  history: [],
};
const restore = (saved?: Partial<State>) => restoreState(defaults, saved, ['reads', 'writes']);

test('without a saved state the defaults apply', () => {
  assert.deepEqual(restore(), defaults);
});

test('a state saved before fields existed gets their edge kinds, fields still hidden', () => {
  const saved = {
    params: { mode: 'focus', edgeKinds: ['calls', 'contains'] },
    history: [{ mode: 'files', edgeKinds: ['imports'] }],
  };
  const state = restore(saved);
  assert.deepEqual(state, {
    params: { mode: 'focus', edgeKinds: ['calls', 'contains', 'reads', 'writes'], showFields: false },
    layout: 'fcose',
    history: [{ mode: 'files', edgeKinds: ['imports', 'reads', 'writes'], showFields: false }],
  });
  // Upgraded once: a filter turned off afterwards stays off.
  state.params.edgeKinds = ['calls'];
  assert.deepEqual(restore(state).params.edgeKinds, ['calls']);
});

test('a state that knows about fields is kept as it is', () => {
  for (const showFields of [false, true]) {
    const saved = { params: { mode: 'focus', edgeKinds: ['calls'], showFields }, layout: 'grid', history: [] };
    assert.deepEqual(restore(saved), saved);
  }
});
