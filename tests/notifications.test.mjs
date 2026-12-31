import assert from 'node:assert/strict';
import test from 'node:test';
import qrcode from 'qrcode-generator';

import { createNotices } from '../desktop-ui/notices.mjs';
import { createToasts } from '../desktop-ui/toast.mjs';

// ── 最小 DOM 桩：只实现通知模块用到的接口 ──────────────────
class ClassList {
  constructor(el) { this.el = el; this.tokens = new Set(); }
  sync() { this.el._className = [...this.tokens].join(' '); }
  add(...names) { for (const name of names) this.tokens.add(name); this.sync(); }
  remove(...names) { for (const name of names) this.tokens.delete(name); this.sync(); }
  toggle(name, force) {
    const on = force === undefined ? !this.tokens.has(name) : force;
    if (on) this.tokens.add(name); else this.tokens.delete(name);
    this.sync();
    return on;
  }
  contains(name) { return this.tokens.has(name); }
}

class StubElement {
  constructor(tag = 'div') {
    this.tagName = String(tag).toUpperCase();
    this.children = [];
    this.dataset = {};
    this.attributes = {};
    this.listeners = new Map();
    this.classList = new ClassList(this);
    this.hidden = false;
    this.textContent = '';
    this.html = '';
    this.type = '';
    this.parent = null;
  }
  set className(value) { this.classList.tokens = new Set(String(value).split(/\s+/).filter(Boolean)); this.classList.sync(); }
  get className() { return this._className ?? ''; }
  set innerHTML(value) { this.html = String(value); }
  get innerHTML() { return this.html; }
  setAttribute(name, value) { this.attributes[name] = String(value); if (name === 'class') this.className = value; }
  getAttribute(name) { return this.attributes[name] ?? null; }
  get parentNode() { return this.parent; }
  append(...nodes) { for (const node of nodes) { node.remove(); node.parent = this; this.children.push(node); } }
  appendChild(node) { this.append(node); return node; }
  remove() {
    if (!this.parent) return;
    const index = this.parent.children.indexOf(this);
    if (index >= 0) this.parent.children.splice(index, 1);
    this.parent = null;
  }
  addEventListener(type, fn) {
    const list = this.listeners.get(type) ?? [];
    if (!list.includes(fn)) list.push(fn);
    this.listeners.set(type, list);
  }
  removeEventListener(type, fn) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter((listener) => listener !== fn));
  }
  dispatch(type, event = {}) {
    for (const fn of [...(this.listeners.get(type) ?? [])]) fn({ type, currentTarget: this, ...event });
  }
  focus() {}
  matches(selector) {
    return selector === ':popover-open' && !!this.popoverOpen;
  }
  showPopover() { this.popoverOpen = true; }
  hidePopover() { this.popoverOpen = false; }
}

globalThis.document = {
  createElement: (tag) => new StubElement(tag),
  createRange: () => ({ selectNodeContents() {} }),
};

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const contentOf = (toast) => toast.children[1];
const headOf = (toast) => contentOf(toast).children[0];

test('toast 同时最多显示 max 条，其余排队', () => {
  const host = new StubElement('div');
  const toasts = createToasts(host, { max: 2, exitMs: 0 });
  toasts.info('第一条');
  toasts.info('第二条');
  toasts.info('第三条');
  assert.equal(host.children.length, 2);
  toasts.dismissAll();
  assert.equal(host.children.length, 0);
});

test('toast 合并重复消息并显示计数', () => {
  const host = new StubElement('div');
  const toasts = createToasts(host, { exitMs: 0, max: 3 });
  toasts.info({ heading: '同步', message: '已完成' });
  toasts.info({ heading: '同步', message: '已完成' });
  assert.equal(host.children.length, 1);
  const count = headOf(host.children[0]).children[1];
  assert.equal(count.hidden, false);
  assert.equal(count.textContent, '×2');
});

test('toast 用 popover 打开，才能盖住原生对话框', () => {
  const host = new StubElement('div');
  const toasts = createToasts(host, { max: 1, exitMs: 0 });
  toasts.info('第一条');
  assert.equal(host.popoverOpen, true);
  toasts.dismissAll();
  assert.equal(host.popoverOpen, false);
});

test('重复消息不会打断正在展开的详情', () => {
  const host = new StubElement('div');
  const toasts = createToasts(host, { max: 3, exitMs: 0 });
  toasts.error({ heading: '释放失败', message: '拒绝访问', details: '拒绝访问\n路径: D:/a.txt' });
  const content = contentOf(host.children[0]);
  content.children[3].dispatch('click');
  assert.equal(content.children[2].hidden, false);
  toasts.error({ heading: '释放失败', message: '拒绝访问', details: '拒绝访问\n路径: D:/a.txt' });
  assert.equal(content.children[2].hidden, false, '重复消息不应收起已展开的详情');
});

test('toast 到时自动消失', async () => {
  const host = new StubElement('div');
  const toasts = createToasts(host, { exitMs: 0, max: 3 });
  toasts.info({ message: '短暂提示', duration: 20 });
  assert.equal(host.children.length, 1);
  await sleep(80);
  assert.equal(host.children.length, 0);
});

test('error toast 可展开详情', () => {
  const host = new StubElement('div');
  const toasts = createToasts(host, { exitMs: 0, max: 3 });
  toasts.error({ heading: '释放失败', message: '拒绝访问', details: '拒绝访问\n路径: D:/a.txt' });
  const toast = host.children[0];
  const content = contentOf(toast);
  const details = content.children[2];
  const toggle = content.children[3];
  assert.equal(details.hidden, true);
  toggle.dispatch('click');
  assert.equal(details.hidden, false);
  assert.equal(toast.classList.contains('is-expanded'), true);
  assert.equal(toggle.textContent, '收起');
});

function stubDialog() {
  const dialog = new StubElement('dialog');
  dialog.open = false;
  dialog.showModal = function showModal() { this.open = true; };
  dialog.close = function close() { this.open = false; this.dispatch('close'); };
  const ids = ['notice-title', 'notice-body', 'notice-icon', 'notice-confirm', 'notice-copy'];
  const elements = new Map(ids.map((id) => [`#${id}`, new StubElement('div')]));
  dialog.querySelector = (selector) => elements.get(selector);
  return { dialog, elements };
}

test('分享二维码与复制内容一致，关闭后清空，普通通知不显示码', t => {
  const {dialog,elements} = stubDialog();
  const canvas = {style:{},getContext: () => ({fillRect() {}})};
  const panel = {querySelector: () => canvas};
  elements.set('#notice-qr',panel);
  const code = 'RS4-' + 'A9_b-'.repeat(100);
  const original = globalThis.qrcode;
  t.after(()=>{globalThis.qrcode = original;});
  let encoded;
  globalThis.qrcode = (...args) => {
    const qr = qrcode(...args);
    const add = qr.addData;
    qr.addData = value => { encoded = value; add(value); };
    return qr;
  };
  const notices = createNotices(dialog);
  notices.dialog({message:code,copy:code,qr:true});
  assert.equal(encoded,elements.get('#notice-copy').dataset.copy);
  assert.ok(canvas.width > 0 && canvas.height === canvas.width);
  assert.equal(panel.hidden,false);
  dialog.close();
  assert.equal(canvas.width,0);
  notices.dialog({message:'Done'});
  assert.equal(panel.hidden,true);
});

test('toast 跟随最上层模态框，关闭后恢复原位置', () => {
  const body = new StubElement('body');
  const host = new StubElement('div');
  body.append(host);
  const toasts = createToasts(host, { exitMs: 0 });
  const toast = toasts.info({ message: '状态', duration: 0 });

  const { dialog: setup } = stubDialog();
  setup.showModal();
  toasts.attachToModal(setup);
  assert.equal(host.parentNode, setup);
  assert.equal(host.popoverOpen, true);

  const { dialog } = stubDialog();
  const notices = createNotices(dialog, toasts);
  notices.error('下载失败', '连接超时', { blocking: true });
  notices.error('释放失败', '拒绝访问', { blocking: true });
  assert.equal(host.parentNode, dialog);
  dialog.close();
  assert.equal(host.parentNode, dialog, '队列里的下一条通知仍是最上层模态框');
  dialog.close();
  assert.equal(host.parentNode, setup);
  setup.close();
  assert.equal(host.parentNode, body);
  assert.equal(host.children[0], toast);
  assert.equal(host.popoverOpen, true);
});

function fakeToasts() {
  const calls = [];
  const record = (tone) => (payload) => calls.push({ tone, payload });
  return { calls, info: record('info'), success: record('success'), warn: record('warn'), error: record('error') };
}

test('非阻塞错误走 toast，阻塞错误走对话框', () => {
  const { dialog, elements } = stubDialog();
  const toasts = fakeToasts();
  const notices = createNotices(dialog, toasts);

  notices.error('需要设备配对地址', '请输入设备 ID@IP:端口。');
  assert.equal(dialog.open, false);
  assert.equal(toasts.calls.length, 1);
  assert.equal(toasts.calls[0].tone, 'error');
  assert.equal(toasts.calls[0].payload.heading, '需要设备配对地址');

  notices.error('下载失败', new Error('连接超时'), { blocking: true });
  assert.equal(dialog.open, true);
  assert.equal(elements.get('#notice-title').textContent, '下载失败');
  assert.equal(dialog.dataset.tone, 'error');
  assert.equal(elements.get('#notice-copy').hidden, false);
  assert.equal(elements.get('#notice-copy').dataset.copy, '连接超时');
  assert.equal(elements.get('#notice-body').textContent, '连接超时');
});

test('阻塞错误排队，关闭后依次展示', () => {
  const { dialog, elements } = stubDialog();
  const notices = createNotices(dialog, fakeToasts());

  notices.error('下载失败', '连接超时', { blocking: true });
  notices.error('释放空间失败', '拒绝访问', { blocking: true });
  assert.match(elements.get('#notice-confirm').textContent, /还有 1 条/);

  dialog.close();
  assert.equal(dialog.open, true);
  assert.equal(elements.get('#notice-title').textContent, '释放空间失败');
  assert.equal(elements.get('#notice-confirm').textContent, '知道了');

  dialog.close();
  assert.equal(dialog.open, false);
});

test('配对结果保留阻塞对话框并支持复制', () => {
  const { dialog, elements } = stubDialog();
  const notices = createNotices(dialog, fakeToasts());

  notices.dialog({ heading: '同步文件夹已添加', message: '配对地址：node@1.2.3.4:48222', tone: 'success', copy: 'node@1.2.3.4:48222' });
  assert.equal(dialog.open, true);
  assert.equal(dialog.dataset.tone, 'success');
  assert.equal(elements.get('#notice-copy').hidden, false);
  assert.equal(elements.get('#notice-copy').dataset.copy, 'node@1.2.3.4:48222');
  assert.equal(elements.get('#notice-title').textContent, '同步文件夹已添加');
});

test('pending 走 toast，不再阻塞', () => {
  const { dialog } = stubDialog();
  const toasts = fakeToasts();
  const notices = createNotices(dialog, toasts);
  notices.pending('清理缩略图');
  assert.equal(dialog.open, false);
  assert.equal(toasts.calls[0].tone, 'info');
  assert.equal(toasts.calls[0].payload.message, '「清理缩略图」暂不可用');
});
