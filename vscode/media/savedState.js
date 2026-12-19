// The webview state saved by VS Code, brought up to date. Pure: loaded by the webview before
// main.js and by the unit tests.
'use strict';

/**
 * The state to start from: `saved` (if any) over `defaults`. Parameters saved before fields
 * existed have no `showFields` and could not choose `fieldEdgeKinds`, so these are turned on.
 */
function restoreState(defaults, saved, fieldEdgeKinds) {
  const state = Object.assign({}, defaults, saved);
  const upgrade = (params) =>
    'showFields' in params
      ? params
      : Object.assign({}, params, {
        showFields: false,
        edgeKinds: [...new Set([...params.edgeKinds, ...fieldEdgeKinds])],
      });
  state.params = upgrade(state.params);
  state.history = state.history.map(upgrade);
  return state;
}

if (typeof module !== 'undefined') {
  module.exports = { restoreState };
}
