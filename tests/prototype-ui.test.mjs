import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { indexTree, parseAttribute } from '../desktop-ui/prototype-bridge.mjs';

const html = readFileSync(new URL('../desktop-ui/index.html', import.meta.url), 'utf8');

test('保留原型入口、设置配置目录与切换确认', () => {
  assert.match(html, /data-on-click="openAddRepoModal\(\)"/);
  assert.match(html, /添加同步文件夹/);
  assert.doesNotMatch(html, /发布文件夹/);
  assert.doesNotMatch(html, /networkIndicator|P2P · 本机/);
  for (const name of ['general', 'index', 'security', 'network']) {
    assert.match(html, new RegExp(`id="sec-${name}"`));
    assert.match(html, new RegExp(`scrollToSettingsSection\\('${name}'\\)`));
  }
  for (const id of ['newRepoAuthFields', 'newRepoBlockPwdRow', 'autoEvictSubPanel', 'cfapiSubPanel', 'storageFormatModal']) {
    assert.match(html, new RegExp(`id="${id}"`));
  }
  assert.doesNotMatch(html, /\son(?:click|input|change|scroll)=|src="https:/);
});

test('原型事件只解析有限参数并保留调用顺序', () => {
  const event = {};
  const element = { value: '待同步', checked: true };
  assert.deepEqual(parseAttribute("startDownload('entry-1', event); closeContextMenu()", event, element), [
    { name: 'startDownload', args: ['entry-1', event] },
    { name: 'closeContextMenu', args: [] },
  ]);
  assert.deepEqual(parseAttribute('toggleAutoEvict(this.checked)', event, element)[0].args, [true]);
  assert.throws(() => parseAttribute('handleSearchInput(document.cookie)', event, element));
});

const appSource = readFileSync(new URL('../desktop-ui/app.mjs', import.meta.url), 'utf8');
const prototypeSource = readFileSync(new URL('../desktop-ui/prototype.js', import.meta.url), 'utf8');
const toastSource = readFileSync(new URL('../desktop-ui/toast.mjs', import.meta.url), 'utf8');
const noticesSource = readFileSync(new URL('../desktop-ui/notices.mjs', import.meta.url), 'utf8');

test('通知系统只保留 toast 与阻塞对话框两套', () => {
  assert.match(html, /href="notifications\.css"/);
  assert.match(html, /id="toastContainer" class="rs-toast-host"/);
  assert.match(html, /id="toastContainer"[^>]*aria-live="polite"/);
  assert.match(html, /id="notice-icon"/);
  assert.match(html, /id="notice-copy"/);
  assert.doesNotMatch(html, /fixed top-14 right-4 z-50/);

  assert.match(toastSource, /export function createToasts/);
  assert.doesNotMatch(prototypeSource, /function showToast/);
  assert.doesNotMatch(appSource, /showToast\(/);
  assert.match(appSource, /createToasts\(byId\('toastContainer'\)\)/);
  assert.match(appSource, /notices\.error\('下载失败', error, \{ blocking: true \}\)/);
  assert.match(noticesSource, /blocking = false/);

  // 弹窗（z-50）里触发的校验提示必须浮在弹窗之上，否则用户根本看不到。
  const css = readFileSync(new URL('../desktop-ui/notifications.css', import.meta.url), 'utf8');
  const zIndex = Number(/\.rs-toast-host\s*\{[^}]*z-index:\s*(\d+)/.exec(css)?.[1]);
  assert.ok(zIndex > 50, `toast 层级 ${zIndex} 应高于弹窗`);
  assert.match(html, /id="ipConnectModal" class="hidden fixed inset-0 z-50/);
});

test('实际索引映射为原型的目录树并保留展开状态', () => {
  const entries = [
    { path: '相册/样片.png', size: 12, local: true, has_preview: true },
    { path: '相册/远端.jpg', size: 20, local: false, has_preview: true },
  ];
  const identify = (repo, file) => `${repo}:${file}`;
  const [folder] = indexTree(entries, 'incoming', identify, new Set(['incoming:dir:相册']));
  assert.equal(folder.expanded, true);
  assert.equal(folder.children[0].availability, 'local');
  assert.deepEqual(folder.children[0].devices, ['本机', '发布端']);
  assert.equal(folder.children[1].availability, 'cloud');
  assert.equal(folder.children[1].hasPreview, true);
});
