import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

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

test('创建和接收时选择同步类型，分享时才选择共享码类型', () => {
  const settings = html.match(/<form id="listenSettingsForm"[\s\S]*?<\/form>/)?.[0];
  const wizard = html.match(/<form id="share-setup-form"[\s\S]*?<\/form>/)?.[0];
  assert.match(settings, /id="configuredListenAddress"/);
  assert.match(settings, /id="configuredListenPort"/);
  assert.deepEqual([...wizard.matchAll(/<(?:input|textarea) id="([^"]+)"/g)].map((match) => match[1]), [
    'newRepoPathInput',
  ]);
  assert.doesNotMatch(wizard, /共享码|data-share-code/);
  assert.match(wizard, /id="publishedMode"[\s\S]*value="selective"/);
  assert.match(html, /id="receiveMode"[\s\S]*value="selective"/);
  assert.match(appSource, /invoke\('start_share', \{ directory, mode:/);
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
  assert.equal(folder.size, undefined);
  assert.equal(folder.availability, undefined);
  assert.equal(folder.children[0].previewType, 'image/png');
  assert.equal(folder.children[1].previewType, 'image/jpeg');
  assert.equal(folder.children[1].previewAfterDownload, false);
});

test('网格和平铺共用展开后的目录树，只为可预览的图片生成缩略图', () => {
  const { state, renderFileCards, flattenFiles } = runInNewContext(
    prototypeSource + '\n({ state, renderFileCards, flattenFiles })',
    { document: { addEventListener() {} } },
  );
  const entries = [
    { path: 'Album, 2026/A&B.png', local: true, size: 1024, modified_ms: 1700000000000 },
    { path: 'Album, 2026/未下载.jpg', local: false, size: 800 },
    { path: '离线预览.jpg', local: false, size: 4096, has_preview: true },
  ];
  let sequence = 0;
  const files = indexTree(entries, 'repo-1', () => 'entry-' + ++sequence, new Set(['entry-1']));
  const container = { dataset: {} };
  for (const view of ['grid', 'tiles']) {
    state.fileView = view;
    renderFileCards(container, flattenFiles(files), { id: 'repo-1' });
    assert.equal(container.dataset.layout, view);
    assert.equal(container.innerHTML.match(/<article /g).length, 4);
    assert.deepEqual([...container.innerHTML.matchAll(/data-card-thumbnail="([^"]+)"/g)].map(m => m[1]),
      ['entry-2', 'entry-4']);
    assert.match(container.innerHTML, /A&amp;B.png/);
    assert.match(container.innerHTML, /class="file-card-path" title="Album, 2026"/);
    assert.match(container.innerHTML, /handleRowDblClick\('entry-1', 'repo-1', event\)/);
    assert.match(container.innerHTML, /openContextMenu\('entry-2', 'repo-1', event\)/);
    assert.equal(container.innerHTML.includes('1.0 KB · 2 副本'), view === 'tiles');
    assert.equal(container.innerHTML.includes(files[0].children[0].modified), view === 'tiles');
  }
});
