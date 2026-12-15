import test from 'node:test';
import assert from 'node:assert/strict';
import { webBridge } from '../desktop-ui/web.mjs';

test('login accepts password-manager values without key events or a modal dialog', async t => {
  const form = {}, button = {}, status = {}, token = {};
  const shell = { style: { display: 'flex' } };
  const login = {
    style: {},
    querySelector: key => ({form, button, small: status})[key],
    remove() { this.removed = true; }
  };
  const calls = [];
  const document = {
    querySelectorAll: () => [shell],
    querySelector: () => ({append() {}}),
    getElementById: id => id === 'server-token' ? token : {},
    createElement: tag => tag === 'main' ? login : { style: {} },
    body: { append(node) { assert.equal(node, login); } }
  };
  const previous = { document: globalThis.document, fetch: globalThis.fetch };
  t.after(() => Object.assign(globalThis, previous));
  globalThis.document = document;
  globalThis.fetch = async (url, options) => {
    calls.push({url, ...options});
    return {ok: calls.length > 1, status: 401, json: async () => ({root: '/test'})};
  };
  const bridge = webBridge();
  assert.match(login.innerHTML, /name="password" type="password" required autocomplete="current-password"/);
  assert.equal(shell.style.display, 'none');
  token.value = 'invalid';
  await form.onsubmit({preventDefault() {}});
  assert.equal(login.removed, undefined);
  assert.equal(button.disabled, false);
  token.value = 'filled';
  await form.onsubmit({preventDefault() {}});
  await bridge.ready;
  assert.equal(calls[1].url, '/api/status');
  assert.equal(calls[1].headers.Authorization, 'Bearer filled');
  assert.equal(calls[1].body, '{}');
  assert.equal(token.value, '');
  assert.equal(login.removed, true);
  assert.equal(shell.style.display, 'flex');
});
