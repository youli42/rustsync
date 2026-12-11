import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { indexTree, parseAttribute } from '../desktop-ui/prototype-bridge.mjs';

const html = readFileSync(new URL('../desktop-ui/index.html', import.meta.url), 'utf8');
const prototypeSource = readFileSync(new URL('../desktop-ui/prototype.js', import.meta.url), 'utf8');

test('软件设置从侧栏进入，仓库设置从各自菜单进入', () => {
  assert.match(html, /data-on-click="openAddRepoModal\(\)"/);
  assert.match(html, /<details class="repo-menu relative">[\s\S]*?创建共享文件夹[\s\S]*?打开其他人的共享[\s\S]*?<\/details>/);
  assert.match(html, /id="settingsNavBtn"\s+data-on-click="openAppSettings\(\)"/);
  assert.match(prototypeSource, /class="repo-menu[\s\S]*?data-on-click="openRepoSettings\('/);
  assert.match(html, /data-settings-scope="app"[\s\S]*?id="listenStatus"/);
  assert.match(html, /data-settings-scope="repo"[\s\S]*?id="backupDeleted"/);
  assert.match(html, /创建共享文件夹/);
  assert.match(html, /统一监听状态[\s\S]*?id="listenStatus"/);
  assert.doesNotMatch(html, /发布文件夹|networkIndicator|P2P · 本机|storageFormatModal/);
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
const toastSource = readFileSync(new URL('../desktop-ui/toast.mjs', import.meta.url), 'utf8');
const noticesSource = readFileSync(new URL('../desktop-ui/notices.mjs', import.meta.url), 'utf8');

test('创建只选目录，分享时选择共享码类型，接收时选择存放位置', () => {
  const settings = html.match(/<form id="listenSettingsForm"[\s\S]*?<\/form>/)?.[0];
  const wizard = html.match(/<form id="share-setup-form"[\s\S]*?<\/form>/)?.[0];
  assert.match(settings, /id="configuredListenAddress"/);
  assert.match(settings, /id="configuredListenPort"/);
  assert.deepEqual([...wizard.matchAll(/<(?:input|textarea) id="([^"]+)"/g)].map((match) => match[1]), [
    'newRepoPathInput',
  ]);
  assert.doesNotMatch(wizard, /共享码|data-share-code/);
  assert.match(appSource, /invoke\('start_share', \{ directory \}\)/);
  assert.match(appSource, /invoke\('configure_listener'/);
  assert.match(html, /id="ipConnectModal"[\s\S]*id="receivePath"/);
  assert.match(html, /id="share-options"[\s\S]*data-share-code="temporary"[\s\S]*data-share-code="permanent"/);
});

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
  assert.match(appSource, /notices\.error\('打开文件失败', error, \{ blocking: true \}\)/);
  assert.match(noticesSource, /blocking = false/);

  // 原生 <dialog> 在 top layer，普通 z-index 压不上去：toast 必须走 popover。
  assert.match(html, /id="toastContainer"[^>]*popover="manual"/);
  const css = readFileSync(new URL('../desktop-ui/notifications.css', import.meta.url), 'utf8');
  assert.match(css, /\.rs-toast-host:popover-open\s*\{\s*display:\s*flex/);
  assert.match(toastSource, /showPopover\(\)/);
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
