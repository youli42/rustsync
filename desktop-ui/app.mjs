import { createNotices } from './notices.mjs';
import { createToasts } from './toast.mjs';
import { indexTree, parseAttribute } from './prototype-bridge.mjs';

const byId = (id) => document.getElementById(id);
const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);
const toasts = createToasts(byId('toastContainer'));
const notices = createNotices(byId('notice'), toasts);
// 原型脚本是经典脚本，通过 window 复用同一套 toast。
window.toasts = toasts;
const setup = byId('share-setup');
const ids = new Map();
const previews = new Map();
const pendingPreviews = new Map();
const identify = (repo, path) => {
  const key = `${repo}/${path}`;
  if (!ids.has(key)) ids.set(key, `entry-${ids.size + 1}`);
  return ids.get(key);
};

let snapshot, publication, publicationName, shareDraft, settingsBackend;
let connecting = false;
let starting = false;
let previewEpoch = 0;
let directPeers = new Set();

function repository(id, name, records, { path = '', peers = [] } = {}) {
  const previous = state.repos.find((repo) => repo.id === id);
  const expanded = new Set();
  const rememberExpansion = (items) => {
    for (const item of items) {
      if (item.expanded) expanded.add(item.id);
      if (item.children) rememberExpansion(item.children);
    }
  };
  rememberExpansion(previous?.files ?? []);
  return {
    id, name, backend: 'local', blockStorage: false, localPath: path, encrypted: true,
    repoPassword: '', expandedInSidebar: previous?.expandedInSidebar ?? true,
    devices: [
      { name: '本机', online: true },
      ...peers.map(({ peerId, name }) => ({ peerId, name, online: directPeers.has(peerId) ? true : null })),
    ],
    files: indexTree(records, id, identify, expanded, id === 'local'),
  };
}

function updateRepositories(preferred) {
  state.repos = [
    ...(snapshot ? [repository('incoming', '接收的同步文件夹', snapshot.files, {
      peers: [{ peerId: snapshot.peer.split('@', 1)[0], name: '发布端' }],
    })] : []),
    ...(publication ? [repository('local', publicationName || publication.directory.split(/[\\/]/).filter(Boolean).at(-1), publication.entries, {
      path: publication.directory,
      peers: [...new Set(publication.allowed)].map((peerId) => ({ peerId, name: `接收端 ${peerId.slice(0, 8)}` })),
    })] : []),
  ];
  if (preferred || !state.repos.some((repo) => repo.id === state.activeRepoId)) {
    selectRepo(preferred ?? state.repos[0]?.id ?? null);
  }
  if (!findItemAcrossRepos(state.inspectedId)) state.inspectedId = null;
  for (const id of state.selectedIds) if (!findItemAcrossRepos(id)) state.selectedIds.delete(id);
  renderSidebar();
  renderFilterControls();
  renderFileTable();
  renderInspector();
  updateFloatingBar();
}

function updateDirectPeers(active) {
  directPeers = new Set(active);
  let changed = false;
  for (const repo of state.repos) {
    for (const device of repo.devices) {
      if (!device.peerId) continue;
      const online = directPeers.has(device.peerId) ? true : null;
      if (device.online === online) continue;
      device.online = online;
      changed = true;
    }
  }
  if (!changed) return;
  renderSidebar();
  renderFileTable();
  renderInspector();
}

function revokePreviews() {
  previewEpoch += 1;
  for (const url of previews.values()) if (url) URL.revokeObjectURL(url);
  previews.clear();
  pendingPreviews.clear();
}

const drawInspector = window.renderInspector;
window.renderInspector = function renderInspector() {
  const item = findItemAcrossRepos(state.inspectedId)?.item;
  if (item?.hasPreview) item.previewImage = previews.get(item.id);
  drawInspector();
  if (!item?.hasPreview || previews.has(item.id) || pendingPreviews.has(item.id)) return;
  const epoch = previewEpoch;
  pendingPreviews.set(item.id, epoch);
  void invoke('preview_file', { path: item.path }).then((bytes) => {
    if (epoch !== previewEpoch) return;
    previews.set(item.id, URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: 'image/jpeg' })));
  }).catch(() => {
    if (epoch === previewEpoch) previews.set(item.id, null);
  }).finally(() => {
    if (pendingPreviews.get(item.id) === epoch) pendingPreviews.delete(item.id);
    if (epoch === previewEpoch && state.inspectedId === item.id) window.renderInspector();
  });
};

function redraw() {
  renderFileTable();
  renderInspector();
  renderTransferBar();
}

async function startDownload(id, event) {
  event?.stopPropagation();
  const found = findItemAcrossRepos(id);
  if (!found || found.item.type !== 'file' || state.activeDownloads[id]) return;
  if (found.repo.id !== 'incoming' || found.item.availability === 'local') return openLocalFile(id);
  const item = found.item;
  state.activeDownloads[id] = { size: item.size, progress: 0, sources: [] };
  redraw();
  try {
    await invoke('get_file', { path: item.path });
    state.totalSyncedBytes += item.size;
    snapshot = await invoke('list_files');
    updateRepositories();
    toasts.success(`已下载 ${item.name}`);
  } catch (error) {
    notices.error('下载失败', error, { blocking: true });
  } finally {
    delete state.activeDownloads[id];
    redraw();
  }
}

async function freeLocalSpace(id, event) {
  event?.stopPropagation();
  const found = findItemAcrossRepos(id);
  if (!found || found.item.type !== 'file') return;
  if (found.repo.id !== 'incoming') return notices.pending('释放此文件的本地空间');
  if (found.item.availability !== 'local') return;
  try {
    const freed = await invoke('release_file', { path: found.item.path });
    snapshot = await invoke('list_files');
    updateRepositories();
    toasts.success(`已释放 ${formatBytes(freed)}`);
  } catch (error) {
    notices.error('释放空间失败', error, { blocking: true });
  }
}

function openLocalFile() {
  notices.pending('打开本地文件');
}

function setAlwaysOffline(id) {
  notices.pending('始终可用');
  if (id === state.inspectedId) renderInspector();
}

function renderTransferBar() {
  const count = Object.keys(state.activeDownloads).length + Number(connecting);
  byId('transferStatusIndicator').textContent = count ? `${count} 项同步中` : '传输空闲';
  byId('totalDownloadSpeed').textContent = count ? '—' : '0 B/s';
  byId('totalSyncedVolume').textContent = formatBytes(state.totalSyncedBytes);
  if (!state.transferDrawerOpen) return;
  const drawer = byId('transferDrawerContent');
  drawer.className = 'h-full flex items-center justify-center text-xs text-slate-400';
  drawer.textContent = state.transferTab === 'overview'
    ? (count ? '正在传输' : '当前无活动传输')
    : (count ? '正在从发布端同步' : '当前无活跃传输节点');
}

async function submitIpConnect() {
  if (connecting) return;
  const address = byId('ipAddressInput').value.trim();
  if (!address) {
    return notices.error('需要设备配对地址', '请输入设备 ID@IP:端口，或已配对设备的 IP:端口。');
  }
  const pairing = address.includes('@') ? address : snapshot?.peer.split('@')[1] === address ? snapshot.peer : null;
  if (!pairing) return notices.error('需要设备配对地址', '请输入设备 ID@IP:端口，或已配对设备的 IP:端口。');
  connecting = true;
  renderTransferBar();
  try {
    await invoke('sync_index', { pairing });
    revokePreviews();
    snapshot = await invoke('list_files');
    closeIpConnectModal();
    updateRepositories('incoming');
    toasts.success('已同步文件索引');
  } catch (error) {
    notices.error('建立连接失败', error, { blocking: true });
  } finally {
    connecting = false;
    renderTransferBar();
  }
}

function submitAddRepo() {
  const draft = state.newRepoDraft;
  if (draft.backend !== 'local') return notices.pending(draft.backend === 'smb' ? '添加 SMB 同步文件夹' : '添加 WebDAV 同步文件夹');
  if (draft.blockStorage) return notices.pending('添加去重同步文件夹');
  if (publication) return notices.pending('同时同步多个本地文件夹');
  const directory = byId('newRepoPathInput').value.trim();
  if (!directory) return notices.error('请选择本地文件夹', '请输入本地文件夹的完整路径。');
  shareDraft = { directory, name: byId('newRepoNameInput').value.trim() };
  setup.showModal();
  toasts.attachToModal(setup);
}

function updateNetworkSettings() {
  const row = byId('activePeerControls');
  row.classList.toggle('hidden', !publication);
  byId('activePeerAddress').value = publication?.pairing ?? '';
}

byId('share-back').addEventListener('click', () => setup.close());
setup.addEventListener('cancel', (event) => { if (starting) event.preventDefault(); });
byId('share-setup-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (starting || !shareDraft) return;
  starting = true;
  byId('share-start').disabled = true;
  byId('share-back').disabled = true;
  try {
    publication = await invoke('start_share', {
      directory: shareDraft.directory, bind: byId('share-listen').value.trim(),
      allowed: byId('share-allowed').value.split(/[\s,，]+/).filter(Boolean),
    });
    publicationName = shareDraft.name;
    setup.close();
    closeAddRepoModal();
    if (state.settingsOpen) toggleSettingsView();
    updateRepositories('local');
    updateNetworkSettings();
    notices.dialog({
      heading: '同步文件夹已添加',
      message: `配对地址：${publication.pairing}`,
      tone: 'success',
      copy: publication.pairing,
    });
  } catch (error) {
    notices.error('创建同步文件夹失败', error, { blocking: true });
  } finally {
    starting = false;
    byId('share-start').disabled = false;
    byId('share-back').disabled = false;
  }
});

byId('stopActivePeer').addEventListener('click', async () => {
  try {
    await invoke('stop_share');
    publication = null;
    updateRepositories();
    updateNetworkSettings();
    toasts.success('已停止此同步文件夹');
  } catch (error) {
    notices.error('停止同步失败', error, { blocking: true });
  }
});

const drawSettings = window.loadRepoSettingsForm;
window.loadRepoSettingsForm = function loadRepoSettingsForm(id) {
  drawSettings(id);
  settingsBackend = getActiveRepo().backend;
  updateNetworkSettings();
  void invoke('index_sizes').then(([metadata, thumbnails]) => {
    state.indexStats.metaMb = metadata / 1048576;
    state.indexStats.thumbMb = thumbnails / 1048576;
    renderLocalIndexUI();
  }).catch(() => {});
};

const drawBackend = window.selectBackendType;
window.selectBackendType = function selectBackendType(backend) {
  const repo = getActiveRepo();
  const current = { backend: repo.backend, localPath: repo.localPath };
  drawBackend(backend);
  settingsBackend = backend;
  Object.assign(repo, current);
};

const showOptions = (toggle, feature) => (enabled) => {
  toggle(enabled);
  if (enabled) notices.pending(feature);
};

const actions = {
  startDownload, freeLocalSpace, submitIpConnect, submitAddRepo, renderTransferBar, openLocalFile, setAlwaysOffline,
  cancelDownload: (_id, event) => { event?.stopPropagation(); notices.pending('停止下载'); },
  saveBackendPath: () => notices.pending({ local: '更换同步目录', smb: '保存 SMB 仓库', webdav: '保存 WebDAV 仓库' }[settingsBackend]),
  confirmStorageFormatChange: () => {
    if (state.pendingStorageFormat === null) return;
    closeStorageFormatModal();
    notices.pending('切换存储形态并重建索引');
  },
  selectPerfPreset: (preset) => { updatePerfSegmentedUI(preset); if (preset === 'largefile') notices.pending('大文件优化预设'); },
  toggleAutoEvict: showOptions(window.toggleAutoEvict, '自动释放闲置文件'),
  toggleCfapiSubPanel: showOptions(window.toggleCfapiSubPanel, 'Windows 资源管理器云同步集成'),
  toggleExtMeta: showOptions(window.toggleExtMeta, '扩展元数据与全文摘要索引'),
  toggleOfflineThumb: showOptions(window.toggleOfflineThumb, '离线预览缓存设置'),
  toggleRelay: () => notices.pending('本机充当中继与索引节点'),
  cleanThumbCache: () => notices.pending('清理缩略图'),
  compactLocalIndex: () => notices.pending('整理索引碎片'),
  saveRepoPassword: () => notices.pending('仓库访问密码'),
  clearRepoPassword: () => notices.pending('清除仓库访问密码'),
  batchPinSelected: () => notices.pending('批量设为始终可用'),
};
Object.assign(window, actions);

const layoutActions = new Set(`batchDownloadSelected batchFreeSelected clearSearch clearSelection closeAddRepoModal
  closeContextMenu closeFilterPopover closeIpConnectModal closeStorageFormatModal handleRowClick handleRowDblClick
  handleSearchInput handleSettingsScroll openAddRepoModal openContextMenu openIpConnectModal requestStorageFormatChange
  resetAllFilters scrollToSettingsSection selectBackendType selectEvictDays selectNewRepoBackend selectNewRepoFormat
  selectRepo setDeviceFilter setReplicaOp setReplicaValue setSortBy setSortOrder setStatusFilter setTransferTab
  toggleAlwaysOffline toggleFilterPopover toggleFolderExpand toggleLeftSidebar toggleRepoDevices toggleRightSidebar
  toggleSettingsView toggleTheme toggleTransferDrawer toggleUnavailableFilter`.split(/\s+/));

function dispatch(event) {
  const attribute = `data-on-${event.type}`;
  const elements = event.composedPath().filter((node) => node instanceof Element && node.hasAttribute(attribute));
  for (const element of elements) {
    for (const { name, args } of parseAttribute(element.getAttribute(attribute), event, element)) {
      if (name === 'event.stopPropagation') event.stopPropagation();
      else if (Object.hasOwn(actions, name)) actions[name](...args);
      else if (layoutActions.has(name)) window[name](...args);
    }
    if (event.cancelBubble) break;
  }
}

for (const type of ['click', 'dblclick', 'contextmenu', 'input', 'change', 'scroll']) {
  document.body.addEventListener(type, dispatch, type === 'scroll');
}

async function initialize() {
  initTheme();
  updateRepositories();
  renderTransferBar();
  try {
    const updates = new window.__TAURI__.core.Channel();
    updates.onmessage = updateDirectPeers;
    const [id, index, active] = await Promise.all([
      invoke('device_id'), invoke('list_files'), invoke('active_share'), invoke('watch_direct_peers', { updates }),
    ]);
    byId('localNodeId').textContent = id;
    snapshot = index;
    publication = active;
    updateRepositories();
    updateNetworkSettings();
  } catch (error) {
    notices.error('初始化失败', error, { blocking: true });
  }
}

void initialize();
