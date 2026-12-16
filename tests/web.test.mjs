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

test('server disk choices are independent and default uses the configured subdirectory', async t => {
  const {serverStorage} = await import('../desktop-ui/server-storage.mjs');
  const previous = { document: globalThis.document, Option: globalThis.Option };
  t.after(() => Object.assign(globalThis, previous));
  const fields = {};
  globalThis.Option = class {
    constructor(label, value) { Object.assign(this, {label, value}); }
  };
  globalThis.document = {
    getElementById(id) {
      const input = { value: 'a/b', addEventListener() {}, parentElement: {
        before(select) { input.select = select; },
        after(preview) { input.preview = preview; }
      }};
      return fields[id] = input;
    },
    createElement() {
      return { value: '', options: [], setAttribute() {}, replaceChildren() { this.options = []; },
        add(option) { this.options.push(option); } };
    },
    querySelector: () => ({ append() {} })
  };
  const selected = serverStorage({
    disk: '/data', directory: 'default', online: true,
    disks: ['/data', '/archive', '/readonly'].map(root => ({
      root, source: root, free: 4 * 2 ** 30, writable: root !== '/readonly'
    }))
  });
  const {newRepoPathInput: create, receivePath: join} = fields;
  assert.equal(selected('start_share'), undefined);
  assert.equal(create.preview.textContent, '/data/default/a/b');
  assert.equal(join.select.options[3].disabled, true);
  join.select.value = '/archive';
  join.select.onchange();
  assert.equal(selected('join_share'), '/archive');
  assert.equal(join.preview.textContent, '/archive/a/b');
  assert.equal(selected('start_share'), undefined);
});
