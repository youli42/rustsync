import test from 'node:test';
import assert from 'node:assert/strict';
import { webBridge } from '../desktop-ui/web.mjs';
import { directoryPicker } from '../desktop-ui/server-directory-picker.mjs';

function pickerFixture(t, purpose) {
  const previous = globalThis.document;
  t.after(() => { globalThis.document = previous; });
  const fields = new Map(), calls = [];
  const element = () => ({
    children: [], value: '', add() {}, focus() {}, setAttribute() {}, showModal() {}, remove() {},
    append(node) { this.children.push(node); },
    replaceChildren() { this.children = []; },
    close() { this.onclose(); },
    querySelector(key) {
      if (!fields.has(key)) fields.set(key,element());
      return fields.get(key);
    }
  });
  globalThis.document = {createElement:element, body:element()};
  const source = {value:'',options:[]}, input = {value:'',dispatchEvent() {}};
  const selected = directoryPicker(async (cmd,args) => {
    calls.push({cmd,...args});
    if (cmd === 'create_directory' && args.name === '占用') throw Error('同名文件或目录已存在');
    return {path:(args.disk || '/data') + '/' + args.directory, writable:true,
      reason:!args.directory && purpose==='join' ? '请选择子目录' : null,
      entries:[{name:'已用',enter:false},{name:'相册',enter:true}]};
  },source,input,purpose);
  return {get:key=>fields.get(key),calls,source,input,selected};
}

test('选择服务器目录时独立换盘、进入子目录、创建、重名重试和确认', async t => {
  const {get,calls,source,input,selected} = pickerFixture(t,'join');
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(get('[data-use]').disabled,true);
  get('select').value='/archive';
  await get('select').onchange();
  assert.equal(get('.directory-list').children[0].disabled,true);
  await get('.directory-list').children[1].onclick();
  assert.equal(source.value,'');
  assert.equal(calls.at(-1).directory,'相册');
  const create = async value => {
    get('[data-new]').onclick();
    get('form input').value=value;
    await get('form').onsubmit({preventDefault(){}});
  };
  await create('../escape');
  assert.equal(calls.length,3);
  await create('占用');
  assert.match(get('[role=status]').textContent,/已存在/);
  await create('新目录');
  assert.deepEqual(calls.at(-2),{cmd:'create_directory',disk:'/archive',purpose:'join',directory:'相册',name:'新目录'});
  get('[data-use]').onclick();
  assert.equal(await selected,'相册/新目录');
  assert.equal(input.value,'相册/新目录');
  assert.equal(source.value,'/archive');
});

test('迁移只选择父目录，不提前创建目标，取消选择不改变表单', async t => {
  const {get,calls,selected} = pickerFixture(t,'migrate');
  await new Promise(resolve=>setImmediate(resolve));
  for (const name of ['', '已用','a/b','..','目标']) {
    get('[data-target]').value = name;
    get('[data-target]').oninput();
    assert.equal(get('[data-use]').disabled,name!=='目标');
  }
  get('[data-use]').onclick();
  assert.equal(await selected,'目标');
  assert.equal(calls.length,1);
  const other = pickerFixture(t,'default');
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(other.get('[data-use]').disabled,false);
  other.get('select').value='/archive';
  await other.get('select').onchange();
  other.get('[data-cancel]').onclick();
  assert.equal(await other.selected,null);
  assert.equal(other.source.value,'');
});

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
      const input = { value: 'a/b', addEventListener(type, fn) { this[type] = fn; },
        dispatchEvent(event) { this[event.type](); }, parentElement: {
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

for (const local of [true, false]) {
  test(local ? 'portable loopback skips password entry' : 'portable remote exchanges password before API access', async t => {
    const form = {}, button = {}, label = {firstChild: {}}, input = {};
    const login = {style: {}, querySelector: key => ({form, button, label, small: {}})[key], remove() {}};
    const previous = {document: globalThis.document, fetch: globalThis.fetch, location: globalThis.location};
    t.after(() => Object.assign(globalThis, previous));
    globalThis.location = {protocol: 'https:'};
    globalThis.document = {
      querySelectorAll: () => [], querySelector: () => ({append() {}}),
      getElementById: id => id === 'server-token' ? input : {},
      createElement: tag => tag === 'main' ? login : {style: {}}, body: {append() {}}
    };
    const calls = [];
    globalThis.fetch = async (url, options) => {
      calls.push({url, ...options});
      if (url === '/session') {
        if (!local && calls.length === 1) return {ok: false, status: 401};
        return {ok: true, json: async () => 'session-secret'};
      }
      return {ok: true, json: async () => ({})};
    };
    const bridge = webBridge();
    await new Promise(resolve => setImmediate(resolve));
    if (!local) {
      assert.equal(label.firstChild.textContent, '管理密码');
      input.value = ' 中文 password ';
      await form.onsubmit({preventDefault() {}});
      assert.equal(JSON.parse(calls[1].body).password, ' 中文 password ');
    }
    await bridge.ready;
    assert.equal(calls.length, local ? 2 : 3);
    assert.equal(calls.at(-1).url, '/api/status');
    assert.equal(calls.at(-1).headers.Authorization, 'Bearer session-secret');
  });
}

test('服务器状态面板和错误提示跟随暗色主题，文件下载保留原名', async t => {
  const previous = {document: globalThis.document, fetch: globalThis.fetch, location: globalThis.location};
  t.after(() => Object.assign(globalThis, previous));
  const rows = [];
  const body = {replaceChildren() { rows.length = 0; }, append(row) { rows.push(row); }};
  const panel = {
    style: {}, lastElementChild: {}, showModal() {}, remove() {},
    querySelector: key => key === '[role=status]' ? body : {}
  };
  const link = {click() { this.clicked = true; }};
  let badge;
  globalThis.location = {protocol: 'https:'};
  globalThis.document = {
    querySelectorAll: () => [], querySelector: () => ({append(node) { badge = node; }}),
    getElementById: () => ({}), body: {append() {}},
    createElement: tag => ({
      main: {style: {}, querySelector: () => ({}), remove() {}},
      dialog: panel, a: link
    })[tag] ?? {style: {}}
  };
  let requests = 0;
  globalThis.fetch = async url => {
    if (url === '/api/open_file') return {ok: true, blob: async () => new Blob(['photo'])};
    if (url === '/session') return {ok: true, json: async () => 'session'};
    return {ok: true, json: async () => ++requests === 1 ? {} : {
      host: {}, network: {name: 'server', actual: 'local'}, storage: {disk: 'data'},
      repositories: [], issues: ['离线']
    }};
  };
  const bridge = webBridge();
  await bridge.ready;
  badge.onclick();
  await new Promise(resolve => setImmediate(resolve));
  assert.match(panel.className, /dark:bg-slate-900/);
  assert.match(panel.className, /dark:text-slate-200/);
  assert.doesNotMatch(panel.style.cssText, /background:|color:/);
  assert.equal(rows.at(-1).textContent, '离线');
  assert.match(rows.at(-1).className, /dark:text-red-300/);
  const image = await bridge.invoke('image_blob', {id: 'A', path: '相册/图片.png'});
  assert.equal(await image.text(), 'photo');
  assert.equal(link.clicked, undefined);
  t.mock.method(globalThis, 'setTimeout', fn => fn());
  await bridge.invoke('open_file', {id: 'A', path: '相册/图片.png'});
  assert.equal(link.download, '图片.png');
  assert.equal(link.clicked, true);
});
