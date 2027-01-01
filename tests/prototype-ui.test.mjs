import { folderStatus, summarizeFolder, syncRow } from '../desktop-ui/sync-home.mjs';
import { pluginManager, matchFiles } from '../desktop-ui/plugins.mjs';
import { webdavPanel } from '../desktop-ui/webdav.mjs';
import { sftpPanel } from '../desktop-ui/sftp.mjs';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext, Script } from 'node:vm';
import { fileURLToPath } from 'node:url';
import { buildSync } from 'esbuild';
import { wavPreview } from '../desktop-ui/previews.mjs';

import { indexTree } from '../desktop-ui/prototype-bridge.mjs';

const html = readFileSync(new URL('../desktop-ui/index.html', import.meta.url), 'utf8');
const prototypeSource = readFileSync(new URL('../desktop-ui/coverage.js', import.meta.url), 'utf8') + '\n' + readFileSync(new URL('../desktop-ui/prototype.js', import.meta.url), 'utf8');

test('软件设置从侧栏进入，仓库设置从各自菜单进入', () => {
  assert.match(html, /data-action="openAddRepoModal"/);
  assert.match(html, /<details class="repo-menu relative">[\s\S]*?同步我的文件夹[\s\S]*?打开已有的同步文件夹[\s\S]*?<\/details>/);
  assert.match(html, /id="settingsNavBtn"\s+data-action="openAppSettings"/);
  assert.match(prototypeSource, /class="repo-menu[\s\S]*?data-action="openRepoSettings"/);
  assert.match(html, /data-settings-scope="app"[\s\S]*?id="listenStatus"/);
  assert.match(html, /data-settings-scope="repo"[\s\S]*?id="backupDeleted"/);
  assert.match(html, /同步我的文件夹/);
  assert.match(html, /网络监听[\s\S]*?id="listenStatus"/);
  assert.doesNotMatch(html, /实际监听地址|实际监听端口|id="repoNodeId"|id="layoutCurrent"/);
  assert.doesNotMatch(html, /发布文件夹|networkIndicator|P2P · 本机|storageFormatModal/);
  assert.doesNotMatch(html, /\son(?:click|input|change|scroll)=|src="https:/);
});

test('设置页布尔选项统一使用开关，文件转换仍须明确勾选', () => {
  const page = html.slice(html.indexOf('id="settingsView"'), html.indexOf('id="ipConnectModal"'));
  const inputs = page.match(/<input[^>]+type="checkbox"[^>]*>/g);
  assert.ok(inputs.length >= 9);
  for (const input of inputs) {
    assert.match(input, /role="switch"/);
    assert.match(input, /class="switch"/);
  }
  for (const name of ['receiveBlockConsent', 'createBlockConsent']) {
    const control = html.match(new RegExp('<input[^>]+id="' + name + '"[^>]*>'))[0];
    assert.match(control, /type="checkbox"/);
    assert.doesNotMatch(control, /role="switch"/);
  }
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
  assert.match(wizard, /id="createMode"[\s\S]*value="selective"/);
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
  const [folder] = indexTree(entries, 'incoming', identify, new Set(['incoming:dir:相册']), {
    localId: 'local-id',
  });
  assert.equal(folder.expanded, true);
  assert.equal(folder.children[0].availability, 'local');
  assert.deepEqual(folder.children[0].devices, ['local-id']);
  assert.equal(folder.children[1].availability, 'cloud');
  assert.equal(folder.size, undefined);
  assert.equal(folder.availability, undefined);
  assert.equal(folder.children[0].previewType, 'image/png');
  assert.equal(folder.children[1].previewType, 'image/jpeg');
  assert.equal(folder.children[1].previewAfterDownload, false);
});

test('网格和平铺只为可预览的图片生成缩略图', () => {
  const { state, renderFileCards, flattenFiles } = desktop([]);
  const entries = [
    { path: 'Album, 2026/A&B.png', local: true, holders: ['peer-b'], size: 1024, modified_ms: 1700000000000 },
    { path: 'Album, 2026/未下载.jpg', local: false, size: 800 },
    { path: '离线预览.jpg', local: false, size: 4096, has_preview: true },
  ];
  let sequence = 0;
  const files = indexTree(entries, 'repo-1', () => 'entry-' + ++sequence, new Set(['entry-1']), {
    localId: 'local-id',
  });
  const container = { dataset: {} };
  for (const view of ['grid', 'tiles']) {
    state.fileView = view;
    renderFileCards(container, flattenFiles(files), {
      id: 'repo-1', devices: [{ id: 'peer-b', online: true }],
    });
    assert.equal(container.dataset.layout, view);
    assert.equal(container.innerHTML.match(/<article /g).length, 4);
    assert.deepEqual([...container.innerHTML.matchAll(/data-card-thumbnail="([^"]+)"/g)].map(m => m[1]),
      ['entry-2', 'entry-4']);
    assert.match(container.innerHTML, /A&amp;B.png/);
    assert.match(container.innerHTML, /class="file-card-path" title="Album, 2026"/);
    assert.match(container.innerHTML, /data-entry-id="entry-1"[^>]*data-repo-id="repo-1"[^>]*data-dblclick-action="handleRowDblClick"/);
    assert.match(container.innerHTML, /data-entry-id="entry-2"[^>]*data-repo-id="repo-1"[^>]*data-contextmenu-action="openContextMenu"/);
    assert.equal(container.innerHTML.includes('1.0 KB · 2 副本'), view === 'tiles');
    assert.equal(container.innerHTML.includes(files[0].children[0].modified), view === 'tiles');
  }
});

// Bundle the browser modules in an isolated realm. Only the DOM, native bridge
// and external panels are provided by the fixture. The UI never needs window exports.
const desktopScript = new Script(buildSync({
  stdin: {
    resolveDir: fileURLToPath(new URL('../desktop-ui/', import.meta.url)),
    contents: appSource
      .replace(/^import (?!.*(?:prototype\.js|actions\.mjs)).*$/gm, '')
      .replace('void initialize();', `
        export function fixture(home) {
          localDeviceId = 'local';
          folders = __TAURI__.folders;
          loadingFolders = false;
          state.home = home;
          updateRepositories();
          return { ...layout, ...layout.coverage, routes, loadNetwork, updateSharedConnections, sampleTransfers,
            loadFolders, configureAndroid, refreshStoragePermission, reportStartupIssues, openRepoSettings,
            askForgetPeer, submitIpConnect, forceSync, removePending, openReceiveDialog, openAppSettings,
            batchDownloadSelected, startDownload, cancelDownload, stopFolderDownloads, setEntryAvailability,
            openDelete, batchPinSelected, freeLocalSpace, openFileHistory, toggleSyncPause, askDeleteRepository,
            openAddRepoModal, retryStatus };
        }
      `),
  },
  bundle: true, format: 'iife', globalName: 'browserFixture', write: false,
}).outputFiles[0].text + '\nbrowserFixture.fixture');
// Build the same data attributes that the browser would expose to the delegate.
function actionNode(tag) {
  const attrs = new Map(Array.from(tag.matchAll(/\b(data-[\w-]+)(?:="([^"]*)")?/g),
    ([,key,value]) => [key,value ?? '']));
  const dataset = Object.fromEntries(Array.from(attrs, ([name, value]) =>
    [name.slice(5).replace(/-([a-z])/g, (_,c)=>c.toUpperCase()), value]));
  return {dataset, hasAttribute: name=>attrs.has(name), getAttribute: name=>attrs.get(name) ?? null};
}

const staticControls = new Map(Array.from(html.matchAll(/<(?:button|form|select|textarea|input)\b[^>]*>/g), ([tag])=>
  [tag.match(/\bid="([^"]+)"/)?.[1], tag]));

function desktop(folders, platform = '', server = false, home = !folders.length) {
  const calls = [], messages = [], nodes = new Map();
  function element() {
    return {
      showModal() { this.open = true; }, close() { this.open = false; }, focus() {}, reset() {},
      dataset: {}, style: {}, classList: { add() {}, remove() {}, toggle() {} },
      setAttribute(key,value) { this[key] = value; }, listeners: {}, addEventListener(type, handler) { this.listeners[type] = handler; },
      reportValidity() { return true; }, setCustomValidity() {}, querySelector() {}, querySelectorAll: () => [],
      append(...children) { (this.children ??= []).push(...children); },
      replaceChildren(...children) { this.children = children; },
    };
  }
  const byId = id => {
    if (!nodes.has(id)) {
      const node = element(), tag = staticControls.get(id);
      if (tag) {
        Object.assign(node, actionNode(tag));
        for (const [, type = 'click'] of tag.matchAll(/data-(?:(\w+)-)?action="/g)) {
          node.listeners[type] = overrides => dispatch(type, [node], overrides);
        }
      }
      nodes.set(id, node);
    }
    return nodes.get(id);
  };
  function dispatch(type, path, overrides = {}) {
    const event = {type, target:path[0], composedPath:()=>[...path, document.body, document],
      stopPropagation(){this.cancelBubble=true;}, preventDefault(){this.defaultPrevented=true;}, ...overrides};
    return document.body.listeners[type](event);
  }
  const document = { ...element(), body: element(), getElementById: byId, createElement: element,
    querySelectorAll(selector) {
      if (selector !== '[data-change-action="changeStorage"]') return [];
      return [...staticControls].filter(([,tag]) => tag.includes('data-change-action="changeStorage"')).map(([id])=>byId(id));
    }
  };
  const notify = message => messages.push(message);
  const core = {
    server,
    Channel: class {},
    async invoke(command, args) {
      calls.push({ command, ...args });
      if (command === 'refresh_index_only') await args.finished.onmessage(null);
      if (command === 'list_folders') return folders;
      if (command === 'transfer_status') return {active:[],sent_bytes:0,received_bytes:0,synced_bytes:0};
    },
  };
  const window = {
    navigator: { platform }, clearTimeout() {}, setTimeout() {}, document, performance: { now: () => performance.now() }, localStorage: { setItem() {} },
    openReview: ({id,path,anchor,compare,canExport}) => calls.push({command:'openReview',id,path,anchor,compare,canExport}),
    indexTree, folderStatus, summarizeFolder, syncRow, __TAURI__: { core, folders: folders },
    lucide: { createIcons() {} }, IntersectionObserver: class { disconnect() {} },
    createToasts: () => ({ attachToModal() {}, info: notify, success: notify, warn: notify }),
    createNotices: () => ({ error: notify }),
  };
  window.pluginManager = pluginManager;
  window.webdavPanel = webdavPanel;
  window.sftpPanel = sftpPanel;
  window.window = window;
  const api = desktopScript.runInNewContext(window)(home);
  return { ...window, ...api, byId, calls, messages, core, dispatch,
    visible: () => Array.from(api.getVisibleFiles(), row => row.path) };
}

function share(id, entries, names = {}) {
  const inventory_times = Object.fromEntries(entries.flatMap(e => e.holders || []).map(id => [id, Date.now()]));
  return { id, directory: id, index: { peer: 'rs3-' + id, share_id: id,
    files: entries, inventory_times, peers: Object.keys(names), member_names: names } };
}

function actionTag(markup, name, type = 'click') {
  const attr = type === 'click' ? 'data-action' : 'data-' + type + '-action';
  const tag = markup.match(/<[^>]+>/g)?.find(tag => tag.includes(attr + '="' + name + '"'));
  assert.ok(tag, 'missing ' + name);
  return actionNode(tag);
}

test('静态页面和动态模板只引用已注册的动作，不再暴露全局函数或解析表达式', () => {
  const ui = desktop([]);
  const source = [html, prototypeSource, appSource, ...['web.mjs','actions.mjs','sync-home.mjs','plugins.mjs',
    'previews.mjs','prototype-bridge.mjs','styles.css'].map(path =>
      readFileSync(new URL('../desktop-ui/' + path, import.meta.url),'utf8'))].join('\n');
  assert.doesNotMatch(source, /data-on-|parseAttribute|layoutActions|Object\.assign\(window|window\[name\]/);
  assert.doesNotMatch(html, /<script[^>]+src="(?:prototype|coverage)\.js"/);
  for (const [,type = 'click',name] of source.matchAll(/data-(?:(\w+)-)?action="([\w.]+)"/g)) {
    assert.ok(Object.hasOwn(ui.routes[type], name), type + ' ' + name);
  }
  for (const handlers of Object.values(ui.routes)) {
    for (const [name, handler] of Object.entries(handlers)) {
      assert.equal(typeof handler, 'function', name);
      assert.notEqual(typeof ui.window[name], 'function', name);
    }
  }
  for (const name of ['renderInspector','observeCardThumbnails','clearServiceSettings','androidBack','toasts']) {
    assert.equal(ui.window[name], undefined, name);
  }
});

test('委托分发只匹配当前事件和自身注册项，冒泡在容器边界停止', () => {
  const ui = desktop([]), log = [];
  ui.window.unregistered = () => log.push('window');
  ui.routes.click.first = () => log.push('first');
  ui.routes.click.last = () => log.push('last');
  const first = actionNode('data-action="first"'), last = actionNode('data-action="last"');
  for (const name of ['__proto__','constructor','unregistered','first(); last()']) {
    ui.dispatch('click', [actionNode('data-action="' + name + '"')]);
  }
  ui.dispatch('change', [first]);
  ui.dispatch('click', [{},first,actionNode('data-stop-click'),last]);
  assert.deepEqual(log, ['first']);
  ui.dispatch('click', [first,last,ui.document.body,first]);
  assert.deepEqual(log, ['first','first','last']);
});

test('列表子按钮和双击使用当前行与仓库，切换视图后无需重新绑定', () => {
  const ui = desktop([share('A',[{path:'folder/a.txt',local:true,size:10}])]);
  const folder = ui.getActiveRepo().files[0];
  const table = ui.byId('fileTableBody');
  const row = actionTag(table.innerHTML, 'handleRowClick');
  assert.equal(row.dataset.entryId, folder.id);
  ui.state.inspectedId = null;
  ui.dispatch('click', [{},actionTag(table.innerHTML,'toggleFolderExpand'),row]);
  assert.equal(folder.expanded, true);
  assert.notEqual(ui.state.inspectedId, folder.id);
  ui.dispatch('click', [row], {ctrlKey:true});
  assert.ok(ui.state.selectedIds.has(folder.id));
  ui.dispatch('dblclick', [row]);
  assert.equal(folder.expanded, false);
  const grid = actionNode(html.match(/<button[^>]*data-view="grid"[^>]*>/)[0]);
  ui.dispatch('click', [grid]);
  const cards = ui.byId('fileCardView');
  ui.dispatch('dblclick', [actionTag(cards.innerHTML, 'handleRowDblClick','dblclick')]);
  assert.equal(ui.state.cardDirectory, 'folder');
});

test('右键菜单操作传递单项与多选范围，停止冒泡后仍关闭菜单', () => {
  for (const multiple of [true,false]) {
    const ui = desktop([share('A',['a.txt','b.txt'].map(path=>({path,size:1,local:true,content_hash:path})))]);
    const [a,b] = ui.getActiveRepo().files;
    ui.state.selectedIds.add(b.id);
    if (multiple) ui.state.selectedIds.add(a.id);
    const table = ui.byId('fileTableBody'), menu = ui.byId('contextMenu');
    const row = actionTag(table.innerHTML,'openContextMenu','contextmenu');
    let prevented = false;
    ui.dispatch('contextmenu',[row],{preventDefault(){prevented=true;},clientX:30,clientY:40});
    assert.equal(prevented,true);
    const del = actionTag(menu.innerHTML,'openDelete');
    assert.equal(del.dataset.id,a.id);
    ui.byId('menuShade').hidden=false;
    ui.dispatch('click',[del]);
    assert.equal(ui.byId('menuShade').hidden,true);
    const summary = ui.byId('deleteTarget').textContent;
    assert.ok(summary.includes(a.path));
    assert.equal(summary.includes(b.path),multiple);
    assert.equal(ui.calls.some(c=>c.command==='delete_everywhere'),false);
  }
});

test('搜索值按原文传递，文件分布设备索引和分页按数字分发', () => {
  const ui = desktop([share('A',Array.from({length:34}, (_,i)=>({path:'doc-'+i, local:true, size:1})))]);
  const search = actionTag(html,'handleSearchInput','input');
  search.value = "first(), 'x'; clearSearch()";
  ui.dispatch('input',[search]);
  assert.equal(ui.state.searchQuery,search.value);
  ui.dispatch('click',[actionTag(html,'clearSearch')]);
  ui.dispatch('click',[actionTag(html,'openCoverage')]);
  const body=ui.byId('coverageBody'), files=ui.byId('coverageFiles');
  const device=actionNode(body.innerHTML.match(/<button[^>]*data-filter="device"[^>]*>/)[0]);
  ui.dispatch('click',[device]);
  assert.match(files.innerHTML,/34 个文件/);
  const next=actionNode(files.innerHTML.match(/<button[^>]*data-action="coveragePage" data-index="1"[^>]*>/)[0]);
  ui.dispatch('click',[next]);
  assert.match(files.innerHTML,/2 \/ 2/);
  assert.equal((files.innerHTML.match(/data-action="locateCopy"/g)||[]).length,4);
  const goal=actionTag(body.innerHTML,'changeCopyGoal','change');
  goal.value='3';
  ui.dispatch('change',[goal]);
  assert.match(files.innerHTML,/低于目标/);
});

test('安卓返回事件只在当前界面消费返回操作时取消默认行为', () => {
  const ui=desktop([]);
  ui.byId('menuShade').hidden=true;
  ui.state.filterPopoverOpen=true;
  const back=()=>{
    const event=new Event('rustsync-back',{cancelable:true});
    ui.document.listeners['rustsync-back'](event);
    return event.defaultPrevented;
  };
  assert.equal(back(),true);
  assert.equal(ui.state.filterPopoverOpen,false);
  assert.equal(back(),false);
});

test('导入后刷新列表期间收到的下一次分享仍会弹出确认框', async () => {
  const folders = [share('A', [])];
  const ui = desktop(folders);
  ui.state.android = true;
  const dialog = ui.byId('importDialog');
  dialog.close = function () {
    this.open = false;
    queueMicrotask(() => this.listeners.close());
  };
  let pending;
  ui.core.invoke = async command => {
    if (command === 'import_files') return [1, []];
    if (command === 'incoming_files') return pending;
    if (command === 'list_folders') {
      await new Promise(resolve => setImmediate(resolve));
      pending = {ticket:'next',count:2};
      return folders;
    }
  };
  ui.byId('addFiles').listeners.click();
  await ui.byId('importConfirm').listeners.click();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(dialog.open, true);
  assert.equal(ui.byId('importTitle').textContent, '接收分享的 2 个文件');
});

test('添加文件默认选中当前卡片目录，明确确认后才调用原生导入', async () => {
  const ui = desktop([share('A', [{path:'docs/a.txt'}]), share('B', [])]);
  ui.state.fileView = 'grid';
  ui.state.cardDirectory = 'docs';
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd, args) => {
    if (cmd !== 'import_files') return invoke(cmd, args);
    ui.calls.push({command:cmd, ...args});
    return [1, []];
  };
  ui.byId('addFiles').listeners.click();
  assert.equal(ui.byId('importDir').value, 'docs');
  assert.equal(ui.calls.some(c => c.command === 'import_files'), false);
  await ui.byId('importConfirm').listeners.click();
  assert.deepEqual(ui.calls.find(c => c.command === 'import_files'),
    {command:'import_files',id:'A',directory:'docs',ticket:null});
});

test('仓库独立开关使用局部响应，切换仓库恢复侧栏继承',async()=>{
  const ui=desktop([share('A',[]),share('B',[])]);
  const bundled=JSON.parse(readFileSync(new URL('../src/bundled-views.json',import.meta.url)));
  const id=bundled[0].id;
  bundled[1].scope='global';
  bundled[0].settings={spread:{kind:'switch',label:'双页',default:false}};
  const registry={installed:{},enabled_builtins:[],disabled:[],overrides:{}};
  ui.core.invoke=async(cmd,args)=>{
    if(cmd==='plugin_manager'){
      const q=args.request;
      if(q.action==='list')return {registry,bundled,services:[],warnings:[]};
      assert.equal(q.repo,'A');
      assert.equal(q.plugin,id);
      assert.equal(q.enabled,true);
      return {patch:{overrides:{A:{[id]:{enabled:true,values:{}}}}}};
    }
    if(cmd==='storage_options') return {idle_days:0};
    return [];
  };
  await ui.byId('pluginSettings').listeners.click();
  ui.byId('pluginDialog').close();
  await ui.openRepoSettings(ui.state.repos[0].id);
  const rows=ui.byId('repoPluginList').children;
  assert.equal(rows.length,1);
  const draft=rows[0].children[2];
  const field=draft.children[1].children[1];
  field.checked=true;
  field.listeners.input();
  const select=rows[0].children[1];
  select.value='true';
  await select.listeners.change();
  assert.equal(ui.byId('pluginShortcuts').hidden,false);
  assert.equal(ui.byId('repoPluginList').children[0].children[2],draft);
  assert.equal(field.checked,true);
  await ui.byId('pluginSettings').listeners.click();
  assert.equal(ui.byId('pluginEnabled').textContent,'已启用 1');
  assert.equal(ui.byId('pluginDisabled').textContent,'已停用 1');
  ui.byId('pluginDialog').close();
  await ui.openRepoSettings(ui.state.repos[1].id);
  assert.equal(ui.byId('pluginShortcuts').hidden,true);
  assert.notEqual(ui.byId('repoPluginList').children[0].children[2],draft);
});

test('节点管理仅允许移除离线远端并标出仅存副本',async()=>{
  const ui=desktop([share('A',[{path:'only.txt',local:false,holders:['old']}],{old:'旧设备'})]);
  await ui.openRepoSettings(ui.state.activeRepoId);
  const rows=ui.byId('nodeList').children;
  assert.equal(rows.length,2);
  assert.equal(rows[0].children.length,1);
  rows[1].children[1].listeners.click();
  assert.match(ui.byId('forgetRisk').textContent,/持有 1 个文件/);
  assert.ok(!prototypeSource.includes('askForgetPeer('));
});

test('移除离线设备需要确认，按共享隔离，过期拓扑不能恢复设备', async () => {
  const folders = [share('A', [], { old: '旧电脑' }), share('B', [], { old: '旧电脑' })];
  const ui = desktop(folders, 'Win32', true);
  const [a,b] = ui.state.repos;
  const dialog = ui.byId('forgetPeerDialog');
  ui.askForgetPeer(a.id, 'local');
  assert.ok(!dialog.open);
  ui.updateSharedConnections([{share:'A',first:'local',second:'old'}]);
  ui.askForgetPeer(a.id, 'old');
  assert.ok(!dialog.open);
  ui.updateSharedConnections([]);
  ui.askForgetPeer(a.id, 'old');
  assert.equal(dialog.open,true);
  assert.equal(ui.byId('forgetPeerId').textContent,'old');
  assert.equal(ui.calls.length,0);
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd,args) => {
    if (cmd === 'forget_peer') {
      folders[0].index.peers = [];
      folders[0].index.forgotten = ['old'];
    }
    return invoke(cmd,args);
  };
  await ui.byId('forgetPeerConfirm').onclick();
  assert.deepEqual(ui.calls[0],{command:'forget_peer',id:'A',device:'old'});
  assert.equal(dialog.open,false);
  ui.updateSharedConnections([{share:'A',first:'neighbor',second:'old'}]);
  const has = id => ui.state.repos.find(r => r.id === id).devices.some(d => d.id === 'old');
  assert.equal(has(a.id),false);
  assert.equal(has(b.id),true);
  folders[0].index.forgotten = [];
  folders[0].index.peers = ['old'];
  await ui.loadFolders();
  assert.equal(has(a.id),true);
});

test('离线添加立即选中等待项，设备上线后原位显示文件列表', async () => {
  const folders = [share('A', [])];
  const ui = desktop(folders);
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'invitation_preview') return ['B','selective'];
    if (cmd === 'join_share') {
      assert.equal(args.mode, 'selective');
      folders.push({ id: 'B', directory: args.directory, pending: true, index: null });
      return 'B';
    }
    return invoke(cmd, args);
  };
  ui.byId('ipAddressInput').value = 'RS4-test';
  await ui.byId('ipAddressInput').listeners.input();
  ui.byId('receivePath').value = 'B';
  await ui.submitIpConnect();
  const id = ui.state.activeRepoId;
  assert.equal(ui.state.repos[1].id, id);
  assert.match(ui.byId('repoListContainer').innerHTML, /等待设备/);
  assert.match(ui.byId('syncFolders').innerHTML, /等待其他设备授权/);
  assert.equal(ui.state.home, true);
  assert.equal(ui.byId('ipAddressInput').value, '');
  assert.equal(await ui.forceSync(), false);
  assert.ok(!ui.messages.some(message => message.includes('已同步文件列表')));
  folders[1] = share('B', [{path:'hello.txt', size:5, local:true}]);
  await ui.loadFolders();
  assert.equal(ui.state.activeRepoId, id);
  assert.deepEqual(ui.visible(), ['hello.txt']);
  assert.doesNotMatch(ui.byId('repoListContainer').innerHTML, /等待设备/);
});

test('共享码被拒绝时显示原因并可移除等待项', async () => {
  const folders = [{id:'A', directory:'A', pending:true, rejected:true, join_error:'共享码已过期', index:null}];
  const ui = desktop(folders);
  assert.match(ui.byId('emptyStateMessage').textContent, /共享码已过期/);
  const menu = ui.byId('repoListContainer').innerHTML;
  assert.match(menu, /移除等待项/);
  assert.doesNotMatch(menu, /openShareDialog|openRepoSettings|forceSync/);
  await ui.removePending(ui.state.activeRepoId);
  assert.ok(ui.calls.some(c => c.command === 'stop_share' && c.id === 'A' && c.pendingOnly));
});

test('仅安卓显示后台运行和重新打开后续传的提示', () => {
  const ui = desktop([]);
  assert.match(html, /id="androidSyncHint" hidden[^>]*>[^<]*允许 RustSync 后台运行[^<]*重新打开/);
  ui.configureAndroid();
  assert.equal(ui.byId('androidSyncHint').hidden, false);
});

test('安卓本地网络撤权时标明等待项，授权后保留目录并恢复正常离线提示', async () => {
  const ui = desktop([{id:'A',directory:'Docs',pending:true,index:null}], '', false, true);
  const el = ui.byId, invoke = ui.core.invoke;
  let granted = false;
  ui.core.invoke = async (cmd, args) => cmd === 'network_permission' && !args.manage
    ? {supported:true, granted} : invoke(cmd,args);
  ui.configureAndroid();
  ui.openReceiveDialog();
  await ui.document.listeners.visibilitychange();
  assert.equal(el('networkWarning').hidden, false);
  assert.match(el('syncFolders').innerHTML, /Docs[\s\S]*本地网络受限[\s\S]*manageNetwork/);
  el('receivePath').value = 'Docs2';
  await el('joinNetworkSettings').listeners.click();
  assert.ok(ui.calls.some(c=>c.command==='network_permission' && c.manage));
  granted = true;
  await ui.document.listeners.visibilitychange();
  assert.equal(el('networkWarning').hidden, true);
  assert.equal(el('receivePath').value, 'Docs2');
  assert.match(el('syncFolders').innerHTML, /等待其他设备授权/);
  assert.doesNotMatch(el('syncFolders').innerHTML, /本地网络受限/);
  assert.ok(!ui.calls.some(c=>c.command==='join_share'));
});

test('安卓扫码取消或无效时可继续手填，过期码不可提交，有效码经预览和确认才加入', async () => {
  const ui = desktop([]), el = ui.byId, invoke = ui.core.invoke;
  let code = '';
  ui.core.invoke = async (cmd,args) => {
    if (cmd === 'scan_invitation') {
      if (code === null) throw '未获得相机权限，请手动粘贴共享码。';
      return {code};
    }
    if (cmd === 'invitation_preview') {
      if (args.pairing === 'RS4-expired') throw '共享码已过期';
      return ['abcdef012345','selective'];
    }
    return invoke(cmd,args);
  };
  ui.configureAndroid();
  ui.openReceiveDialog();
  const scan = el('scanInvitation').listeners.click;
  el('ipAddressInput').value = 'draft';
  await scan();
  code = null;
  await scan();
  assert.equal(el('scanInvitation').disabled,false);
  assert.equal(el('ipAddressInput').value,'draft');
  code = 'https://example.invalid';
  await scan();
  assert.equal(el('ipAddressInput').value,'draft');
  assert.ok(ui.messages.includes('扫码失败'));
  code = 'RS4-expired';
  await scan();
  assert.match(el('invitationInfo').textContent,/过期/);
  assert.equal(el('connectSubmit').disabled,true);
  code = 'RS4-demo';
  await scan();
  assert.match(el('invitationInfo').textContent,/abcdef · 012345/);
  assert.equal(el('receiveMode').value,'selective');
  assert.ok(!ui.calls.some(c=>c.command==='join_share'));
  el('receivePath').value = 'Photos';
  await ui.submitIpConnect();
  assert.deepEqual(ui.calls.filter(c=>c.command==='join_share'), [
    {command:'join_share',pairing:code,mode:'selective',directory:'Photos'}
  ]);
});

test('安卓存储权限从系统设置返回后刷新，撤权及旧版 Android 提示可用范围', async () => {
  const ui = desktop([]);
  const invoke = ui.core.invoke;
  let supported = true;
  ui.core.invoke = async (cmd, args) => cmd === 'storage_permission'
    ? { supported, granted: args.manage } : invoke(cmd, args);
  ui.configureAndroid();
  await ui.refreshStoragePermission();
  assert.equal(ui.byId('permissionStatus').textContent, '未授权');
  await ui.refreshStoragePermission(true);
  assert.equal(ui.byId('permissionStatus').textContent, '已授权');
  assert.equal(ui.byId('managePermission').textContent, '管理权限');
  await ui.refreshStoragePermission();
  assert.equal(ui.byId('permissionStatus').textContent, '未授权');
  assert.ok(ui.messages.some(m => m.includes('存储权限已撤销')));
  supported = false;
  await ui.refreshStoragePermission();
  assert.equal(ui.byId('managePermission').hidden, true);
  assert.match(ui.byId('permissionHelp').textContent, /Android 11/);
});

test('安卓窄屏侧栏互斥，卡片和列表单击本地文件均调用打开方式', async () => {
  const ui = desktop([share('A', [{ path: 'hello.txt', size: 8, local: true, holders: ['local'] }])]);
  ui.configureAndroid();
  assert.deepEqual(ui.calls.splice(0).filter(c => !c.command.startsWith('preview_')),
    [{ command: 'storage_permission', manage: false }, { command: 'network_permission', manage: false }]);
  assert.equal(ui.byId('share-browse').textContent, '手机文件夹');
  assert.equal(ui.byId('receiveBrowse').textContent, '手机文件夹');
  assert.equal(ui.state.fileView, 'tiles');
  assert.ok(ui.state.leftCollapsed && ui.state.rightCollapsed);
  ui.toggleLeftSidebar();
  assert.equal(ui.state.leftCollapsed, false);
  ui.toggleRightSidebar();
  assert.ok(ui.state.leftCollapsed && !ui.state.rightCollapsed);
  ui.toggleLeftSidebar();
  assert.ok(!ui.state.leftCollapsed && ui.state.rightCollapsed);
  const repo = ui.state.repos[0];
  ui.browseRepo(repo.id);
  assert.ok(ui.state.leftCollapsed);
  for (const mode of ['tiles', 'list']) {
    ui.state.fileView = mode;
    await ui.handleRowClick(repo.files[0].id, repo.id, {});
    ui.handleRowDblClick(repo.files[0].id, repo.id, { stopPropagation() {} });
    const actions = ui.calls.splice(0).filter(c => !c.command.startsWith('preview_'));
    assert.deepEqual(actions, [{ command: 'open_file', id: 'A', path: 'hello.txt' }]);
  }
});

test('安卓跨越宽屏断点恢复并排侧栏和折叠偏好，保留文件视图', () => {
  const ui = desktop([]);
  let resize;
  const media = { matches: true, addEventListener(type, handler) {
    assert.equal(type, 'change');
    resize = handler;
  } };
  const tablet = { matches: false, addEventListener() {} };
  ui.window.matchMedia = query => {
    if (query === '(min-width: 760px)') return tablet;
    assert.equal(query, '(min-width: 1024px)');
    return media;
  };
  ui.configureAndroid();
  assert.ok(!ui.state.leftCollapsed && !ui.state.rightCollapsed);
  ui.toggleRightSidebar();
  ui.setFileView('grid');
  media.matches = false;
  resize();
  assert.ok(ui.state.leftCollapsed && ui.state.rightCollapsed);
  ui.toggleLeftSidebar();
  assert.equal(ui.byId('drawerShade').hidden, false);
  ui.closeDrawers();
  assert.equal(ui.byId('drawerShade').hidden, true);
  ui.toggleLeftSidebar();
  tablet.matches = true;
  resize();
  assert.equal(ui.state.compact, false);
  assert.equal(ui.state.leftCollapsed, false);
  assert.equal(ui.state.rightCollapsed, true);
  media.matches = true;
  resize();
  assert.equal(ui.byId('drawerShade').hidden, true);
  assert.ok(!ui.state.leftCollapsed && ui.state.rightCollapsed);
  assert.equal(ui.state.fileView, 'grid');
});

test('空白处右键关闭菜单并阻止浏览器菜单，编辑区域保留原生操作', () => {
  const ui = desktop([]);
  for (const editable of [false, true]) {
    let prevented = false;
    ui.byId('menuShade').hidden = false;
    ui.document.listeners.contextmenu({
      target: { closest: selector => editable && selector.includes('input') },
      preventDefault() { prevented = true; },
    });
    assert.equal(prevented, !editable);
    assert.equal(ui.byId('menuShade').hidden, true);
  }
});

test('文件菜单按常用操作、历史、离线和删除分组，目录省略历史组', () => {
  const ui = desktop([share('A', [{path:'dir/a', size:1, local:true}])]);
  const repo = ui.state.repos[0];
  const dir = repo.files[0];
  for (const item of [dir, dir.children[0]]) {
    ui.openContextMenu(item.id, repo.id, {preventDefault(){}, stopPropagation(){}});
    const groups = ui.byId('contextMenu').innerHTML.split(/<hr[^>]*>/);
    assert.match(groups.shift(), /重命名.*在资源管理器中显示.*属性/s);
    if (item !== dir) assert.match(groups.shift(), /本机历史版本/);
    assert.match(groups.shift(), /始终保存在此设备.*节省本机空间/s);
    assert.match(groups.shift(), /在所有设备中删除/);
    assert.equal(groups.length, 0);
  }
});

test('手机仓库菜单按列表剩余空间选择展开方向，限制高度', () => {
  const ui = desktop([]);
  const panel = ui.byId('panel');
  panel.offsetHeight = 280;
  let upwards;
  panel.classList.toggle = (_, value) => { upwards = value; };
  for (const top of [350, 50]) {
    ui.document.listeners.toggle({target: {
      open: true, matches: () => true, querySelector: () => panel,
      closest: () => ({getBoundingClientRect: () => ({top: 0, bottom: 440})}),
      getBoundingClientRect: () => ({top, bottom: top + 40}),
    }});
    assert.equal(upwards, top === 350);
    assert.equal(panel.style.maxHeight, '342px');
  }
});

test('安卓多选时点击文件切换选中状态，退出后恢复单击打开', async () => {
  const ui = desktop([share('A', ['a', 'b'].map(path => ({ path, size: 1, local: true })))]);
  ui.configureAndroid();
  const repo = ui.state.repos[0];
  const [a,b] = repo.files;
  ui.openContextMenu(a.id, repo.id, { preventDefault() {}, stopPropagation() {} });
  assert.match(ui.byId('contextMenu').innerHTML, /多选/);
  assert.equal(ui.byId('menuShade').hidden, false);
  ui.toggleSelection(a.id);
  ui.closeContextMenu();
  assert.equal(ui.byId('menuShade').hidden, true);
  ui.handleRowClick(b.id, repo.id, {});
  assert.equal(ui.state.selectedIds.size, 2);
  ui.handleRowClick(a.id, repo.id, {});
  assert.ok(!ui.state.selectedIds.has(a.id));
  assert.ok(!ui.calls.some(c => c.command === 'open_file'));
  ui.clearSelection();
  await ui.handleRowClick(b.id, repo.id, {});
  assert.equal(ui.calls.at(-1).command, 'open_file');
});

test('安卓单击远端文件，下载后仅在本地可用时打开', async () => {
  for (const available of [true, false]) {
    const entry = { path: '照片 1.JPG', size: 8, holders: ['nas'] };
    const ui = desktop([share('A', [entry], { nas: 'NAS' })]);
    ui.configureAndroid();
    ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'nas' }]);
    const invoke = ui.core.invoke;
    ui.core.invoke = async (cmd, args) => {
      if (cmd === 'download_file') entry.local = available;
      return invoke(cmd, args);
    };
    const repo = ui.state.repos[0];
    await ui.handleRowClick(repo.files[0].id, repo.id, {});
    const commands = ui.calls.filter(c => c.path === entry.path && !c.command.startsWith('preview_'))
      .map(c => c.command);
    assert.deepEqual(commands, available ? ['download_file', 'open_file'] : ['download_file']);
  }
});

test('安卓发送和接收均通过原生选择目录，取消时保留输入', async () => {
  const ui = desktop([]);
  ui.configureAndroid();
  for (const [button, input, hint, receiving] of [
    ['share-browse', 'newRepoPathInput', 'shareLocation', false],
    ['receiveBrowse', 'receivePath', 'receiveLocation', true],
  ]) {
    const path = '/storage/emulated/0/Documents/手机资料';
    ui.core.invoke = async (command, args) => {
      assert.equal(command, 'choose_folder');
      assert.equal(args.receiving, receiving);
      return path;
    };
    await ui.byId(button).listeners.click();
    assert.equal(ui.byId(input).value, path);
    assert.ok(ui.byId(hint).textContent.includes(path));
    ui.core.invoke = async () => null;
    await ui.byId(button).listeners.click();
    assert.equal(ui.byId(input).value, path);
    assert.equal(ui.byId(button).disabled, false);
  }
});

test('网络监听在输入框旁只提示与填写值不同的实际值', async () => {
  const ui = desktop([]);
  const el = ui.byId;
  const current = { bind: '[::1]:0', actual: '[::1]:48222', hosts: [], name: '测试设备' };
  ui.core.invoke = async () => current;
  ui.openAppSettings();
  await ui.loadNetwork();
  assert.equal(el('configuredListenAddress').value, '::1');
  assert.equal(el('activeListenAddress').hidden, true);
  assert.equal(el('configuredListenPort').value, '0');
  assert.equal(el('activeListenPort').hidden, false);
  assert.match(el('activeListenPort').textContent, /48222/);
  el('configuredListenPort').value = '48222';
  el('configuredListenPort').listeners.input();
  assert.equal(el('activeListenPort').hidden, true);
  current.actual = null;
  await ui.loadNetwork();
  assert.equal(el('listenStatus').textContent, '未监听');
  assert.equal(el('configuredListenPort').value, '48222');
  assert.equal(el('activeListenPort').textContent, '');
});

test('中继开关立即保存，保留其他字段的草稿，失败时恢复开关', async () => {
  const ui = desktop([]);
  const el = ui.byId;
  const saved = { bind: '0.0.0.0:0', name: '原名称', hosts: ['192.168.1.9:48222'], relay_kib: 128, relay: true };
  let request;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'network_settings') return { ...saved };
    assert.equal(cmd, 'save_device');
    if (request) throw new Error('写入失败');
    request = args;
  };
  await ui.loadNetwork();
  ui.openAppSettings();
  el('deviceNameInput').value = '草稿';
  el('predefinedHostsInput').value = '';
  el('relayLimit').value = '500';
  const target = el('relayEnabled');
  target.checked = false;
  await target.listeners.change({ target });
  assert.deepEqual({ ...request }, { name: saved.name, hosts: saved.hosts, relay: false, relayKib: 128 });
  saved.relay = false;
  target.checked = true;
  await target.listeners.change({ target });
  assert.equal(target.checked, false);
  assert.equal(el('saveDevice').disabled, false);
  assert.equal(el('deviceNameInput').value, '草稿');
  assert.equal(el('predefinedHostsInput').value, '');
  assert.equal(el('relayLimit').value, '500');
});

test('仓库路径在桌面打开根目录，安卓提供复制路径', async () => {
  const ui = desktop([share('A', [])]);
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'index_sizes') return [0, 0];
    if (cmd === 'storage_options') return { idle_days: 0 };
    return invoke(cmd, args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  const button = ui.byId('repoPathAction');
  assert.equal(button.textContent, '打开目录');
  await button.listeners.click();
  assert.deepEqual(ui.calls.at(-1), { command: 'reveal_entry', id: 'A', path: '', folder: true });
  ui.configureAndroid();
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(button.textContent, '复制路径');
});

test('软件设置打开时左栏仍会刷新设备连接，不重置正在编辑的设置', () => {
  const ui = desktop([share('A', [], { nas: 'NAS' })]);
  ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'nas' }]);
  ui.openAppSettings();
  ui.byId('deviceNameInput').value = '未保存的名称';
  assert.match(ui.byId('repoListContainer').innerHTML, /直接连接/);
  ui.updateSharedConnections([]);
  assert.match(ui.byId('repoListContainer').innerHTML, /未连接/);
  assert.doesNotMatch(ui.byId('repoListContainer').innerHTML, /直接连接/);
  assert.equal(ui.state.settingsScope, 'app');
  assert.equal(ui.byId('deviceNameInput').value, '未保存的名称');
});

test('总览按实际收取字节和经过时间绘制最近一分钟的下载速度，细节保留任务和总量', async () => {
  const ui = desktop([]);
  let now = 0, bytes = 0;
  ui.performance.now = () => now;
  ui.core.invoke = async () => ({
    received_bytes: bytes, sent_bytes: bytes * 2, synced_bytes: 0,
    active: [{ path: 'sample.txt', peer: 'nas', upload: true, size: 10, processed: 3 }],
  });
  await ui.sampleTransfers();
  now = 1500;
  bytes = 3072;
  await ui.sampleTransfers();
  ui.setTransferTab('overview');
  const drawer = ui.byId('transferDrawerContent');
  assert.match(drawer.innerHTML, /<polyline points="975.00,100.00 1000.00,9.09"/);
  assert.match(drawer.innerHTML, /峰值 2.0 KB\/s/);
  assert.doesNotMatch(drawer.innerHTML, /sample.txt/);
  ui.setTransferTab('nodes');
  assert.match(drawer.children[0].textContent, /实际传输/);
  assert.match(drawer.children[2].textContent, /sample.txt/);
  now = 62000;
  await ui.sampleTransfers();
  assert.equal(ui.state.speedHistory.length, 1);
  assert.equal(ui.state.speedHistory[0].speed, 0);
});

test('列表显示各级竖线，切换卡片视图后只在当前目录内导航且支持返回', () => {
  const ui = desktop([share('A', [{ path: 'docs/sub/a' }, { path: 'docs/b' }, { path: 'root' }])]);
  const dir = ui.state.repos[0].files[0];
  ui.toggleFolderExpand(dir.id);
  ui.toggleFolderExpand(dir.children[0].id);
  const body = ui.byId('fileTableBody');
  assert.equal(body.innerHTML.match(/class="tree-guides"/g).length, 3);
  assert.match(body.innerHTML, /width: 36px/);
  ui.setFileView('grid');
  assert.deepEqual(ui.visible(), ['docs', 'root']);
  ui.handleRowDblClick(dir.id, 'A', { stopPropagation() {} });
  assert.deepEqual(ui.visible(), ['docs/sub', 'docs/b']);
  assert.equal(ui.byId('directoryTrail').hidden, false);
  ui.setFileView('tiles');
  ui.setSortBy('name');
  assert.deepEqual(ui.visible(), ['docs/b', 'docs/sub']);
  ui.handleRowDblClick(dir.children[0].id, 'A', { stopPropagation() {} });
  assert.deepEqual(ui.visible(), ['docs/sub/a']);
  assert.match(ui.byId('directoryTrail').innerHTML, /返回上级目录/);
  ui.openCardDirectory(dir.id);
  assert.deepEqual(ui.visible(), ['docs/b', 'docs/sub']);
  ui.openCardDirectory('');
  assert.equal(ui.byId('directoryTrail').hidden, true);
  assert.deepEqual(ui.visible(), ['docs', 'root']);
});

test('从跨仓库搜索结果进入目录后退出搜索，目录被移除时回到可用的上级', () => {
  const repo = share('B', [{ path: 'a/photos/one' }, { path: 'a/two' }]);
  const ui = desktop([share('A', []), repo]);
  ui.setFileView('tiles');
  ui.handleSearchInput('photos');
  const [match] = ui.getVisibleFiles();
  ui.openCardDirectory(match.id);
  assert.equal(ui.state.searchQuery, '');
  assert.equal(ui.getActiveRepo().backendId, 'B');
  assert.deepEqual(ui.visible(), ['a/photos/one']);
  repo.index.files.shift();
  ui.updateSharedConnections([]);
  assert.deepEqual(ui.visible(), ['a/two']);
  assert.equal(ui.state.cardDirectory, 'a');
});

test('直连与间接在线副本均可下载，连接变化会更新筛选、卡片及仓库状态', () => {
  const ui = desktop([share('A', [
    { path: 'local', local: true, size: 1, holders: [] },
    { path: 'remote', local: false, size: 1, holders: ['nas'] },
    { path: 'unknown', local: false, size: 1, holders: [] },
  ])]);
  assert.match(ui.byId('repoHealthPill').textContent, /2 个文件暂未确认可获取/);
  ui.setStatusFilter('unavailable');
  assert.deepEqual(ui.visible(), ['remote', 'unknown']);
  ui.state.fileView = 'grid';
  ui.renderFileTable();
  assert.match(ui.byId('fileCardView').innerHTML, /持有设备未上线/);
  ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'nas' }]);
  assert.deepEqual(ui.visible(), ['unknown']);
  ui.setStatusFilter('cloud');
  assert.deepEqual(ui.visible(), ['remote']);
  ui.updateSharedConnections([]);
  assert.deepEqual(ui.visible(), []);
  ui.updateSharedConnections([{ share: 'A', first: 'nas', second: 'another' }]);
  assert.deepEqual(ui.visible(), ['remote']);
  ui.setStatusFilter('unavailable');
  assert.deepEqual(ui.visible(), ['unknown']);
  assert.match(ui.byId('coverageSummary').innerHTML, /66.6%/);
  ui.setStatusFilter('local');
  assert.deepEqual(ui.visible(), ['local']);
});

test('仅有间接在线副本也能覆盖全部文件，文件分布不再单列直连', () => {
  const ui = desktop([share('A', [
    { path: 'remote', size: 1, holders: ['nas'] },
  ])]);
  ui.updateSharedConnections([{ share: 'A', first: 'nas', second: 'another' }]);
  assert.match(ui.byId('repoHealthPill').textContent, /可获取全部文件/);
  ui.openCoverage(false);
  const body = ui.byId('coverageBody').innerHTML;
  assert.doesNotMatch(body, /本机 \+ 直连|在线未直连/);
  assert.match(body, /在线设备合计<b>100%/);
  ui.inspectCoverage('online');
  assert.match(ui.byId('coverageFiles').innerHTML, /remote.*可下载/s);
});

test('同名设备按 ID 计数和筛选，重复上报同一设备只计一次', () => {
  const ui = desktop([share('A', [
    { path: 'both', size: 1, holders: ['a', 'a', 'b'] },
    { path: 'one', size: 1, holders: ['a'] },
  ], { a: 'NAS', b: 'NAS' })]);
  assert.match(ui.byId('filterDeviceGroup').innerHTML, /NAS · a/);
  assert.match(ui.byId('filterDeviceGroup').innerHTML, /NAS · b/);
  ui.setReplicaValue(2);
  assert.deepEqual(ui.visible(), ['both']);
  ui.resetAllFilters();
  ui.setDeviceFilter(3);
  assert.deepEqual(ui.visible(), ['both']);
  ui.resetAllFilters();
  ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'b' }]);
  ui.setStatusFilter('cloud');
  assert.deepEqual(ui.visible(), ['both']);
});

test('多选目录统计和批量下载递归去重，保留固定策略，跳过本地和不可用文件', async () => {
  const ui = desktop([share('A', [
    { path: 'dir/sub/a', size: 1024, holders: ['nas'] },
    { path: 'dir/b', size: 512, holders: ['nas'], pinned: true },
    { path: 'dir/c', size: 256, holders: [], local: true },
    { path: 'dir/d', size: 256, holders: [] },
  ], { nas: 'NAS' })]);
  ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'nas' }]);
  const folder = ui.state.repos[0].files[0];
  ui.state.selectedIds.add(folder.id);
  ui.updateFloatingBar();
  assert.match(ui.byId('selectedStatsText').textContent, /1 项 · 2.0 KB/);
  ui.state.selectedIds.add(folder.children[0].children[0].id);
  ui.updateFloatingBar();
  assert.match(ui.byId('selectedStatsText').textContent, /2 项 · 2.0 KB/);
  await ui.batchDownloadSelected();
  assert.deepEqual(ui.calls, [
    { command: 'download_file', id: 'A', path: 'dir/sub/a' },
    { command: 'download_file', id: 'A', path: 'dir/b', inherit: true },
    { command: 'list_folders' },
  ]);
  assert.ok(ui.messages.some(text => text.includes('跳过 1 个')));
  assert.equal(ui.state.selectedIds.size, 0);
});

test('批量下载在设备重连后自动开始，单项失败不会中断后续文件或锁住队列', async () => {
  const entries = Array.from({ length: 5 }, (_, i) => ({ path: 'dir/' + i, size: 1, holders: ['nas'] }));
  const ui = desktop([share('A', entries)]);
  const id = ui.state.repos[0].files[0].id;
  ui.state.selectedIds.add(id);
  await ui.batchDownloadSelected();
  assert.equal(ui.calls.length, 0);
  assert.equal(ui.state.selectedIds.size, 0);
  assert.ok(ui.messages.some(text => text.includes('持有设备上线后将自动开始下载')));
  const invoke = ui.core.invoke;
  let concurrent = 0, peak = 0;
  ui.core.invoke = async (command, args) => {
    if (command !== 'download_file') return invoke(command, args);
    peak = Math.max(peak, ++concurrent);
    await invoke(command, args);
    concurrent--;
    if (args.path === 'dir/1') throw new Error('download interrupted');
  };
  await ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'nas' }]);
  assert.equal(peak, 3);
  assert.equal(ui.calls.filter(c => c.command === 'download_file').length, 5);
  assert.ok(ui.messages.includes('已下载 4 个，失败 1 个'));
  ui.state.selectedIds.add(ui.state.repos[0].files[0].children[1].id);
  ui.core.invoke = invoke;
  await ui.batchDownloadSelected();
  assert.equal(ui.calls.filter(c => c.path === 'dir/1').length, 2);
  assert.ok(ui.messages.includes('已下载 1 个文件'));
});

test('全局搜索合并各仓库设备，清空搜索后移除不再适用的设备筛选', () => {
  const ui = desktop([
    share('A', [{ path: 'a.jpg', holders: ['a'] }], { a: '主机' }),
    share('B', [{ path: 'b.jpg', holders: ['b'] }], { b: '远端', a: '主机' }),
  ]);
  ui.selectRepo(ui.state.repos.find(repo => repo.backendId === 'A').id);
  ui.handleSearchInput('jpg');
  assert.match(ui.byId('filterDeviceGroup').innerHTML, /远端/);
  assert.equal(ui.filterDevices().length, 3);
  ui.setDeviceFilter(ui.filterDevices().findIndex(device => device.id === 'b') + 1);
  assert.deepEqual(ui.visible(), ['b.jpg']);
  ui.clearSearch();
  assert.equal(ui.state.deviceFilter, 'all');
  assert.deepEqual(ui.visible(), ['a.jpg']);
  assert.doesNotMatch(ui.byId('filterDeviceGroup').innerHTML, /远端/);
});

test('搜索目录展开可见未匹配的子项，匹配项不重复，退出搜索恢复原目录状态', () => {
  const ui = desktop([share('A', [
    { path: 'photos/a.jpg' }, { path: 'photos/photos.jpg' }, { path: 'photos/sub/b' },
  ])]);
  const dir = ui.state.repos[0].files[0];
  ui.handleSearchInput('photos');
  assert.deepEqual(ui.visible(), ['photos', 'photos/photos.jpg']);
  ui.toggleFolderExpand(dir.id);
  assert.deepEqual(ui.visible(), ['photos', 'photos/a.jpg', 'photos/photos.jpg', 'photos/sub']);
  ui.toggleFolderExpand(dir.children[2].id);
  assert.equal(ui.visible().at(-1), 'photos/sub/b');
  ui.toggleFolderExpand(dir.id);
  assert.deepEqual(ui.visible(), ['photos', 'photos/photos.jpg']);
  ui.clearSearch();
  assert.deepEqual(ui.visible(), ['photos']);
});

test('目录树倒序只反转同层条目，不拆散父子关系或修改原索引', () => {
  const ui = desktop([share('A', [{ path: 'dir/a' }, { path: 'dir/b' }, { path: 'z' }])]);
  ui.toggleFolderExpand(ui.state.repos[0].files[0].id);
  ui.setSortOrder('desc');
  assert.equal(ui.state.sortBy, 'default');
  assert.deepEqual(ui.visible(), ['z', 'dir', 'dir/b', 'dir/a']);
  ui.setSortOrder('asc');
  assert.deepEqual(ui.visible(), ['dir', 'dir/a', 'dir/b', 'z']);
});

test('跨仓库同路径同哈希的传输只更新目标仓库', async () => {
  const entry = { path: 'a.bin', content_hash: 'same', size: 100, holders: ['a'] };
  const ui = desktop([share('A', [entry]), share('B', [entry])]);
  ui.core.invoke = async () => ({
    received_bytes: 30, sent_bytes: 0, synced_bytes: 0,
    active: [{ id: 12, folder_id: 'B', path: 'a.bin', hash: 'same', size: 100,
      processed: 30, bytes: 30, peer: 'a', upload: false }],
  });
  await ui.sampleTransfers();
  const [a, b] = ui.state.repos.map(repo => repo.files[0].id);
  assert.equal(ui.state.activeDownloads[a], undefined);
  assert.equal(ui.state.activeDownloads[b].progress, 30);
});

test('覆盖率按文件计数，区分历史和近期清单，上线建议只计算新增文件', () => {
  const repo = share('A', [
    { path: 'local', size: 1, local: true, holders: ['a'] },
    { path: 'nested/direct', size: 2, holders: ['a', 'a', 'b'] },
    { path: 'shared', size: 3, holders: ['b', 'c'] },
    { path: 'onlyB', size: 4, holders: ['b'] },
    { path: 'onlyC', size: 5, holders: ['c'] },
    { path: 'lost', size: 6, holders: [] },
    { path: 'old', size: 7, holders: ['old'] },
  ], { a: 'NAS', b: '离线<B>', c: '笔记本', old: '历史' });
  repo.index.inventory_times.old -= 120000;
  const ui = desktop([repo, share('B', [{ path: 'local', local: true, size: 1 }])]);
  ui.updateSharedConnections(['a', 'old'].map(second => ({ share: 'A', first: 'local', second })));
  const s = ui.summarizeCopies([ui.getActiveRepo()], true);
  assert.deepEqual([s.count, s.bytes, s.local, s.online, s.known], [7, 28, 1, 2, 6]);
  assert.deepEqual([s.unique, s.missing, s.waiting, s.stale], [3, 1, 3, 1]);
  assert.deepEqual(Array.from(ui.suggestedDevices(s), step => [step.id, step.gain]), [['b', 2], ['c', 1]]);
  assert.equal(s.devices.get('b').atRisk, 4);
  ui.openCoverage(false);
  assert.match(ui.byId('coverageBody').innerHTML, /离线&lt;B&gt;（\+2）/);
  ui.inspectCoverage('risk', 2);
  assert.match(ui.byId('coverageFiles').innerHTML, /onlyB/);
  assert.doesNotMatch(ui.byId('coverageFiles').innerHTML, /shared/);
  ui.changeCopyGoal(3);
  assert.match(ui.byId('coverageFiles').innerHTML, /低于目标 · 7 个文件/);
  ui.openCoverage(true);
  assert.match(ui.byId('coverageBody').innerHTML, /8 个文件/);
  ui.inspectCoverage('online');
  ui.locateCopy(1);
  assert.equal(ui.byId('coverageDialog').open, false);
  assert.ok(ui.visible().includes('nested/direct'));
});

test('对等仓库只列出实际设备，仓库 ID 不作为发布端或副本持有者', () => {
  const ui = desktop([{ id: 'team', directory: 'team', index: {
    peer: 'rs3-abc', share_id: 'team', peers: ['b'], member_names: { b: '电脑 B' },
    files: [{ path: 'doc', size: 1 }],
  } }]);
  const repo = ui.getActiveRepo();
  assert.deepEqual(Array.from(repo.devices, device => device.id), ['local', 'b']);
  assert.equal(repo.devices[1].name, '电脑 B');
  assert.equal(repo.files[0].devices.length, 0);
});

test('未报告的设备不计作持有者，空仓库和接近完整的仓库不会误报完整', () => {
  const ui = desktop([{ id: 'x', directory: 'in', index: {
    peer: 'rs3-x', peers: ['owner'], share_id: 'x', files: [{ path: 'remote', size: 1, holders: [] }],
  } }]);
  ui.updateSharedConnections([{ share: 'x', first: 'local', second: 'owner' }]);
  const s = ui.summarizeCopies(ui.state.repos);
  assert.deepEqual([s.online, s.known, s.unknown, s.missing], [0, 0, 1, 0]);
  assert.equal(ui.coveragePercent(0, 0), '—');
  assert.equal(ui.coveragePercent(99999, 100000), '99.9%');
});

test('等待上线不发起传输，状态轮询后仍可停止，取消与上线同时发生也不启动', async () => {
  const ui = desktop([share('A', [{path: 'notes', holders: ['nas'], content_hash: 'v1'}])]);
  const id = ui.getActiveRepo().files[0].id;
  await ui.startDownload(id);
  await ui.startDownload(id);
  assert.equal(ui.calls.length, 0);
  assert.equal(ui.state.activeDownloads[id].phase, 'waiting');
  assert.match(ui.byId('fileTableBody').innerHTML, /等待持有设备上线/);
  assert.match(ui.byId('inspectorContent').innerHTML, /上线后将自动开始下载/);
  const invoke = ui.core.invoke;
  ui.core.invoke = (cmd, args) => cmd === 'transfer_status'
    ? { active: [], sent_bytes: 0, received_bytes: 0, synced_bytes: 0 } : invoke(cmd, args);
  ui.state.transferDrawerOpen = true;
  ui.state.transferTab = 'details';
  await ui.sampleTransfers();
  assert.equal(ui.state.activeDownloads[id].phase, 'waiting');
  assert.match(ui.byId('transferDrawerContent').children.at(-1).textContent, /等待持有设备上线/);
  const stop = ui.cancelDownload(id);
  const edges = [{ share: 'A', first: 'local', second: 'nas' }];
  await ui.updateSharedConnections(edges);
  await stop;
  await ui.updateSharedConnections(edges);
  assert.equal(ui.state.activeDownloads[id], undefined);
  assert.deepEqual(ui.calls, [{command:'cancel_download', id:'A', path:'notes', queued:true}]);
  await ui.startDownload(id);
  assert.equal(ui.calls.filter(call => call.command === 'download_file').length, 1);
});

test('只在对应持有设备上线后发起一次下载，等待中的文件版本变化会移出任务', async () => {
  const repo = share('A', [{path: 'x', holders: ['nas'], content_hash: 'v1'},
    {path: 'y', holders: ['nas'], content_hash: 'v1'}]);
  const ui = desktop([repo]);
  const [x,y] = ui.getActiveRepo().files;
  await ui.startDownload(x.id);
  await ui.setEntryAvailability(y.id, 'pinned');
  await ui.updateSharedConnections([{share:'A', first:'local', second:'other'}]);
  assert.equal(ui.calls.filter(c => c.command === 'download_file').length, 0);
  assert.deepEqual(ui.calls.find(c => c.command === 'set_availability'),
    {command:'set_availability',id:'A',path:'y',availability:'pinned',deferDownloads:true});
  repo.index.files[0].content_hash = 'v2';
  const edges = [{share:'A', first:'local', second:'nas'}];
  await Promise.all([ui.updateSharedConnections(edges), ui.updateSharedConnections(edges)]);
  assert.deepEqual(ui.calls.filter(c => c.command === 'download_file'),
    [{command:'download_file', id:'A', path:'y', inherit:true}]);
  assert.ok(ui.messages.some(m => m.includes('已变更或移除')));
});

test('进行中的下载发送停止命令，取消不报下载失败并且允许手动重启', async () => {
  const ui = desktop([share('A', [{path:'a', holders:['nas']}])]);
  const id = ui.getActiveRepo().files[0].id;
  await ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
  let stop;
  const invoke = ui.core.invoke;
  ui.core.invoke = (cmd, args) => {
    if (cmd === 'download_file') return new Promise((resolve,reject) => { stop = () => reject('下载已停止'); });
    if (cmd === 'cancel_download') {
      assert.equal(args.queued, false);
      stop();
      return true;
    }
    return invoke(cmd,args);
  };
  const running = ui.startDownload(id);
  await ui.cancelDownload(id);
  await running;
  assert.equal(ui.state.activeDownloads[id], undefined);
  assert.ok(ui.messages.includes('已停止下载 a'));
  assert.ok(!ui.messages.some(m => m.includes('失败')));
  ui.core.invoke = invoke;
  await ui.startDownload(id);
  assert.ok(ui.messages.includes('已下载 1 个文件'));
});

test('仓库状态区分本地、可获取、等待上线，分布页显示独占文件大小', () => {
  const repo = share('A', [{path: 'x', holders: ['nas']}]);
  const ui = desktop([repo]);
  const pill = ui.byId('repoHealthPill');
  assert.equal(pill.textContent, '1 个文件的持有设备未上线');
  ui.openCoverage(false);
  assert.match(ui.byId('coverageBody').innerHTML, /独占文件\/大小/);
  ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
  assert.equal(pill.textContent, '可获取全部文件');
  repo.index.files[0].local = true;
  ui.updateSharedConnections([]);
  assert.equal(pill.textContent, '文件全部在本地');
});

test('三个下载槽占满时持有设备上线，空出槽位后仍能自动下载，可取消排队项', async () => {
  const entries = ['wait', 'a', 'b', 'c', 'cancel'].map(path =>
    ({ path, holders: [path === 'wait' ? 'nas' : 'other'] }));
  const ui = desktop([share('A', entries)]);
  const edges = [{share:'A', first:'local', second:'other'}];
  await ui.updateSharedConnections(edges);
  const invoke = ui.core.invoke;
  const starts = [], finish = [];
  ui.core.invoke = async (cmd, args) => {
    if (cmd !== 'download_file') return invoke(cmd, args);
    starts.push(args.path);
    if (args.path !== 'wait') await new Promise(resolve => finish.push(resolve));
  };
  for (const file of ui.getActiveRepo().files) ui.state.selectedIds.add(file.id);
  const running = ui.batchDownloadSelected();
  assert.deepEqual(starts, ['a', 'b', 'c']);
  await ui.cancelDownload(ui.getActiveRepo().files[4].id);
  await ui.updateSharedConnections([...edges, {share:'A', first:'local', second:'nas'}]);
  assert.deepEqual(starts, ['a', 'b', 'c']);
  for (const done of finish) done();
  await running;
  assert.deepEqual(starts, ['a', 'b', 'c', 'wait']);
});

test('表头切换同层排序，文件夹保留操作，副本数量只算持有全部子文件的设备', () => {
  const ui = desktop([share('A', [
    {path:'dir/b', holders:['nas','pc'], size:3, local:true},
    {path:'dir/a', holders:['nas'], size:2},
    {path:'z', holders:['nas','pc'], size:1},
  ])]);
  const dir = ui.getActiveRepo().files[0];
  assert.deepEqual(dir.devices, ['nas']);
  assert.match(ui.byId('repoListContainer').innerHTML, /在线 1\/3/);
  ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
  assert.match(ui.byId('repoListContainer').innerHTML, /在线 2\/3/);
  const table = ui.byId('fileTableBody');
  assert.match(table.innerHTML, /下载文件夹/);
  assert.match(table.innerHTML, /节省本机空间/);
  assert.doesNotMatch(table.innerHTML, /直接连接/);
  ui.toggleFolderExpand(dir.id);
  ui.sortColumn('size');
  assert.deepEqual(ui.visible(), ['z','dir','dir/a','dir/b']);
  ui.sortColumn('size');
  assert.deepEqual(ui.visible(), ['dir','dir/b','dir/a','z']);
  ui.sortColumn('replicas');
  assert.deepEqual(ui.visible(), ['dir','dir/a','dir/b','z']);
  ui.sortColumn('name');
  assert.deepEqual(ui.visible(), ['dir','dir/a','dir/b','z']);
});

test('细节视图按设备合并跨仓库的上行和下行，已结束的小文件也计入采样', async () => {
  const ui = desktop([share('A', [], { nas: 'NAS', other: 'PC' }),share('B', [], { nas: 'NAS' })]);
  let now = 0;
  ui.performance.now = () => now;
  ui.core.invoke = async () => ({ received_bytes: now, sent_bytes: now, synced_bytes: 0, active: [],
    peers: { nas: { received: now ? 1024 : 0, sent: now ? 2048 : 0 } } });
  await ui.sampleTransfers();
  now = 1000;
  await ui.sampleTransfers();
  ui.setTransferTab('nodes');
  const drawer = ui.byId('transferDrawerContent');
  assert.equal(drawer.children.length, 3);
  assert.match(drawer.children[1].innerHTML, /NAS.*下载 1.0 KB\/s.*上传 2.0 KB\/s/s);
  assert.match(drawer.children[2].innerHTML, /PC.*下载 0 B\/s.*上传 0 B\/s/s);
  now = 2000;
  await ui.sampleTransfers();
  assert.match(drawer.children[1].innerHTML, /上传 0 B\/s/);
});

test('切换存储需确认，普通文件也可保存历史，查看历史只列旧版本，恢复需确认并绑定仓库', async () => {
  const ui = desktop([share('A', [])]);
  const el = ui.byId;
  const invoke = ui.core.invoke;
  const actions = [];
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return {kind:'files',supports_blocks:true,block_store:false, history_limit:3};
    if (command === 'index_sizes') return [0, 0];
    if (command === 'local_versions') {
      actions.push(args);
      return {stored_bytes:50,logical_bytes:100,versions:[
        {id:9,current:true,path:'current',recorded_ms:1,size:10},
        {id:8,current:false,path:'旧文件.txt',recorded_ms:1,size:10},
      ]};
    }
    return invoke(command, args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(el('historyRow').hidden, false);
  assert.match(el('historyMethod').textContent, /时间戳后缀/);
  el('repoStorageKind').value = 'blocks';
  el('repoStorageKind').listeners.change();
  assert.equal(el('layoutConfirm').hidden, false);
  assert.match(el('layoutWarning').textContent, /数小时/);
  el('layoutCancel').listeners.click();
  assert.equal(el('repoStorageKind').value, 'files');
  assert.ok(!ui.calls.some(c => c.command === 'rebuild_storage'));
  el('historyLimit').value = '4';
  await el('historyLimit').listeners.change();
  const save = ui.calls.find(call => call.command === 'save_storage_options');
  assert.equal(save.options.block_store, false);
  assert.equal(save.options.history_limit, 4);
  await el('showHistory').listeners.click();
  assert.equal(el('historyItems').children.length,1);
  const [name,restore] = el('historyItems').children[0].children;
  assert.match(name.textContent,/旧文件/);
  restore.listeners.click();
  assert.equal(actions.length,1);
  restore.listeners.click();
  assert.deepEqual({...actions[1]}, {id:save.id,action:'restore',version:8,expected:'旧文件.txt'});
});

test('分块完整性检查只读，显示异常详情，切换仓库后忽略旧结果', async () => {
  const ui = desktop([share('A', []), share('B', [])]);
  const el = ui.byId;
  const invoke = ui.core.invoke;
  let finish;
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return { block_store: true };
    if (command === 'index_sizes') return [0, 0];
    if (command === 'verify_local_blocks') return new Promise(resolve => { finish = resolve; });
    return invoke(command, args);
  };
  await ui.openRepoSettings(ui.state.repos[0].id);
  const pending = el('verifyBlocks').listeners.click();
  assert.equal(el('verifyBlocks').disabled, true);
  finish({ blocks: 3, versions: 4, damaged: 1, issues: ['<doc> 版本 #3 数据块缺失'] });
  await pending;
  assert.match(el('verifyStatus').textContent, /1 个异常版本/);
  assert.match(el('verifyIssues').children[0].textContent, /<doc>/);
  const late = el('verifyBlocks').listeners.click();
  await ui.openRepoSettings(ui.state.repos[1].id);
  finish({ blocks: 0, versions: 0, damaged: 0, issues: [] });
  await late;
  assert.equal(el('verifyPanel').hidden, true);
  assert.equal(el('verifyBlocks').disabled, false);
  assert.equal(ui.calls.some(c => c.command === 'local_versions'), false);
});

test('历史按游标翻页，缩短保留期先确认，取消不写设置', async () => {
  const ui = desktop([share('A', [])]);
  const el = ui.byId;
  const invoke = ui.core.invoke;
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return { block_store: true, history_limit: 4, history_days: 0 };
    if (command === 'index_sizes') return [0, 0];
    if (command === 'local_versions') return {
      stored_bytes: 30, logical_bytes: 60, history_count: 51, next_before: args.before ? null : 16,
      versions: [{ id: 3, path: args.before ? '上一年' : '今天', recorded_ms: 1, size: 5 }],
    };
    return invoke(command, args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  await el('showHistory').listeners.click();
  assert.equal(el('historyPrev').hidden, true);
  await el('historyNext').listeners.click();
  assert.match(el('historyItems').children[0].children[0].textContent, /上一年/);
  assert.equal(el('historyNext').hidden, true);
  await el('historyPrev').listeners.click();
  assert.equal(el('historyPrev').hidden, true);
  el('historyDays').value = 7;
  await el('historyDays').listeners.change();
  assert.equal(el('retentionConfirm').hidden, false);
  el('retentionCancel').listeners.click();
  assert.equal(Number(el('historyDays').value), 0);
  assert.equal(ui.calls.some(c => c.command === 'save_storage_options'), false);
  el('historyDays').value = 30;
  await el('historyDays').listeners.change();
  await el('retentionApply').listeners.click();
  assert.equal(ui.calls.find(c => c.command === 'save_storage_options').options.history_days, 30);
  assert.equal(el('historyDays').disabled, false);
});

test('缩略图进度只统计未下载的图片，缺项和本机已有原图区分显示', async () => {
  const ui = desktop([share('A', [
    {path:'a.png', has_preview:true}, {path:'b.webp'}, {path:'c.jpg',local:true}, {path:'d.txt'}
  ])]);
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd, args) => cmd === 'storage_options' ? {thumbnails:true}
    : cmd === 'index_sizes' ? [0,0] : invoke(cmd, args);
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(ui.byId('thumbCoverage').hidden, false);
  assert.equal(ui.byId('thumbBar').max, 2);
  assert.equal(ui.byId('thumbBar').value, 1);
  assert.match(ui.byId('thumbStatus').textContent, /50%.*还缺 1 张/);
});

test('索引开关保存完整配置，仅刷新索引，失败后恢复开关', async () => {
  const ui = desktop([share('A', [{path:'远端.png', dimensions:[2,3], has_preview:true}])]);
  const el = ui.byId;
  const invoke = ui.core.invoke;
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return {idle_days:0, thumbnails:false, metadata:true, generate_for_peers:true};
    if (command === 'index_sizes') return [1024, 512];
    return invoke(command, args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.match(el('indexCoverage').textContent, /已缓存 1 张缩略图、1 条尺寸/);
  assert.equal(el('idleDaysRow').hidden, true);
  assert.equal(el('generateForPeers').checked, true);
  el('storeThumbnails').checked = true;
  await el('storeThumbnails').listeners.change();
  const save = ui.calls.find(call => call.command === 'save_storage_options');
  assert.deepEqual({...save.options}, {block_store:false, history_limit:5, history_days:0, quality:'standard', idle_days:0, thumbnails:true, metadata:true, generate_for_peers:true});
  assert.equal(ui.calls.filter(call => call.command === 'refresh_index_only').length, 1);
  el('autoRelease').checked = true;
  await el('autoRelease').listeners.change();
  assert.equal(el('idleDaysRow').hidden, false);
  assert.equal(ui.calls.filter(call => call.command === 'save_storage_options').at(-1).options.idle_days, 30);
  await el('refreshIndex').listeners.click();
  assert.equal(ui.calls.filter(call => call.command === 'refresh_index_only').length, 2);
  assert.equal(ui.calls.some(call => call.command === 'download_file'), false);
  ui.core.invoke = async () => { throw Error('read-only'); };
  el('generateForPeers').checked = false;
  await el('generateForPeers').listeners.change();
  assert.equal(el('generateForPeers').checked, true);
  assert.equal(el('generateForPeers').disabled, false);
  assert.match(el('storageSaveStatus').textContent, /已恢复/);
});

test('切换文件夹后忽略前一个文件夹迟到的索引设置', async () => {
  const ui = desktop([share('A', []), share('B', [])]);
  let finish;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'index_sizes') return [0,0];
    if (cmd==='service_plugins') return [];
    if (cmd==='storage_options' && args.id === 'A') return new Promise(resolve => { finish = resolve; });
    return {idle_days:7, thumbnails:true, metadata:false, generate_for_peers:false};
  };
  const pending = ui.openRepoSettings(ui.state.repos[0].id);
  await ui.openRepoSettings(ui.state.repos[1].id);
  finish({idle_days:0, thumbnails:false, metadata:true, generate_for_peers:true});
  await pending;
  assert.equal(ui.byId('idleDays').value, 7);
  assert.equal(ui.byId('storeThumbnails').checked, true);
  assert.equal(ui.byId('generateForPeers').checked, false);
});

test('设置页打开期间后台索引发生变化时同时更新缩略图数量和大小', async () => {
  const repo = share('A', [{path:'a.jpg', has_preview:false}]);
  const ui = desktop([repo]);
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'storage_options') return {idle_days:0, thumbnails:true, metadata:false};
    if (cmd === 'index_sizes') return [1024, repo.index.files[0].has_preview ? 500 : 0];
    return invoke(cmd, args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(ui.byId('indexThumbSizeText').textContent, '0 B');
  repo.index.files[0].has_preview = true;
  await ui.loadFolders();
  await new Promise(resolve => setImmediate(resolve));
  assert.match(ui.byId('indexCoverage').textContent, /已缓存 1 张/);
  assert.equal(ui.byId('indexThumbSizeText').textContent, '500 B');
});

test('下载文件夹保留子项的固定设置，整组停止后不会因上线重启', async () => {
  const ui = desktop([share('A', [
    {path:'dir/sub/a', holders:['nas'], pinned:true}, {path:'dir/b', holders:['nas']},
    {path:'dir/c', local:true, pinned:true}, {path:'other', holders:['nas']},
  ])]);
  const dir = ui.getActiveRepo().files.find(item => item.path === 'dir');
  await ui.startDownload(dir.id);
  assert.equal(Object.keys(ui.state.activeDownloads).length, 2);
  assert.match(ui.byId('fileTableBody').innerHTML, /停止文件夹下载/);
  await ui.stopFolderDownloads(dir.id);
  assert.equal(Object.keys(ui.state.activeDownloads).length, 0);
  ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
  assert.equal(ui.calls.some(c => c.command === 'download_file'), false);
  await ui.startDownload(dir.id);
  assert.equal(ui.calls.some(c => c.command === 'set_availability'), false);
  assert.deepEqual(ui.calls.filter(c => c.command === 'download_file').map(c => [c.path,!!c.inherit]).sort(),
    [['dir/b',false],['dir/sub/a',true]]);
});

test('接收成员上传时先展示新文件和下载进度，落盘后保留同一条目', async () => {
  const repo = share('A', [], {nas:'NAS'});
  const ui = desktop([repo]);
  let active = [{folder_id:'A', id:1, peer:'nas', path:'new.bin', hash:'abc', upload:false, size:100, processed:42, bytes:42}];
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd,args) => cmd === 'transfer_status'
    ? {active,received_bytes:42,sent_bytes:0,synced_bytes:0} : invoke(cmd,args);
  await ui.sampleTransfers();
  const row = ui.getActiveRepo().files[0];
  assert.equal(row.availability, 'cloud');
  assert.equal(ui.state.activeDownloads[row.id].progress, 42);
  assert.match(ui.byId('fileTableBody').innerHTML, /正在下载/);
  repo.index.files.push({path:'new.bin', content_hash:'abc', size:100, local:true});
  active = [];
  await ui.sampleTransfers();
  const files = ui.getActiveRepo().files;
  assert.equal(files.length, 1);
  assert.equal(files[0].id, row.id);
  assert.equal(files[0].availability, 'local');
  assert.equal(ui.state.activeDownloads[row.id], undefined);
});

test('全设备删除必须确认，确认时使用弹窗打开时的目录和版本', async () => {
  const repo = share('A', [{path:'docs/a',content_hash:'v1'}, {path:'docs/sub/b',content_hash:'v2'}, {path:'other',content_hash:'v3'}]);
  repo.backup_deleted = true;
  const ui = desktop([repo]);
  ui.openDelete(ui.getActiveRepo().files.find(file => file.path === 'docs').id);
  assert.equal(ui.byId('deleteEverywhere').open,true);
  assert.match(ui.byId('deleteBackup').textContent,/RustSync\/backup/);
  assert.equal(ui.calls.length,0);
  repo.index.files[0].content_hash = 'v4';
  await ui.byId('deleteForm').listeners.submit({preventDefault(){}});
  const call = ui.calls.find(c => c.command === 'delete_everywhere');
  assert.equal(call.path,'docs');
  assert.deepEqual({...call.expected},{'docs/a':'v1','docs/sub/b':'v2'});
});

test('后台索引可查看进度，运行中修改质量会在本次结束后合并刷新', async () => {
  const ui = desktop([share('A',[])]);
  const pending = [];
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'storage_options') return {idle_days:0,thumbnails:true,metadata:false,quality:'compact'};
    if (cmd === 'refresh_index_only') { pending.push(args.finished); return; }
    if (cmd === 'index_sizes') return [0,0];
    if (cmd === 'transfer_status') return {active:[],index_tasks:[{directory:'A',phase:'生成图片索引',done:3,total:8}]};
    return invoke(cmd,args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  const quality = ui.byId('indexQuality');
  assert.equal(quality.value,'compact');
  await ui.byId('refreshIndex').listeners.click();
  assert.equal(quality.disabled,false);
  assert.equal(ui.byId('refreshIndex').disabled,true);
  await ui.sampleTransfers();
  assert.match(ui.byId('indexProgress').children[0].textContent,/3 \/ 8（37%）/);
  quality.value = 'high';
  await quality.listeners.change();
  assert.equal(ui.calls.find(c => c.command === 'save_storage_options').options.quality,'high');
  assert.equal(pending.length,1);
  await pending[0].onmessage(null);
  assert.equal(pending.length,2);
  await pending[1].onmessage(null);
  assert.equal(ui.byId('refreshIndex').disabled,false);
});

test('文件与文件夹使用相同图钉、选中状态和切换操作，空子目录不影响固定状态', async () => {
  const repo = share('A', [{path:'docs/a.txt', local:true, pinned:true}]);
  repo.index.directories = ['docs/empty'];
  const ui = desktop([repo]);
  const folder = ui.getActiveRepo().files[0];
  const file = folder.children.find(child => child.type === 'file');
  ui.toggleFolderExpand(folder.id);
  const table = ui.byId('fileTableBody');
  const checkPins = pinned => {
    const pins = [...table.innerHTML.matchAll(/<button [^>]*class="pin-action"[^>]*>[\s\S]*?<\/button>/g)];
    assert.equal(pins.length, 2);
    for (const [button] of pins) {
      assert.match(button, /data-lucide="pin"/);
      assert.ok(button.includes(`aria-pressed="${pinned}"`));
      assert.ok(button.includes(pinned ? 'title="取消始终保存在此设备"' : 'title="始终保存在此设备"'));
    }
    assert.doesNotMatch(table.innerHTML, /pin-off/);
    assert.equal((table.innerHTML.match(/data-lucide="cloud-off"/g) ?? []).length, pinned ? 0 : 2);
  };
  checkPins(true);
  assert.equal((table.innerHTML.match(/title="始终保存在此设备"/g) ?? []).length, 2);
  for (const item of [file, folder]) {
    ui.openContextMenu(item.id, ui.state.activeRepoId, {preventDefault(){},stopPropagation(){}});
    assert.match(ui.byId('contextMenu').innerHTML, /取消始终保存在此设备/);
  }
  const invoke = ui.core.invoke;
  ui.core.invoke = (command,args) => {
    if (command === 'set_availability') repo.index.files[0].pinned = args.availability === 'pinned';
    return invoke(command,args);
  };
  await ui.toggleAlwaysOffline(folder.id);
  checkPins(false);
  await ui.toggleAlwaysOffline(file.id);
  checkPins(true);
  assert.deepEqual(ui.calls.filter(call => call.command === 'set_availability').map(call => [call.path,call.availability]),
    [['docs','offline'],['docs/a.txt','pinned']]);
  for (const view of ['tiles','grid']) {
    ui.setFileView(view);
    assert.match(ui.byId('fileCardView').innerHTML, /1 个文件 · 始终保存在此设备/);
  }
});

test('固定策略和实际持有分别展示，部分下载的文件夹不显示本地完成标记', () => {
  const ui = desktop([share('A', [
    {path:'docs/a.txt',local:true,pinned:true},
    {path:'docs/b.txt',local:false,pinned:true,holders:['nas']},
  ])]);
  const markup = ui.byId('fileTableBody').innerHTML;
  assert.match(markup, /class="pin-action" aria-pressed="true"/);
  assert.match(markup, /下载文件夹/);
  assert.doesNotMatch(markup, /check-circle-2|pin-off/);
  ui.setFileView('grid');
  assert.doesNotMatch(ui.byId('fileCardView').innerHTML, /始终保存在此设备/);
});

test('共享路由消失时忽略历史邻居，路径恢复仅重启未取消的任务', async () => {
  const ui = desktop([share('A', [
    { path: 'keep', holders: ['nas'], content_hash: 'v1' },
    { path: 'stop', holders: ['nas'], content_hash: 'v2' },
  ])]);
  const invoke = ui.core.invoke;
  const network = { routes: [], forwarded: 4096 };
  ui.core.invoke = (cmd, args) => cmd === 'transfer_status'
    ? { active: [], sent_bytes: 0, received_bytes: 0, synced_bytes: 0, network: structuredClone(network) }
    : invoke(cmd, args);
  await ui.sampleTransfers();
  await ui.updateSharedConnections([{ share: 'A', first: 'relay', second: 'nas' }]);
  const [keep, stop] = ui.getActiveRepo().files;
  await ui.startDownload(keep.id);
  await ui.startDownload(stop.id);
  assert.equal(ui.state.activeDownloads[keep.id].phase, 'waiting');
  await ui.cancelDownload(stop.id);
  network.routes.push({ share: 'B', peer: 'nas', path: ['nas'], latency_ms: 3 });
  await ui.sampleTransfers();
  assert.equal(ui.state.activeDownloads[keep.id].phase, 'waiting');
  network.routes.push({ share: 'A', peer: 'nas', path: ['relay', 'nas'], latency_ms: 10 });
  await ui.sampleTransfers();
  await ui.sampleTransfers();
  assert.deepEqual(ui.calls.filter(c => c.command === 'download_file'),
    [{ command: 'download_file', id: 'A', path: 'keep' }]);
});

test('本机快照与回收站按仓库分页，恢复需确认，跨仓库忽略旧结果', async () => {
  const ui = desktop([share('A', []), share('B', [])]);
  const el = ui.byId;
  const calls = [];
  let release;
  ui.core.invoke = async (command, args) => {
    if (command === 'service_plugins') return [];
    if (command === 'storage_options') return { block_store: true };
    if (command === 'index_sizes') return [0, 0];
    calls.push({ command, ...args });
    if (command === 'change_snapshot') return '完成';
    if (args.before) return new Promise(resolve => { release = resolve; });
    return { items: [{id: 9, trash: args.trash, files: 2, first_path: '<a>.txt', bytes: 12, created_ms: 1}], next_before: 9 };
  };
  await ui.openRepoSettings(ui.state.repos[0].id);
  await el('snapshotCreate').listeners.click();
  assert.equal(calls[0].action, 'create');
  assert.equal(calls[1].trash, false);
  await el('snapshotTrash').listeners.click();
  const [label, recover] = el('snapshotItems').children[0].children;
  assert.match(label.textContent, /<a>.txt/);
  recover.listeners.click();
  assert.equal(calls.length, 3);
  await recover.listeners.click();
  assert.equal(calls[3].action, 'recover');
  assert.equal(calls[3].snapshot, 9);
  const pending = el('snapshotNext').listeners.click();
  assert.equal(calls.at(-1).before, 9);
  assert.equal(calls.at(-1).trash, true);
  await ui.openRepoSettings(ui.state.repos[1].id);
  release({items: []});
  await pending;
  assert.equal(el('snapshotPanel').hidden, true);
  assert.equal(el('snapshotList').disabled, false);
});

test('始终保存在此设备按仓库合并父子选择，只下载远端文件，重复点击不重复提交', async () => {
  const ui = desktop([share('A', [
    { path: 'dir/a', size: 5, holders: ['nas'] },
    { path: 'dir/b', size: 1, local: true },
  ]), share('B', [{ path: 'dir/a', size: 4, local: true }])]);
  ui.updateSharedConnections([{ share: 'A', first: 'local', second: 'nas' }]);
  const [a, b] = ui.state.repos.map(r => r.files[0]);
  for (const item of [a, a.children[0], b.children[0]]) ui.state.selectedIds.add(item.id);
  await Promise.all([ui.batchPinSelected(), ui.batchPinSelected()]);
  const pins = ui.calls.filter(c => c.command === 'pin_paths');
  assert.deepEqual(pins.map(c => [c.id, ...c.paths]), [['A', 'dir'], ['B', 'dir/a']]);
  assert.deepEqual(ui.calls.filter(c => c.command === 'download_file'),
    [{command:'download_file', id:'A', path:'dir/a', inherit:true}]);
  assert.equal(ui.state.selectedIds.size, 0);
});

test('一个仓库固定失败时其他仓库仍等待设备上线再下载', async () => {
  const ui = desktop(['A','B'].map(id => share(id, [{path:'same', size:1, holders:['nas']}])));
  const invoke = ui.core.invoke;
  ui.core.invoke = async (command,args) => {
    if (command === 'pin_paths' && args.id === 'A') throw new Error('old selection');
    return invoke(command,args);
  };
  for (const repo of ui.state.repos) ui.state.selectedIds.add(repo.files[0].id);
  await ui.batchPinSelected();
  assert.ok(ui.messages.includes('部分仓库未能更新固定策略'));
  assert.equal(ui.calls.filter(c => c.command === 'download_file').length, 0);
  await ui.updateSharedConnections(['A','B'].map(share => ({ share, first:'local', second:'nas' })));
  assert.deepEqual(ui.calls.filter(c => c.command === 'download_file'),
    [{command:'download_file', id:'B', path:'same', inherit:true}]);
});

test('文本预览安全显示代码，切换文件忽略迟到结果，云端不自动取正文', async () => {
  const ui = desktop([share('A', [
    {path:'first.md', size: 10, local:true},
    {path:'next.html', size: 10, local:true},
    {path:'cloud.txt', size: 10, holders:['nas']},
  ])]);
  const [a,b,c] = ui.state.repos[0].files;
  let finish;
  const fetched = [];
  ui.core.invoke = async (command,args) => {
    fetched.push([command,args.path]);
    if (args.path === a.path) return new Promise(resolve => { finish=resolve; });
    return {content:'<b>你好</b>', truncated:true};
  };
  const inspect = item => { ui.state.inspectedId = item.id; ui.renderInspector(); };
  inspect(c);
  inspect(a);
  inspect(b);
  await new Promise(resolve => setImmediate(resolve));
  finish({content:'old', truncated:false});
  await new Promise(resolve => setImmediate(resolve));
  const box = ui.byId('inspectorContent');
  assert.match(box.innerHTML,/&lt;b&gt;你好/);
  assert.match(box.innerHTML,/已截断/);
  assert.doesNotMatch(box.innerHTML,/<b>你好/);
  inspect(c);
  assert.match(box.innerHTML,/下载文件后可预览/);
  assert.deepEqual(fetched,[['preview_text','first.md'],['preview_text','next.html']]);
});

test('音视频和扩展图片格式按本机可用性选择卡片和属性预览', async () => {
  const entries = ['片段.MP4','录音.flac','底片.tiff','云端.webm','远端.mp3','缓存.qoi']
    .map((path, i) => ({path, local: i < 3, size: 2000, has_preview: i === 5}));
  const ui = desktop([share('A', entries)]);
  const files = ui.state.repos[0].files;
  ui.setFileView('grid');
  const cards = ui.byId('fileCardView').innerHTML;
  assert.equal(cards.match(/data-card-thumbnail/g).length, 4);
  assert.match(cards, /data-lucide="film"/);
  assert.deepEqual(Array.from(files.slice(0,3), item => item.contentPreview), ['video','audio','thumbnail']);
  assert.equal(files[5].previewType, 'image/jpeg');
  ui.state.inspectedId = null;
  ui.renderInspector();
  const fetched = [];
  ui.core.invoke = async cmd => { fetched.push(cmd); throw new Error('unavailable'); };
  for (const item of files) {
    ui.state.inspectedId = item.id;
    ui.renderInspector();
    await new Promise(resolve => setImmediate(resolve));
    if (item.path === '片段.MP4') assert.match(ui.byId('inspectorContent').innerHTML, /无法提取视频封面/);
  }
  assert.deepEqual(fetched, ['preview_video','preview_wav','card_thumbnail','preview_file']);
});

test('试听波形来自真实采样，左右声道都计入峰值', () => {
  const data = new ArrayBuffer(44 + 32000);
  const view = new DataView(data);
  view.setUint16(22, 2, true);
  view.setUint32(24, 8000, true);
  view.setUint32(40, 32000, true);
  view.setInt16(46, -32768, true);
  const clip = wavPreview(data);
  assert.equal(clip.audio.duration, '1.0 秒');
  assert.equal(clip.audio.peaks[0], 100);
  assert.equal(clip.audio.peaks[1], 3);
  URL.revokeObjectURL(clip.url);
});

test('Windows 浏览器管理共享时不调用资源管理器，保留快照恢复和历史比较', async () => {
  const repo = share('A', [{ path: 'a.txt', local: true }]);
  repo.view_deletes = { 'a.txt': 'file:1' };
  const ui = desktop([repo], 'Win32', true);
  assert.equal(ui.byId('viewReview').hidden, true);
  const commands = [];
  ui.core.invoke = async command => {
    commands.push(command);
    if (command === 'service_plugins') return [{ id:'org.rustsync.webdav', api_version:1 }];
    if (command === 'storage_options') return { kind: 'files', supports_blocks: true };
    if (command === 'index_sizes') return [0, 0];
    if (command === 'local_snapshots') return {items:[{id:8, trash:false, files:1, created_ms:100, bytes:2048}]};
    throw Error(command);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.ok(!commands.includes('explorer_view'));
  assert.equal(ui.byId('explorerPanel').hidden, true);
  assert.equal(ui.byId('layoutPanel').hidden, false);
  assert.equal(ui.byId('davRow').hidden, false);
  assert.equal(ui.byId('repoPathAction').textContent, '复制路径');
  await ui.byId('snapshotList').listeners.click();
  const labels = ui.byId('snapshotItems').children[0].children.map(el => el.textContent);
  assert.ok(labels.includes('恢复副本'));
  assert.ok(!labels.includes('导出到仓库外'));
  const file = ui.state.repos[0].files[0];
  ui.openContextMenu(file.id, ui.state.activeRepoId, {preventDefault(){},stopPropagation(){}});
  assert.match(ui.byId('contextMenu').innerHTML, /查看服务器路径/);
  await ui.openFileHistory(file.id, true);
  assert.equal(ui.calls.at(-1).compare, true);
  assert.equal(ui.calls.at(-1).canExport, false);
  assert.deepEqual(ui.messages, []);
});

test('从快照浏览单个文件，导出只传文件相对路径，不触发同步恢复', async () => {
  const ui = desktop([share('A', [])]);
  const calls = [];
  ui.core.invoke = async (command, args) => {
    calls.push({command, ...args});
    if (command === 'storage_options') return { block_store: true };
    if (command === 'index_sizes') return [0, 0];
    if (command === 'local_snapshots') return {items:[{id:8, trash:false, files:51, created_ms:100, bytes:2048}]};
    if (command === 'snapshot_entries') return args.after ? [{path:'sub/尾.txt',size:2}] :
      Array.from({length:51},(_,i)=>({path:'dir/' + i, size:1}));
    if (command === 'export_snapshot') return null;
    throw Error(command);
  };
  await ui.openRepoSettings(ui.state.repos[0].id);
  await ui.byId('snapshotList').listeners.click();
  const box = ui.byId('snapshotItems');
  await box.children[0].children.at(-1).listeners.click();
  assert.equal(box.children.at(-1).textContent,'下一页');
  await box.children.at(-1).listeners.click();
  assert.equal(calls.at(-1).after,'dir/49');
  const [label, recover, save] = box.children[1].children;
  assert.match(label.textContent,/尾.txt/);
  assert.equal(recover.textContent,'恢复副本');
  assert.equal(save.textContent,'导出到仓库外');
  await save.listeners.click();
  assert.deepEqual(calls.find(c=>c.command==='export_snapshot'),{command:'export_snapshot', id:'A',snapshot:8,selection:'sub/尾.txt'});
  assert.ok(!calls.some(c=>c.command==='change_snapshot'));
});

test('回收站的未完成删除可保全，保全前不得直接清理，失败后仍可重试', async () => {
  const ui = desktop([share('A', [])]);
  const calls = [];
  let pending = true;
  ui.core.invoke = async (command,args) => {
    if (command === 'service_plugins') return [];
    if (command === 'storage_options') return { block_store:true };
    if (command === 'index_sizes') return [0,0];
    if (command === 'local_snapshots') {
      return {items:[{id:15,trash:true,first_path:'文档.txt',pending,files:1,bytes:12,created_ms:5}]};
    }
    calls.push({command,...args});
    if (calls.length === 1) throw new Error('写入失败');
    pending = false;
    return '已保全';
  };
  await ui.openRepoSettings(ui.state.repos[0].id);
  const load = ui.byId('snapshotTrash').listeners.click;
  const row = () => ui.byId('snapshotItems').children[0].children;
  await load();
  assert.match(row()[0].textContent,/删除中断/);
  assert.equal(row()[1].textContent,'保全暂存文件');
  assert.ok(!row().some(b => b.textContent === '删除'));
  await row()[1].listeners.click();
  assert.match(ui.byId('snapshotStatus').textContent,/写入失败/);
  await load();
  await row()[1].listeners.click();
  assert.equal(calls[1].command,'change_snapshot');
  assert.equal(calls[1].action,'rescue');
  assert.equal(calls[1].snapshot,15);
  assert.ok(row().some(b => b.textContent === '删除'));
  assert.ok(!row().some(b => b.textContent === '保全暂存文件'));
});

test('快照比较支持分页、空文件和按来源导出，退出后释放缓存', async () => {
  const ui = desktop([share('A', [])]);
  const el = ui.byId;
  const calls = [];
  const summary = { added:1, removed:1, modified:49, unchanged:10 };
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return { block_store:true };
    if (command === 'index_sizes') return [0,0];
    calls.push({ command, ...args });
    if (command === 'local_snapshots') return { items: [20,19].map(id => ({ id, trash:false, files:60, bytes:10, created_ms:1 })) };
    if (command === 'compare_snapshots') return { generation:7, page:{summary, more:true, items:[
      {path:'empty',before:0,after:null}, {path:'new',before:null,after:0}, {path:'<title>',before:2,after:2},
    ]}};
    if (command === 'comparison_page') return args.offset === null ? null : {summary,more:false,items:[{path:'tail',before:3,after:4}]};
    if (command === 'export_snapshot') return '完成';
    throw Error(command);
  };
  const rows = () => el('snapshotItems').children;
  const click = (children,text) => children.find(b => b.textContent === text).listeners.click();
  await ui.openRepoSettings(ui.state.repos[0].id);
  await el('snapshotList').listeners.click();
  await click(rows()[1].children,'比较');
  await click(rows()[1].children,'与此快照比较');
  assert.deepEqual(calls.at(-1),{command:'compare_snapshots',id:'A',base:19,target:20});
  assert.match(el('snapshotStatus').textContent,/快照 #19 → 快照 #20/);
  assert.match(rows()[0].children[0].textContent,/已移除.*来源 #19/);
  assert.match(rows()[1].children[0].textContent,/新增.*来源 #20/);
  assert.match(rows()[2].children[0].textContent,/已修改.*<title>/);
  await click(rows(),'下一页');
  assert.equal(calls.at(-1).offset,50);
  assert.equal(calls.at(-1).generation,7);
  await click(rows()[0].children,'导出到仓库外');
  assert.ok(calls.some(c => c.command==='comparison_page' && c.offset===null && c.generation===7));
  assert.deepEqual(calls.find(c => c.command==='export_snapshot'),{command:'export_snapshot',id:'A',snapshot:19,selection:'tail'});
  await click(rows()[0].children,'比较');
  await click(rows(),'与本机目录比较');
  assert.equal(calls.at(-1).target,null);
  assert.match(el('snapshotStatus').textContent,/缺少不代表远端已删除/);
  assert.equal(rows()[1].children,undefined);
  assert.match(rows()[1].textContent,/新增/);
  ui.closeSettings();
  assert.deepEqual(calls.at(-1),{command:'comparison_page',id:'A',generation:7,offset:null});
  assert.ok(!calls.some(c => c.command==='change_snapshot'));
});

test('切换仓库后忽略迟到的快照比较并释放原结果', async () => {
  const ui = desktop([share('A', []),share('B', [])]);
  let finish, released;
  ui.core.invoke = async (command,args) => {
    if (command === 'storage_options') return {block_store:true};
    if (command === 'index_sizes') return [0,0];
    if (command === 'local_snapshots') return {items:[{id:5,trash:false,files:1,bytes:1,created_ms:1}]};
    if (command === 'compare_snapshots') return new Promise(resolve => { finish=resolve; });
    if (command === 'comparison_page') released={...args};
  };
  await ui.openRepoSettings(ui.state.repos[0].id);
  await ui.byId('snapshotList').listeners.click();
  const box=ui.byId('snapshotItems');
  await box.children[0].children.find(b=>b.textContent==='比较').listeners.click();
  const pending=box.children[0].listeners.click();
  await ui.openRepoSettings(ui.state.repos[1].id);
  finish({generation:6,page:{more:true}});
  await pending;
  assert.deepEqual(released,{id:'A',generation:6,offset:null});
  assert.equal(ui.byId('snapshotPanel').hidden,true);
  assert.equal(box.children.length,0);
});

test('离线期间改为固定再取消固定，只更新策略并在上线后继承最新选择', async () => {
  const repo=share('A',[{path:'doc',holders:['nas'],content_hash:'first'}]);
  const ui=desktop([repo]);
  const id=ui.getActiveRepo().files[0].id;
  await ui.startDownload(id);
  await ui.setEntryAvailability(id,'pinned');
  await ui.setEntryAvailability(id,'offline');
  assert.deepEqual(ui.calls.filter(c=>c.command==='set_availability').map(c=>c.availability),['pinned','offline']);
  repo.index.files[0].content_hash='latest';
  const edges=[{share:'A',first:'local',second:'nas'}];
  await Promise.all([ui.updateSharedConnections(edges),ui.updateSharedConnections(edges)]);
  assert.deepEqual(ui.calls.filter(c=>c.command==='download_file'),[{command:'download_file',id:'A',path:'doc',inherit:true}]);
});

test('批量固定返回时重新读取索引，已落盘文件不重复下载',async()=>{
  const repo=share('A',[{path:'ready',holders:['nas']}]);
  const ui=desktop([repo]);
  await ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
  const invoke=ui.core.invoke;
  ui.core.invoke=async(cmd,args)=>{
    if(cmd==='pin_paths') repo.index.files[0].local=true;
    return invoke(cmd,args);
  };
  ui.state.selectedIds.add(ui.getActiveRepo().files[0].id);
  await ui.batchPinSelected();
  assert.ok(!ui.calls.some(c=>c.command==='download_file'));
  assert.equal(Object.keys(ui.state.activeDownloads).length,0);
});

test('无法停止正在保存的下载时不执行释放操作',async()=>{
  const ui=desktop([share('A',[{path:'live',holders:['nas']}])]);
  await ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
  const id=ui.getActiveRepo().files[0].id;
  const invoke=ui.core.invoke;
  let finish;
  ui.core.invoke=async(cmd,args)=>{
    if (cmd==='download_file') return new Promise(resolve=>{finish=resolve;});
    if (cmd==='cancel_download') return false;
    return invoke(cmd,args);
  };
  const download=ui.startDownload(id);
  await ui.freeLocalSpace(id);
  assert.ok(!ui.calls.some(c=>c.command==='set_availability'));
  finish(0);
  await download;
  assert.equal(ui.state.activeDownloads[id],undefined);
});

test('文件菜单按仓库和文件浏览历史，翻页保持筛选，副本不覆盖原文件', async () => {
  const path = '目录/记录.txt';
  const ui = desktop([share('A', [{ path, local:true }]), share('B', [{ path, local:true }])]);
  const el = ui.byId;
  const invoke = ui.core.invoke;
  const actions = [];
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return { block_store:true, history_limit:100 };
    if (command === 'index_sizes') return [0,0];
    if (command === 'local_versions') {
      actions.push({...args});
      if (args.action === 'copy') return 'Recovered-8-restore-abc';
      return { stored_bytes:30, logical_bytes:60, history_count:51, next_before:args.before ? null : 9,
        versions:[{ id:args.before ? 8 : 9, path, recorded_ms:1, size:5 }] };
    }
    return invoke(command, args);
  };
  const folder = ui.state.repos[1].files[0];
  const file = folder.children[0];
  for (const item of [folder,file]) {
    ui.openContextMenu(item.id, ui.state.repos[1].id, {preventDefault(){},stopPropagation(){}});
    assert.equal(el('contextMenu').innerHTML.includes('本机历史版本'), item === file);
  }
  await ui.openFileHistory(file.id);
  assert.deepEqual(ui.calls.at(-1), {command:'openReview',id:'B',path,anchor:null,compare:false,canExport:true});
  await ui.openFileHistory(file.id, true);
  assert.deepEqual(ui.calls.at(-1), {command:'openReview',id:'B',path,anchor:null,compare:true,canExport:true});
  await ui.openRepoSettings(ui.state.repos[1].id, path);
  assert.deepEqual(actions[0], {id:'B',action:'list',version:null,path});
  assert.match(el('historyStats').textContent,/记录.txt/);
  assert.doesNotMatch(el('historyStats').textContent,/本机版本数据/);
  await el('historyNext').listeners.click();
  assert.deepEqual(actions[1], {id:'B',action:'list',version:null,path,before:9});
  const copy = el('historyItems').children[0].children[2];
  copy.listeners.click();
  assert.equal(actions.length,2);
  await copy.listeners.click();
  assert.deepEqual(actions[2], {id:'B',action:'copy',version:8,path});
  assert.match(el('historyStats').textContent,/Recovered-8/);
  await el('showHistory').listeners.click();
  assert.deepEqual(actions[3], {id:'B',action:'list',version:null});
  assert.match(el('historyStats').textContent,/本机版本数据/);
  await el('historyItems').children[0].children.at(-1).listeners.click();
  assert.deepEqual(ui.calls.at(-1), {command:'openReview',id:'B',path,anchor:9,compare:false,canExport:true});
});

test('启动时仅提示未能打开的仓库，其他仓库仍可浏览', async () => {
  const ui = desktop([share('A', [{path:'file.txt',local:true}])]);
  let issues = [];
  const invoke = ui.core.invoke;
  ui.core.invoke = (command,args) => command === 'startup_issues' ? Promise.resolve(issues) : invoke(command,args);
  await ui.reportStartupIssues();
  assert.deepEqual(ui.messages,[]);
  issues = ['改名中断，请核对原文件', '另一个目录暂时无法访问'];
  await ui.reportStartupIssues();
  assert.deepEqual(ui.messages,['部分同步文件夹未能打开']);
  assert.deepEqual(ui.visible(),['file.txt']);
});

test('资源管理器按需浏览区分启用、重连、取消和确认关闭，切换仓库后丢弃旧响应', async () => {
  const ui = desktop([share('one', [])]);
  const view = { id: 'one' };
  const calls = [], errors = [], timers = new Set();
  let cancel = false, failDisable = false, failStatus = false;
  let reads = 0, error = 'PIN failed', visible = true;
  const ctx = {
    state: { settingsScope: 'repo' }, storageView: view, byId: ui.byId,
    clearTimeout(id) { timers.delete(id); }, setTimeout(fn) { timers.add(fn); return fn; }, notices: { error: (...args) => errors.push(args) },
    async invoke(command, args) {
      if (command === 'navigation_entries') {
        reads++;
        return [{id:'one', path:'D:/temp', visible, preferred_visible:false, error}];
      }
      calls.push([command, args]);
      if (command === 'choose_folder' && cancel) return null;
      if (args.action === 'disable' && failDisable) throw Error('unregister failed');
      if (args.action === 'status' && failStatus) throw Error('status failed');
      if (args.action === 'forget') return { path:null, connected:false };
      if (command === 'choose_folder') return 'D:\\浏览';
      if (args.action === 'disable') return { path: null };
      return { automatic: false, path: 'D:\\浏览', connected: args.action !== 'status', count: 7, cache_bytes: args.action === 'clear_cache' ? 0 : 2097152 };
    },
  };
  runInNewContext(appSource.slice(appSource.indexOf('let navigationRequest'), appSource.indexOf('function openAppSettings()')), ctx);
  ctx.layoutKind = o => o.kind || 'files';
  view.options = {kind: 'blocks'};
  runInNewContext(appSource.slice(appSource.indexOf('function renderExplorerMode'), appSource.indexOf('function displayLayout')), ctx);
  const start = appSource.indexOf('async function explorerAction');
  const end = appSource.indexOf('function renderRepoSettings()', start);
  const action = runInNewContext(appSource.slice(start, end) + '\nexplorerAction', ctx);
  await action(view);
  assert.equal(ui.byId('explorerRefresh').textContent, '重连');
  assert.equal(ui.byId('explorerDisable').hidden, true);
  await action(view, 'enable');
  assert.equal(reads, 1);
  assert.equal(ui.byId('explorerDisable').hidden, false);
  assert.equal(ui.byId('repoNavigationDetail').textContent, 'PIN failed');
  assert.equal(calls.at(-1)[1].directory, 'D:\\浏览');
  assert.equal(calls.at(-1)[1].id, 'one');
  assert.equal(ui.byId('explorerEnable').hidden, true);
  assert.match(ui.byId('explorerStatus').textContent, /7 个文件/);
  ctx.confirmExplorerRemoval('disable');
  assert.equal(ui.byId('explorerConfirm').hidden, false);
  ui.byId('explorerCancel').listeners.click();
  assert.equal(ui.byId('explorerConfirm').hidden, true);
  assert.equal(calls.length, 3);
  assert.equal(ui.byId('explorerCacheSize').textContent, '2.0 MiB');
  error = null;
  visible = false;
  await action(view, 'refresh');
  assert.equal(reads, 2);
  assert.doesNotMatch(ui.byId('repoNavigationDetail').textContent, /PIN failed/);
  assert.equal(ui.byId('repoNavigation').checked, false);
  await action(view, 'clear_cache');
  assert.equal(reads, 2);
  assert.equal(ui.byId('explorerClear').hidden, true);
  await action(view, 'disable');
  assert.equal(reads, 3);
  assert.equal(ui.byId('explorerDetails').hidden, true);
  await action(view);
  assert.equal(reads, 4);
  await action(view);
  assert.equal(reads, 4);
  await action(view, 'disable');
  assert.deepEqual(errors, []);
  await action(view, 'enable');
  failDisable = true;
  visible = null;
  await action(view, 'disable');
  assert.match(ui.byId('repoNavigationDetail').textContent, /暂未检测到可用/);
  assert.deepEqual(calls.slice(-2).map(([,arg]) => arg.action), ['disable','status']);
  assert.equal(view.explorer.connected, false);
  assert.equal(ui.byId('explorerDisable').hidden, true);
  assert.equal(ui.byId('explorerForget').hidden, false);
  assert.equal(timers.size, 1);
  assert.match(String(errors[0][1]), /unregister failed/);
  cancel = true;
  await action(view, 'enable');
  assert.equal(timers.size, 1);
  failStatus = true;
  const count = calls.length;
  await action(view, 'status');
  assert.equal(calls.length, count + 1);
  assert.equal(timers.size, 1);
  failStatus = false;
  await action(view);
  ctx.confirmExplorerRemoval('forget');
  assert.equal(ui.byId('explorerForgetHint').hidden, false);
  await ui.byId('explorerRemove').onclick();
  assert.equal(calls.at(-1)[1].action, 'forget');
  assert.equal(timers.size, 0);
  const pending = action(view);
  ctx.storageView = { id: 'two' };
  await pending;
  assert.equal(ui.byId('explorerDetails').hidden, true);
});

test('只暂停指定仓库，暂停期间不允许强制同步，恢复后重新启用', async () => {
  const a = share('A', []), b = share('B', []);
  const ui = desktop([a,b], 'Win32');
  const calls = [];
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd,args) => {
    if (cmd === 'storage_options') return {kind:'files', supports_blocks:true};
    if (cmd === 'index_sizes') return [0,0];
    if (cmd === 'explorer_view') return {automatic:true, path:'C:/a', connected:true, paused:a.paused};
    if (cmd === 'set_sync_paused') {
      calls.push([args.id,args.paused]);
      a.paused=args.paused;
      return;
    }
    return invoke(cmd,args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(ui.byId('pauseSync').textContent,'暂停同步');
  await ui.toggleSyncPause();
  assert.equal(ui.byId('pauseSync').textContent,'恢复同步');
  assert.equal(ui.byId('forceSyncNow').disabled,true);
  assert.equal(ui.state.repos[1].paused,false);
  assert.equal(await ui.forceSync(),false);
  await ui.toggleSyncPause();
  assert.equal(ui.byId('pauseSync').textContent,'暂停同步');
  assert.equal(ui.byId('forceSyncNow').disabled,false);
  assert.deepEqual(calls,[['A',true],['A',false]]);
  assert.ok(!ui.calls.some(c => ['sync_folder','stop_share'].includes(c.command)));
});

test('Windows 普通文件使用工作目录，断线只重连，不要求选择新目录', async () => {
  const ui = desktop([share('A', [])], 'Win32');
  const el = ui.byId, invoke = ui.core.invoke, actions = [];
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'choose_folder') assert.fail('不能选择额外目录');
    if (cmd === 'storage_options') return {kind:'files', supports_blocks:true};
    if (cmd === 'index_sizes') return [0,0];
    if (cmd === 'explorer_view') {
      actions.push(args.action);
      return {automatic:true, path:'C:/photos', connected:args.action === 'refresh', count:12};
    }
    return invoke(cmd,args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(el('explorerPath').textContent, 'C:/photos');
  assert.equal(el('explorerEnable').hidden, true);
  assert.equal(el('explorerDisable').hidden, true);
  assert.equal(el('explorerRefresh').textContent, '重连');
  assert.match(el('explorerHint').textContent, /预览/);
  assert.match(el('explorerHint').textContent, /资源管理器.*仅在线.*其他设备保留文件.*RustSync 内.*删除会同步到其他设备/);
  el('explorerRefresh').listeners.click();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(actions, ['status', 'refresh']);
  assert.match(el('explorerStatus').textContent, /12 个文件/);
});

test('Windows 和 Debian 只在非空目录确认转换，同意不会沿用到新目录', async () => {
  for (const server of [false, true]) {
    const ui = desktop([], 'Win32', server);
    const el = ui.byId;
    const invoke = ui.core.invoke;
    const attempts = [];
    ui.core.invoke = async (command, args) => {
      if (command === 'start_share') {
        attempts.push(args);
        if (!args.confirmed) throw server ? Error('BLOCK_CONVERSION_REQUIRED') : 'BLOCK_CONVERSION_REQUIRED';
      }
      return invoke(command, args);
    };
    el('newRepoPathInput').value = 'data';
    el('createStorage').value = 'blocks';
    el('createStorage').listeners.change();
    const submit = () => el('share-setup-form').listeners.submit({ preventDefault() {} });
    await submit();
    assert.equal(el('createBlockNotice').hidden, false);
    await submit();
    assert.equal(attempts.length, 1);
    el('createBlockConsent').checked = true;
    el('newRepoPathInput').value = 'other';
    await submit();
    assert.equal(attempts.at(-1).confirmed, undefined);
    assert.equal(el('createBlockConsent').checked, false);
    el('createBlockConsent').checked = true;
    await submit();
    const create = ui.calls.find(c => c.command === 'start_share');
    assert.equal(create.storage, 'blocks');
    assert.equal(create.confirmed, true);
    assert.equal(create.mount, undefined);
    assert.ok(!ui.calls.some(c => c.command === 'choose_folder'));
  }
});

test('Windows 和 Debian 共享默认只读，切换仓库时清除密码', async () => {
  for (const server of [true, false]) {
    const ui = desktop([share('A', []), share('B', [])], 'Win32', server);
    const el = ui.byId;
    const changes = [];
    ui.core.invoke = async (cmd, args) => {
      if (cmd === 'storage_options') return { kind:'files', supports_blocks:true };
      if (cmd === 'index_sizes') return [0, 0];
      if (cmd === 'explorer_view') return {};
      if (cmd === 'service_plugins') return [{ id:'org.rustsync.webdav', api_version:1 }];
      if (cmd === 'service_command') {
        assert.equal(args.plugin, 'org.rustsync.webdav');
        assert.equal(args.id, 'A');
        changes.push(args.change);
        const grant = args.change.action === 'grant';
        return { bind:'127.0.0.1:8443', users:grant ? [args.change] : [], password:grant ? 'once' : null };
      }
    };
    await ui.openRepoSettings(ui.state.repos[0].id);
    await el('davOpen').listeners.click();
    assert.equal(el('davToggle').disabled, true);
    el('davName').value = 'guest';
    el('davRoot').value = 'docs';
    await el('davAdd').listeners.click();
    assert.equal(changes.at(-1).role, 'read');
    assert.equal(changes.at(-1).root, 'docs');
    assert.equal(el('davSecret').textContent, 'once');
    await ui.openRepoSettings(ui.state.repos[1].id);
    assert.equal(el('davSecret').textContent, '');
    assert.equal(el('davPanel').hidden, true);
  }
});

test('Windows 空目录创建及加入分块仓库不要求确认或选择挂载', async () => {
  const ui = desktop([], 'Win32');
  const el = ui.byId;
  el('newRepoPathInput').value = 'D:/data';
  el('createStorage').value = 'blocks';
  el('createStorage').listeners.change();
  assert.equal(el('createBlockNotice').hidden, true);
  await el('share-setup-form').listeners.submit({preventDefault() {}});
  el('ipAddressInput').value = 'RS4-test';
  const invoke = ui.core.invoke;
  ui.core.invoke = (cmd,args) => cmd === 'invitation_preview' ? ['B','full'] : invoke(cmd,args);
  await el('ipAddressInput').listeners.input();
  el('receivePath').value = 'D:/receive';
  el('receiveStorage').value = 'blocks';
  el('receiveStorage').listeners.change();
  await ui.submitIpConnect();
  for (const command of ['start_share','join_share']) {
    const request = ui.calls.find(c => c.command === command);
    assert.equal(request.storage,'blocks');
    assert.equal(request.mount, undefined);
    assert.equal(request.confirmed, undefined);
  }
  assert.ok(!ui.calls.some(c => c.command === 'choose_folder'));
});

test('Windows 重建无需挂载，中断后只允许继续同一目标', async () => {
  const ui = desktop([share('A',[])], 'Win32');
  const el = ui.byId;
  let pending, kind = 'files', picks = 0;
  const requests = [];
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd,args) => {
    if (cmd === 'choose_folder') { picks++; return 'D:/view'; }
    if (cmd === 'index_sizes') return [0,0];
    if (cmd === 'explorer_view') return {automatic: !pending && kind === 'files', path: pending || kind === 'blocks' ? null : 'D:/work'};
    if (cmd === 'storage_options') return {kind, rebuilding:pending, supports_blocks:true, block_store:kind==='blocks'};
    if (cmd === 'rebuild_storage') {
      requests.push(args);
      if (!pending) {pending=args.target; throw new Error('被占用');}
      kind=pending; pending=null; return;
    }
    return invoke(cmd,args);
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  el('repoStorageKind').value='blocks';
  el('repoStorageKind').listeners.change();
  await el('layoutApply').listeners.click();
  assert.equal(el('repoStorageKind').disabled,true);
  assert.equal(el('layoutApply').textContent,'继续重建');
  await el('layoutApply').listeners.click();
  assert.equal(requests.length,2);
  assert.ok(requests.every(r => r.target === 'blocks' && r.confirmed && r.id===requests[0].id));
  assert.equal(picks,0);
  assert.equal(el('repoStorageKind').value, 'blocks');
  assert.equal(el('explorerEnable').hidden,false);
  assert.equal(el('explorerDisable').hidden,true);
  assert.match(el('historyMethod').textContent,/有变化的分块/);
});

test('挂载删除按仓库核对，稍后处理不提交，旧对话框不会包含后来删除的文件', async () => {
  const a = share('A', []), b = share('B', []);
  a.view_deletes = {'资料/会议.txt':'ticket-a'};
  b.view_deletes = {'other.txt':'ticket-b'};
  const ui = desktop([a,b],'Win32');
  const el = ui.byId;
  const click = name => el(name).listeners.click();
  const calls = () => ui.calls.filter(c => c.command === 'resolve_explorer_deletes');
  assert.equal(el('viewActions').hidden,false);
  assert.match(el('viewActionsText').textContent,/2 个文件/);
  click('viewReview');
  click('viewLater');
  assert.equal(calls().length,0);
  click('viewReview');
  assert.equal(el('viewDeleteList').children[0].textContent,'资料/会议.txt');
  a.view_deletes['new.txt']='ticket-new';
  await ui.loadFolders();
  await click('viewDelete');
  assert.equal(calls().length,1);
  assert.equal(calls()[0].id,'A');
  assert.equal(calls()[0].delete,true);
  assert.deepEqual({...calls()[0].expected},{'资料/会议.txt':'ticket-a'});
  click('viewReview');
  await click('viewRestore');
  assert.equal(calls()[1].delete,false);
  assert.equal(Object.keys(calls()[1].expected).length,2);
  assert.ok(!ui.calls.some(c => c.command === 'delete_everywhere'));
});

test('挂载冲突可查看原因且不触发全局删除', () => {
  const repo = share('A',[]);
  repo.view_error = '目标路径已被占用';
  const ui = desktop([repo],'Win32');
  assert.equal(ui.byId('viewInspect').hidden,false);
  assert.equal(ui.byId('viewReview').hidden,true);
  assert.match(ui.byId('viewActionsText').textContent,/目标路径/);
  ui.byId('viewInspect').listeners.click();
  assert.ok(ui.messages.includes('挂载操作未完成'));
  assert.equal(ui.calls.length,0);
});

test('挂载目录删除区分文件夹和内容，显示空目录并保留审批版本', async () => {
  const repo = share('A',[]);
  repo.view_deletes = {'资料':'dir:parent','资料/空':'dir:child','资料/文件.txt':'file'};
  const ui = desktop([repo],'Win32');
  const el = ui.byId;
  assert.match(el('viewActionsText').textContent,/2 个文件夹、1 个文件/);
  el('viewReview').listeners.click();
  assert.equal(el('viewDeleteList').children[1].textContent, '资料/空/');
  assert.match(el('viewDelete').textContent,/3 项/);
  await el('viewRestore').listeners.click();
  const call = ui.calls.find(c => c.command === 'resolve_explorer_deletes');
  assert.deepEqual({...call.expected},repo.view_deletes);
});

test('多层空目录单独显示，移动后与同级文件共用目录节点', () => {
  const tree = (files, directoryPaths) => indexTree(files, 'repo', (_, path) => path,
    new Set(['dir:目标']), { directoryPaths });
  const [empty] = tree([], ['资料/空/末级', '资料/空', '资料']);
  assert.equal(empty.filesCount, 0);
  assert.equal(empty.children[0].children[0].path, '资料/空/末级');
  const [moved] = tree([{path:'目标/资料/file.txt', size:3, local:true}],
    ['目标', '目标/资料', '目标/资料/空/末级']);
  assert.equal(moved.expanded, true);
  assert.equal(moved.children.length, 1);
  assert.deepEqual(moved.children[0].children.map(item => item.name), ['空','file.txt']);
  assert.equal(moved.filesCount, 1);
  assert.equal(moved.totalSize, 3);
});


test('安卓返回依次关闭菜单、抽屉、设置和搜索，根页面交还系统', () => {
  const ui = desktop([share('A', [])]);
  ui.configureAndroid();
  ui.byId('ipConnectModal').classList.contains = () => true;
  ui.handleSearchInput('photo');
  ui.showSettings('app');
  ui.toggleLeftSidebar();
  ui.byId('menuShade').hidden = false;
  assert.equal(ui.androidBack(), true);
  assert.equal(ui.byId('menuShade').hidden, true);
  assert.equal(ui.state.leftCollapsed, false);
  assert.equal(ui.androidBack(), true);
  assert.equal(ui.state.leftCollapsed, true);
  assert.equal(ui.state.settingsScope, 'app');
  assert.equal(ui.androidBack(), true);
  assert.equal(ui.state.settingsScope, null);
  assert.equal(ui.state.searchQuery, 'photo');
  assert.equal(ui.androidBack(), true);
  assert.equal(ui.state.searchQuery, '');
  assert.equal(ui.state.home, false);
  assert.equal(ui.androidBack(), true);
  assert.equal(ui.state.home, true);
  assert.equal(ui.androidBack(), false);
});

test('系统主题实时切换，手动选择优先且可恢复跟随', () => {
  const ui = desktop([]);
  let change, dark, saved;
  const media = { matches: false, addEventListener(_, fn) { change = fn; } };
  ui.window.matchMedia = () => media;
  ui.window.addEventListener = () => {};
  ui.document.documentElement = { style: {}, classList: { toggle(_, value) { dark = value; } } };
  ui.byId('themeIcon').parentElement = {};
  ui.localStorage.getItem = () => saved;
  ui.localStorage.setItem = (_, value) => { saved = value; };
  ui.initTheme();
  assert.equal(dark, false);
  media.matches = true;
  change();
  assert.equal(dark, true);
  ui.byId('settingsTheme').value = 'light';
  ui.toggleTheme();
  change();
  assert.equal(dark, false);
  ui.byId('settingsTheme').value = 'system';
  ui.toggleTheme();
  assert.equal(dark, true);
});

test('相同内容的仓库刷新不重建卡片，内容哈希改变时刷新缩略图', () => {
  const ui = desktop([share('A', [{ path: 'a.png', size: 123, local: true }])]);
  const repo = ui.state.repos[0];
  ui.state.fileView = 'grid';
  const container = { dataset: {} };
  assert.equal(ui.renderFileCards(container, repo.files, repo), true);
  container.childElementCount = 1;
  assert.equal(ui.renderFileCards(container, repo.files, repo), false);
  repo.files[0].contentHash = 'different';
  assert.equal(ui.renderFileCards(container, repo.files, repo), true);
});

test('安卓在文件分布明细按返回，先恢复原始滚动位置，再关闭窗口', () => {
  const ui = desktop([share('A', [{ path: 'a.png', size: 123, local: true }])]);
  ui.configureAndroid();
  ui.openCoverage(false);
  const dialog = ui.byId('coverageDialog');
  dialog.id = 'coverageDialog';
  dialog.scrollTop = 312;
  ui.inspectCoverage('all');
  dialog.scrollTop = 900;
  const pane = { childElementCount: 1, replaceChildren() { this.childElementCount = 0; } };
  dialog.querySelector = () => pane;
  ui.document.activeElement = { closest: () => dialog };
  ui.window.Event = Event;
  dialog.dispatchEvent = e => e.type === 'cancel';
  assert.equal(ui.androidBack(), true);
  assert.equal(dialog.open, true);
  assert.equal(dialog.scrollTop, 312);
  assert.equal(ui.androidBack(), true);
  assert.equal(dialog.open, false);
});

test('仓库设置只打开宿主提供且版本兼容的服务插件', async () => {
  const ui = desktop([share('A', [])], 'Win32', false);
  let catalog = [];
  ui.core.invoke = async command => {
    if (command === 'service_plugins') return catalog;
    if (command === 'storage_options') return {kind:'files'};
    if (command === 'index_sizes') return [0,0];
    return {};
  };
  for (const api_version of [1, 2, null]) {
    catalog = api_version ? [{id:'org.rustsync.webdav', api_version}] : [];
    await ui.openRepoSettings(ui.state.activeRepoId);
    assert.equal(ui.byId('davRow').hidden, api_version !== 1);
  }
});

test('服务插件的延迟授权响应不能把密码显示在另一个仓库', async () => {
  const ui = desktop([share('A', []), share('B', [])]);
  let respond;
  ui.core.invoke = async (command, args) => {
    if (command === 'storage_options') return {kind:'files'};
    if (command === 'index_sizes') return [0,0];
    if (command === 'service_plugins') return [{id:'org.rustsync.webdav', api_version:1}];
    if (command === 'service_command') {
      if (args.change.action === 'grant') return new Promise(resolve => { respond = resolve; });
      return {users:[], bind:'127.0.0.1:8443'};
    }
    return {};
  };
  await ui.openRepoSettings(ui.state.repos[0].id);
  await ui.byId('davOpen').listeners.click();
  const pending = ui.byId('davAdd').listeners.click();
  await ui.openRepoSettings(ui.state.repos[1].id);
  respond({password:'late', users:[]});
  await pending;
  assert.equal(ui.byId('davSecret').textContent, '');
  assert.equal(ui.byId('davPanel').hidden, true);
});

test('内置插件默认停用并可直接开关，外部视图从文件安装和卸载', async () => {
  const ui = desktop([share('A', [])], 'Win32');
  const el = ui.byId;
  const registry = {installed:{},disabled:[],enabled_builtins:[]};
  const bundled=JSON.parse(readFileSync(new URL('../src/bundled-views.json',import.meta.url),'utf8'));
  ui.core.invoke = async (command,{request}) => {
    assert.equal(command,'plugin_manager');
    if (request.action === 'install') {
      assert.ok(!bundled.some(p=>p.id===request.manifest.id));
      registry.installed[request.manifest.id] = request.manifest;
    }
    if (request.action === 'toggle') registry.enabled_builtins = request.enabled ? [request.plugin] : [];
    if (request.action === 'remove') delete registry.installed[request.plugin];
    return {services:[],registry,bundled,warnings:[]};
  };
  const click = async id => el(id).listeners.click();
  const body = () => el('pluginBody').children.find(n=>n.className==='plugin-card') ?? el('pluginBody').children[0];
  await click('pluginSettings');
  assert.ok(el('pluginDialog').open);
  assert.ok(el('pluginShortcuts').hidden);
  assert.equal(el('pluginDisabled').textContent,'已停用 2');
  assert.equal(body().children[2].children.length,1);
  await click('pluginDisabled');
  await body().children[0].children[2].listeners.click();
  assert.equal(el('pluginShortcuts').children[0].textContent,'图片画廊');
  assert.deepEqual(registry.installed,{});
  await click('pluginEnabled');
  await body().children[0].children[2].listeners.click();
  assert.ok(el('pluginShortcuts').hidden);
  await click('pluginSettings');
  const picker = el('pluginFile');
  picker.files = [{size:4,text:async () => 'oops'}];
  await picker.listeners.change();
  assert.match(el('pluginNotice').textContent,/无法读取/);
  picker.files = [{size:1024,text:async () => readFileSync(new URL('../examples/comic-reader.rsplugin',import.meta.url),'utf8')}];
  await picker.listeners.change();
  await body().children[1].children[1].listeners.click();
  assert.equal(el('pluginShortcuts').children[0].textContent,'漫画翻页');
  await click('pluginEnabled');
  await body().children[2].children[1].listeners.click();
  await body().children[1].children[1].listeners.click();
  assert.ok(el('pluginShortcuts').hidden);
  assert.deepEqual(registry.installed,{});
});

test('插件视图按扩展名过滤并支持页码、时间和大小排序', () => {
  const files = [10,2,3].map(i => ({type:'file',path:i+'.jpg',ext:'jpg',size:i,modifiedMs:i===3?50:i}));
  files.push({type:'folder',ext:'jpg'},{type:'file',ext:'js'});
  for (const [sort,first] of [['path',2],['size',10],['recent',3]]) {
    const list=matchFiles(files,{extensions:['jpg'],sort});
    assert.equal(list.length,3);
    assert.equal(list[0].size,first);
  }
});

test('导航栏批量操作仅覆盖当前仓库，单仓库可独立恢复显示', async () => {
  const rows = [
    {id:'a', path:'D:/first/books', visible:true},
    {id:'b', path:'D:/second/books', visible:false, preferred_visible:true},
    {id:'old', path:'D:/test/books', visible:true, unmanaged:true},
  ];
  const element = () => ({
    children: [], append(...items) { this.children.push(...items); },
    replaceChildren() { this.children = []; }, setAttribute() {},
    get childElementCount() { return this.children.length; },
  });
  const elements = {};
  const byId = id => elements[id] ??= element();
  const state = {settingsScope:'app', repos:[]};
  const storageView = {id:'b'};
  let release;
  const delay = new Promise(resolve => { release = resolve; });
  const calls = [];
  const context = {state, storageView, byId, document:{createElement:element},
    notices:{error:assert.fail},
    async invoke(command, args) {
      if (command === 'navigation_entries') return structuredClone(rows);
      assert.equal(command, 'set_navigation');
      calls.push([args.id, args.visible]);
      if (args.id === 'a') await delay;
      Object.assign(rows.find(row => row.id === args.id), {visible:args.visible, preferred_visible:args.visible});
    },
  };
  runInNewContext(appSource.slice(appSource.indexOf('let navigationRequest'), appSource.indexOf('function openAppSettings()')), context);
  await context.loadNavigation();
  assert.equal(byId('navigationList').childElementCount, 2);
  assert.equal(byId('otherRootList').childElementCount, 1);
  const oldButton = () => byId('otherRootList').children[0].children[1];
  assert.equal(oldButton().textContent, '移出导航栏');
  const managedInvoke = context.invoke;
  context.invoke = async (command, args) => {
    if (command === 'navigation_entries') return structuredClone(rows);
    assert.equal(command, 'set_other_navigation');
    assert.deepEqual({...args}, {id:'old',path:rows[2].path,visible:!rows[2].visible});
    rows[2].visible = args.visible;
  };
  await oldButton().onclick();
  assert.equal(oldButton().textContent, '恢复显示');
  await oldButton().onclick();
  assert.equal(rows[2].visible, true);
  context.invoke = managedInvoke;
  const writing = byId('hideRoots').onclick();
  await Promise.resolve();
  assert.equal(byId('hideRoots').disabled, true);
  state.settingsScope = 'repo';
  const loading = context.loadNavigation(storageView);
  await Promise.resolve();
  assert.equal(byId('repoNavigationRow').hidden, true);
  release();
  await Promise.all([writing, loading]);
  assert.equal(rows[1].preferred_visible, false);
  const toggle = byId('repoNavigation');
  assert.equal(toggle.checked, false);
  toggle.checked = true;
  await toggle.onchange();
  assert.deepEqual(calls, [['a',false], ['b',false], ['b',true]]);
  // Save and rollback both failed. Re-read the persisted choice and actual PIN.
  const errors = [];
  context.notices.error = (...args) => errors.push(args);
  context.invoke = async command => {
    if (command === 'navigation_entries') return structuredClone(rows);
    rows[1].visible = false;
    throw new Error('save · rollback');
  };
  toggle.checked = false;
  await toggle.onchange();
  assert.equal(toggle.checked, true);
  assert.equal(toggle.disabled, false);
  assert.match(byId('repoNavigationDetail').textContent, /实际已隐藏/);
  assert.match(errors[0][1], /save · rollback/);
  assert.equal(rows[2].visible, true);
});

test('SFTP 服务仅向所选仓库提交公钥和共享目录，关闭后允许重新配置', async () => {
  const ui = desktop([share('A', [])]);
  const el = ui.byId;
  let request;
  ui.core.invoke = async (cmd, args) => {
    if (cmd === 'service_plugins') return [{id:'org.rustsync.sftp',api_version:1}];
    if (cmd === 'storage_options') return {kind:'files'};
    if (cmd === 'index_sizes') return [0,0];
    if (cmd === 'service_command') {
      request = args;
      const enabled = args.change.action === 'enable';
      return {enabled,running:enabled,writable:args.change.writable,bind:'127.0.0.1:2222',fingerprint:'SHA256:example',root:'team',client:'ssh-ed25519 example'};
    }
  };
  await ui.openRepoSettings(ui.state.activeRepoId);
  await el('sftpOpen').listeners.click();
  assert.equal(el('sftpRow').hidden,false);
  el('sftpClient').value = 'invalid';
  await el('sftpToggle').listeners.click();
  assert.equal(request.change.action,'status');
  el('sftpClient').value = 'ssh-ed25519 example';
  await el('sftpToggle').listeners.click();
  assert.equal(request.id,'A');
  assert.equal(request.plugin,'org.rustsync.sftp');
  assert.equal(request.change.root,'team');
  assert.equal(request.change.writable,false);
  assert.equal(el('sftpWritable').disabled,true);
  assert.equal(el('sftpClient').disabled,true);
  assert.match(el('sftpStatus').textContent,/rustsync@127.0.0.1/);
  await el('sftpToggle').listeners.click();
  assert.equal(request.change.action,'disable');
  assert.equal(el('sftpClient').disabled,false);
  assert.equal(el('sftpWritable').disabled,false);
  el('sftpWritable').checked = true;
  await el('sftpToggle').listeners.click();
  assert.equal(request.change.writable,true);
  assert.equal(el('sftpWritable').checked,true);
});

test('删除仓库需要明确确认，并绑定显示的仓库和路径', async () => {
  const ui = desktop([share('A', []),share('B', [])], 'Win32');
  const el = ui.byId;
  const repo = ui.state.repos[1];
  ui.askDeleteRepository(repo.id);
  assert.equal(el('removalPaths').textContent,repo.localPath);
  assert.match(el('removalWarning').textContent,/历史版本.*回收站/);
  el('removalCancel').onclick();
  await el('removalConfirm').onclick();
  assert.ok(!ui.calls.some(c => c.command === 'delete_repository'));
  ui.askDeleteRepository(repo.id);
  repo.directory = 'moved';
  await el('removalConfirm').onclick();
  assert.ok(!ui.calls.some(c => c.command === 'delete_repository'));
  el('deleteRepository').listeners.click();
  await el('removalConfirm').onclick();
  assert.deepEqual(ui.calls.filter(c=>c.command === 'delete_repository'),
    [{command:'delete_repository',id:'A',directory:'A',confirmed:true}]);
});

test('同步根注销列出路径，批量清理跳过活动、有效和无法核实的入口', async () => {
  const rows = [
    {id:'active',path:'D:/managed',visible:true},
    {id:'hidden',path:'D:/hidden',visible:false,unmanaged:true,removable:true,missing:false},
    {id:'busy',path:'D:/busy',visible:true,unmanaged:true,error:'正在使用'},
    {id:'unverified',path:'D:/uncertain',unmanaged:true,error:'身份不明',missing:true},
    ...['old1','old2'].map(id=>({id,path:'D:/'+id,unmanaged:true,removable:true,missing:true})),
  ];
  const ui = desktop([], 'Win32');
  const el = ui.byId;
  const calls = [], errors = [];
  const ctx = {state:{repos:[],settingsScope:'app'}, byId:el,document:ui.document,
    notices:{error:(...args)=>errors.push(args)},
    async invoke(command, args) {
      if (command === 'navigation_entries') return structuredClone(rows);
      assert.equal(command,'unregister_navigation');
      calls.push({...args});
      if (args.id==='old1') throw Error('目录状态已变化');
    }};
  runInNewContext(appSource.slice(appSource.indexOf('let navigationRequest'), appSource.indexOf('function openAppSettings()')),ctx);
  await ctx.loadNavigation();
  const other = el('otherRootList').children;
  assert.equal(other[1].children.length,1);
  assert.equal(other[2].children.length,1);
  other[0].children.at(-1).onclick();
  assert.equal(el('removalPaths').textContent,'D:/hidden');
  assert.match(el('removalWarning').textContent,/占位文件/);
  assert.equal(calls.length,0);
  await el('removalConfirm').onclick();
  assert.deepEqual(calls,[{id:'hidden',path:'D:/hidden',missing:false}]);
  el('cleanMissingRoots').onclick();
  assert.equal(el('removalPaths').textContent,'D:/old1\nD:/old2');
  await el('removalConfirm').onclick();
  assert.deepEqual(calls.map(c=>c.id),['hidden','old1','old2']);
  assert.match(errors[0][1],/old1.*目录状态已变化/);
});

test('安卓空目录可以从菜单确认删除，提交签名版本', async () => {
  const repo = share('A', []);
  repo.index.directories = ['empty'];
  repo.index.delete_revision = 'r1';
  const ui = desktop([repo]);
  ui.state.android = true;
  const item = ui.getActiveRepo().files[0];
  ui.openContextMenu(item.id, null, { preventDefault(){}, stopPropagation(){} });
  assert.match(ui.byId('contextMenu').innerHTML,/在所有设备中删除/);
  ui.openDelete(item.id);
  assert.match(ui.byId('deleteTarget').textContent,/1 个文件夹/);
  await ui.byId('deleteForm').listeners.submit({preventDefault(){}});
  const request = ui.calls.find(c => c.command === 'delete_everywhere');
  assert.equal(request.revision, 'r1');
  assert.deepEqual([...request.paths], ['empty']);
  assert.deepEqual({...request.expected}, {});
});

test('安卓和桌面混合多选按仓库只提交一次，去除重叠目录并冻结确认范围', async () => {
  for (const android of [false,true]) {
    const repo = share('A', [{path:'a/sub/v',content_hash:'v1'}, {path:'x',content_hash:'v2',local:true}]);
    repo.index.directories = ['a','a/sub','a/empty'];
    repo.index.delete_revision = 'r1';
    const ui = desktop([repo]);
    ui.state.android = android;
    for (const row of ui.collectAllFiles(ui.getActiveRepo().files)) ui.state.selectedIds.add(row.id);
    ui.openDelete();
    assert.match(ui.byId('deleteTarget').textContent,/3 个文件夹.*2 个文件/);
    assert.equal(ui.calls.length, 0);
    repo.index.delete_revision = 'changed';
    await ui.byId('deleteForm').listeners.submit({preventDefault(){}});
    const calls = ui.calls.filter(c => c.command === 'delete_everywhere');
    assert.equal(calls.length, 1);
    assert.deepEqual([...calls[0].paths].sort(), ['a','x']);
    assert.equal(calls[0].revision, 'r1');
    assert.deepEqual({...calls[0].expected}, {'a/sub/v':'v1',x:'v2'});
  }
});

test('全量模式隐藏仓库、行、菜单、多选和自动释放操作，也拦截操作调用', async () => {
  const repo = share('A', [{path:'x',content_hash:'v1',local:true}]);
  repo.sync_mode = 'full';
  const ui = desktop([repo]);
  const item = ui.getActiveRepo().files[0];
  ui.openContextMenu(item.id, null, { preventDefault(){}, stopPropagation(){} });
  ui.toggleSelection(item.id);
  assert.doesNotMatch(ui.byId('contextMenu').innerHTML,/节省本机空间/);
  assert.doesNotMatch(ui.byId('fileTableBody').innerHTML,/freeLocalSpace/);
  assert.doesNotMatch(ui.byId('repoListContainer').innerHTML,/节省本机空间/);
  assert.equal(ui.byId('batchFree').hidden, true);
  await ui.freeLocalSpace(item.id);
  assert.ok(!ui.calls.some(c => c.command === 'set_availability'));
  await ui.openRepoSettings(ui.state.activeRepoId);
  assert.equal(ui.byId('autoReleaseRow').hidden, true);
});
for (const platform of ['Android','Win32','Linux']) test(platform + ' 失效登记只在确认后解除，不自动创建或删除文件', async () => {
  const ui = desktop([], platform, platform === 'Linux');
  ui.state.android = platform === 'Android';
  const el = ui.byId;
  const dir = platform === 'Linux' ? '/srv/sync/test' :
    platform === 'Win32' ? 'D:/Documents/test' : '/storage/emulated/0/Documents/test';
  const calls = [];
  const invoke = ui.core.invoke;
  ui.core.invoke = async (cmd,args) => {
    if (cmd === 'start_share') { calls.push(cmd); throw Error('同步目录不能重叠，请选择其他目录。冲突目录为「' + dir + '」。'); }
    if (cmd === 'stale_folders') return [['old',dir]];
    if (cmd === 'forget_stale') {calls.push(args); return;}
    return invoke(cmd,args);
  };
  el('newRepoPathInput').value = platform === 'Linux' ? 'test' : dir;
  const submit = () => el('share-setup-form').listeners.submit({preventDefault(){}});
  await submit();
  assert.equal(el('removalPaths').textContent,dir);
  el('removalCancel').onclick();
  assert.deepEqual(calls,['start_share']);
  await submit();
  await el('removalConfirm').onclick();
  assert.equal(JSON.stringify(calls),JSON.stringify(['start_share','start_share',{id:'old',directory:dir,confirmed:true}]));
});

test('Web 双击仅在线文件，服务器取得正文后才触发浏览器下载', async () => {
  for (const available of [true, false]) {
    const entry = {path:'相册/照片.jpg', size:8, holders:['nas']};
    const ui = desktop([share('A', [entry], {nas:'NAS'})]);
    ui.state.server = true;
    ui.updateSharedConnections([{share:'A', first:'local', second:'nas'}]);
    const invoke = ui.core.invoke;
    ui.core.invoke = async (cmd, args) => {
      if (cmd === 'download_file') entry.local = available;
      return invoke(cmd, args);
    };
    const repo = ui.state.repos[0];
    await ui.handleRowDblClick(repo.files[0].children[0].id, repo.id, {stopPropagation() {}});
    const commands = ui.calls.filter(c => c.path === entry.path && ['download_file','open_file'].includes(c.command));
    assert.deepEqual(commands.map(c => c.command), available ? ['download_file','open_file'] : ['download_file']);
  }
});

test('Web 图片画廊定位双击原图，限同目录翻页，关闭后释放资源', async () => {
  const ui = desktop([share('A', ['a/2.jpg','a/10.jpg','b/3.jpg','a/readme.txt'].map(path =>
    ({path,local:true,size:4})))], '', true);
  const bundled = JSON.parse(readFileSync(new URL('../src/bundled-views.json',import.meta.url),'utf8'));
  const requests = [];
  ui.core.invoke = async (cmd,args) => {
    if (cmd === 'plugin_manager') return {services:[],bundled,warnings:[],
      registry:{installed:{},disabled:[],enabled_builtins:['local.photo-shelf']}};
    requests.push([cmd,args.path]);
    return new Blob(['test']);
  };
  const repo = ui.getActiveRepo();
  const image = ui.collectAllFiles(repo.files).find(f=>f.path==='a/10.jpg');
  await ui.handleRowDblClick(image.id,repo.id,{stopPropagation(){}});
  const dialog=ui.byId('pluginDialog');
  assert.equal(dialog.open,true);
  assert.equal(ui.byId('pluginTitle').textContent,'10.jpg');
  const [bar,stage]=ui.byId('pluginBody').children;
  assert.equal(bar.children[1].textContent,'2 / 2');
  assert.equal(bar.children[2].disabled,true);
  const first=stage.children[0];
  first.onload();
  bar.children[3].listeners.click();
  assert.equal(stage.dataset.actual,'true');
  await bar.children[0].listeners.click();
  assert.deepEqual(requests,[['image_blob','a/10.jpg'],['image_blob','a/2.jpg']]);
  assert.equal(stage.dataset.actual,'false');
  await assert.rejects(fetch(first.src));
  const last=stage.children[0].src;
  dialog.listeners.close();
  await assert.rejects(fetch(last));
});

test('Web 仓库停用画廊时保留原文件下载并提示', async () => {
  const ui=desktop([share('A',[{path:'2.jpg',local:true,size:4}])],'',true);
  const bundled=JSON.parse(readFileSync(new URL('../src/bundled-views.json',import.meta.url),'utf8'));
  const invoke=ui.core.invoke;
  ui.core.invoke=async (cmd,args)=>cmd==='plugin_manager'?{services:[],bundled,warnings:[],
    registry:{installed:{},disabled:[],enabled_builtins:['local.photo-shelf'],
      overrides:{A:{'local.photo-shelf':{enabled:false}}}}}:invoke(cmd,args);
  const repo=ui.getActiveRepo();
  await ui.handleRowDblClick(repo.files[0].id,repo.id,{stopPropagation(){}});
  assert.equal(ui.calls.at(-1).command,'open_file');
  assert.match(ui.messages.at(-1),/浏览器下载.*2.jpg/);
});
test('Windows login setting can be retried after failure', async () => {
  const elements = {
    loginStart: {disabled:false, checked:false, onchange:null},
    loginHint: {textContent:''},
  };
  let attempts = 0;
  const context = {
    byId: id => elements[id],
    async invoke(command, args) {
      assert.equal(command, 'login_start');
      attempts++;
      if (attempts === 1) throw new Error('unable to write Windows Run entry');
      assert.equal(args.enabled, true);
      return true;
    },
  };
  const start = appSource.indexOf('async function loginSetting');
  const end = appSource.indexOf('async function loadNavigation');
  runInNewContext('let loginRequest = 0;\n' + appSource.slice(start, end), context);

  await context.loginSetting(true);
  assert.equal(elements.loginStart.checked, false);
  assert.equal(elements.loginStart.disabled, false);
  assert.equal(typeof elements.loginStart.onchange, 'function');
  assert.match(elements.loginHint.textContent, /unable to write/);

  elements.loginStart.checked = true;
  await context.loginSetting(true);
  assert.equal(elements.loginStart.checked, true);
  assert.equal(elements.loginStart.disabled, false);
  assert.doesNotMatch(elements.loginHint.textContent, /unable to write/);
});


test('空状态进入推荐创建流程，先提示删除范围，再分享新文件夹', async () => {
  const folders = [], ui = desktop(folders,'Win32'), el = ui.byId;
  assert.equal(ui.state.home, true);
  assert.equal(el('syncWelcome').hidden, false);
  assert.match(html, /id="syncWelcome"[\s\S]*?同步我的文件夹[\s\S]*?打开已有的同步文件夹/);
  assert.doesNotMatch(html, /id="pluginNav"/);
  const invoke = ui.core.invoke;
  ui.core.invoke = async (command,args) => {
    if (command === 'start_share') {
      assert.deepEqual({...args},{directory:'demo', mode:'full', storage:'files'});
      folders.push({...share('0123456789abcdef',[]),directory:'demo',sync_mode:'full'});
      return folders[0].id;
    }
    return invoke(command,args);
  };
  el('createMode').value = 'full';
  ui.openAddRepoModal();
  assert.equal(el('createStorageRow').open,false);
  assert.match(el('createWarning').textContent,/删除.*同步到其他设备/);
  el('createMode').value='selective';
  el('createMode').listeners.change();
  assert.match(el('createWarning').textContent,/只影响本机.*在所有设备中删除/);
  el('createMode').value='full';
  el('createMode').listeners.change();
  el('newRepoPathInput').value='demo';
  await el('share-setup-form').listeners.submit({preventDefault(){}});
  assert.equal(el('syncWelcome').hidden,true);
  assert.equal(el('share-options').open,true);
  assert.match(el('shareIdentity').textContent,/012345 · abcdef/);
  assert.equal(el('permanentOptions').open,false);
  assert.match(el('syncFolders').innerHTML,/等待另一台设备加入/);
  assert.ok(!ui.calls.some(c => c.command === 'get_share_code'));
});

test('共享码必须先核对，换码后拒绝迟到响应，提交使用用户确认的方式', async () => {
  const ui = desktop([], 'Win32'), el = ui.byId;
  const invoke = ui.core.invoke;
  let finish;
  ui.core.invoke = async (cmd,args) => {
    if (cmd !== 'invitation_preview') return invoke(cmd,args);
    if (args.pairing === 'RS4-invalid') throw Error('签名无效');
    if (args.pairing === 'RS4-slow') return new Promise(resolve => {finish = resolve;});
    return ['abcdef1234567890','selective'];
  };
  ui.openReceiveDialog();
  const input = el('ipAddressInput');
  const paste = value => { input.value=value;return input.listeners.input(); };
  const slow = paste('RS4-slow');
  await paste('RS4-invalid');
  finish(['old','full']);
  await slow;
  assert.equal(el('receiveOptions').hidden,true);
  assert.match(el('invitationInfo').textContent,/签名无效/);
  assert.equal(el('connectSubmit').disabled,true);
  await ui.submitIpConnect();
  assert.ok(!ui.calls.some(c=>c.command === 'join_share'));
  await paste('RS4-demo');
  assert.equal(el('receiveOptions').hidden,false);
  assert.match(el('invitationInfo').textContent,/abcdef · 567890.*按需下载/);
  assert.equal(el('receiveMode').value,'selective');
  assert.equal(el('receiveStorage').value,'files');
  el('receiveMode').value='full';
  el('receiveMode').listeners.change();
  assert.match(el('receiveWarning').textContent,/删除.*其他设备/);
  el('receivePath').value='target';
  await ui.submitIpConnect();
  assert.deepEqual(ui.calls.filter(c=>c.command==='join_share'),
    [{command:'join_share',pairing:'RS4-demo',mode:'full',directory:'target',storage:'files'}]);
});

test('首页按实际交换结果、下载策略和离线状态展示进度，只刷新时间不重建索引', async () => {
  const folder = {...share('demo',[{path:'photo.jpg',local:false,holders:['P']}],{P:'电脑<&>'}),sync_mode:'full'};
  const ui = desktop([folder], '', false, true), home = ui.byId('syncFolders');
  await ui.updateSharedConnections([{share:'demo',first:'local',second:'P'}]);
  await ui.loadFolders();
  assert.match(home.innerHTML,/1 个文件待下载/);
  assert.doesNotMatch(home.innerHTML,/本机同步完成/);
  folder.sync_mode = 'selective';
  await ui.loadFolders();
  assert.match(home.innerHTML,/等待同步/);
  const first = ui.state.repos[0].files;
  folder.last_run = {peers:{attempted:1,succeeded:1},last_exchange_ms:Date.now()};
  await ui.loadFolders();
  assert.equal(ui.state.repos[0].files,first);
  assert.match(home.innerHTML,/文件列表已同步.*本机已有 0 \/ 1.*最近同步文件列表/s);
  assert.doesNotMatch(home.innerHTML,/本机同步完成/);
  folder.index.files[0].pinned = true;
  await ui.loadFolders();
  assert.match(home.innerHTML,/待下载/);
  folder.index.files[0].local = true;
  folder.sync_mode='full';
  await ui.loadFolders();
  assert.match(home.innerHTML,/本机同步完成/);
  await ui.updateSharedConnections([]);
  assert.match(home.innerHTML,/等待设备上线.*电脑&lt;&amp;&gt;/s);
  folder.last_run.error = '读取 <demo> 失败';
  await ui.loadFolders();
  assert.match(home.innerHTML,/读取 &lt;demo&gt; 失败.*立即重试/s);
  assert.doesNotMatch(home.innerHTML,/本机同步完成/);
  folder.paused = true;
  await ui.loadFolders();
  assert.match(home.innerHTML,/恢复同步/);
  assert.doesNotMatch(home.innerHTML,/立即重试/);
});

test('传输只归属目标文件夹，失败读取不显示空状态或过期的已完成结论', async () => {
  const ui = desktop([share('A',[]),share('B',[])], '', false, true);
  const invoke=ui.core.invoke;
  ui.core.invoke=async (cmd,args)=>{
    if (cmd==='transfer_status') return {active:[{id:1,folder_id:'B',upload:true,peer:'P',path:'a<&>.txt',processed:4,size:8}]};
    if (cmd==='list_folders') throw Error('存储不可用');
    return invoke(cmd,args);
  };
  await ui.sampleTransfers();
  const rows=ui.byId('syncFolders').innerHTML.split('</article>');
  assert.doesNotMatch(rows[0],/正在传输/);
  assert.match(rows[1],/正在传输 · 50%.*a&lt;&amp;&gt;.txt.*传输详情/s);
  await ui.retryStatus();
  assert.equal(ui.byId('syncProblem').hidden,false);
  assert.match(ui.byId('syncProblemText').textContent,/存储不可用/);
  assert.equal(ui.byId('syncWelcome').hidden,true);
  assert.equal(ui.byId('syncDashboard').hidden,true);
  ui.core.invoke=invoke;
  await ui.retryStatus();
  assert.equal(ui.byId('syncProblem').hidden,true);
  assert.equal(ui.byId('syncDashboard').hidden,false);
});

test('可恢复的接收目录错误保留等待任务，失效共享码给出移除入口', async () => {
  const folder={id:'A',directory:'test',pending:true,index:null,join_error:'无法访问接收目录'};
  const ui=desktop([folder], '', false, true),home=ui.byId('syncFolders');
  assert.match(home.innerHTML,/接收目录.*自动重试.*软件设置/s);
  assert.doesNotMatch(home.innerHTML,/新共享码/);
  folder.join_error='请移除此项后使用新共享码添加。';
  folder.rejected=true;
  await ui.loadFolders();
  assert.match(home.innerHTML,/新共享码.*保留本机文件.*移除等待项/s);
});

test('切换全量和停止本机同步必须明确确认并绑定原目录', async () => {
  const folders=[{...share('A',[]),sync_mode:'selective'}], ui=desktop(folders),el=ui.byId;
  const mode=el('repoSyncMode');
  mode.value='full';
  await mode.listeners.change({target:mode});
  assert.equal(mode.value,'selective');
  assert.match(el('removalWarning').textContent,/删除文件会同步到其他设备/);
  el('removalCancel').onclick();
  assert.ok(!ui.calls.some(c=>c.command==='set_sync_mode'));
  mode.value='full';
  await mode.listeners.change({target:mode});
  await el('removalConfirm').onclick();
  assert.deepEqual(ui.calls.find(c=>c.command==='set_sync_mode'),{command:'set_sync_mode',id:'A',mode:'full'});
  el('stopActivePeer').listeners.click();
  assert.match(el('removalWarning').textContent,/保留本机文件和历史.*其他设备不受影响/);
  el('removalCancel').onclick();
  assert.ok(!ui.calls.some(c=>c.command==='stop_share'));
  el('stopActivePeer').listeners.click();
  folders[0].directory='another';
  await ui.loadFolders();
  await el('removalConfirm').onclick();
  assert.ok(!ui.calls.some(c=>c.command==='stop_share'));
});
