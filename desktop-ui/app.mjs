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
const shareBrowse = byId('share-browse');
const shareStart = byId('share-start');
const listenAddressInput = byId('configuredListenAddress');
const listenPortInput = byId('configuredListenPort');
const ids = new Map();
const previews = new Map();
const pendingPreviews = new Map();
const identify = (repo, path) => {
  const key = `${repo}/${path}`;
  if (!ids.has(key)) ids.set(key, `entry-${ids.size + 1}`);
  return ids.get(key);
};

let folders = [[], []];
let foldersSignature = '';
let refreshing = false;
let foldersRequest = 0;
let foldersApplied = 0;
let network = { bind: '', actual: null, hosts: [], name: '本机' };
let sharingRepo;
const syncing = new Set();
const repoIds = new Map();
let connecting = false;
let starting = false;
let previewEpoch = 0;
let directPeers = new Set();
let localDeviceId;
let sharedConnections = new Map();

function connectionState(shareId, peerId) {
  const neighbors = sharedConnections.get(shareId)?.get(peerId);
  const direct = shareId ? neighbors?.has(localDeviceId) === true : directPeers.has(peerId);
  return { direct, online: direct || Boolean(neighbors?.size) ? true : null };
}

function shareMembers(shareId, known, origin) {
  const ids = new Set([...known, ...(sharedConnections.get(shareId)?.keys() ?? [])]);
  ids.delete(localDeviceId);
  ids.delete(origin);
  return [...ids].map(peerId => ({ peerId, name: `成员 ${peerId.slice(0, 8)}` }));
}

function repository(backendId, directory, records, { peers = [], shareId, received = false, pairing, backupDeleted, publisherName } = {}) {
  if (!repoIds.has(backendId)) repoIds.set(backendId, 'repo-' + (repoIds.size + 1));
  const id = repoIds.get(backendId);
  const name = directory.replace(/^\\\\\?\\/, '').split(/[\\/]/).filter(Boolean).at(-1) ?? directory;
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
    id, backendId, name, pairing, received, backupDeleted,
    backend: 'local', blockStorage: false, localPath: directory.replace(/^\\\\\?\\/, ''), encrypted: true,
    repoPassword: '', shareId, expandedInSidebar: previous?.expandedInSidebar ?? true,
    devices: [
      { name: network.name, local: true, online: true },
      ...peers.map(({ peerId, name }) => ({ peerId, name, ...connectionState(shareId, peerId) })),
    ],
    files: indexTree(records, id, identify, expanded, !received, network.name, publisherName),
  };
}

function updateRepositories(preferred) {
  const [published, received] = folders;
  state.repos = [
    ...received.map(({ id, directory, index, backup_deleted }) => {
      const origin = index.peer.split('@', 1)[0];
      const publisherName = index.publisher_name || '发布端';
      return repository(id, directory, index.files, {
        received: true, backupDeleted: backup_deleted, pairing: index.peer, shareId: index.share_id,
        publisherName, peers: [
          { peerId: origin, name: publisherName },
          ...shareMembers(index.share_id, index.peers ?? [], origin),
        ],
      });
    }),
    ...published.map(share => repository(share.share_id, share.directory, share.entries, {
      shareId: share.share_id, pairing: share.pairing,
      peers: shareMembers(share.share_id, share.allowed),
    })),
  ];
  const preferredId = repoIds.get(preferred);
  if (preferredId || !state.repos.some((repo) => repo.id === state.activeRepoId)) {
    const nextRepoId = preferredId ?? state.repos[0]?.id ?? null;
    if (state.settingsScope === 'repo' && nextRepoId !== state.activeRepoId) closeSettings();
    selectRepo(nextRepoId);
  }
  if (state.settingsScope === 'repo') renderRepoSettings();
  if (!findItemAcrossRepos(state.inspectedId)) state.inspectedId = null;
  for (const id of state.selectedIds) if (!findItemAcrossRepos(id)) state.selectedIds.delete(id);
  renderSidebar();
  renderFilterControls();
  renderFileTable();
  renderInspector();
  updateFloatingBar();
}

function updateSharedConnections(edges) {
  sharedConnections = new Map();
  for (const { share, first, second } of edges) {
    if (!sharedConnections.has(share)) sharedConnections.set(share, new Map());
    const members = sharedConnections.get(share);
    for (const [id, neighbor] of [[first, second], [second, first]]) {
      if (!members.has(id)) members.set(id, new Set());
      members.get(id).add(neighbor);
    }
  }
  updateRepositories();
}

function updateDirectPeers(active) {
  directPeers = new Set(active);
  let changed = false;
  for (const repo of state.repos) {
    for (const device of repo.devices) {
      if (!device.peerId) continue;
      const connection = connectionState(repo.shareId, device.peerId);
      if (device.online === connection.online && device.direct === connection.direct) continue;
      Object.assign(device, connection);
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
  const found = findItemAcrossRepos(state.inspectedId);
  const item = found?.item;
  if (item?.hasPreview) item.previewImage = previews.get(item.id);
  drawInspector();
  if (!item?.hasPreview || previews.has(item.id) || pendingPreviews.has(item.id)) return;
  const epoch = previewEpoch;
  pendingPreviews.set(item.id, epoch);
  void invoke('preview_file', { id: found.repo.backendId, path: item.path }).then((bytes) => {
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
  if (found.item.availability === 'local') return openLocalFile(id);
  const { repo, item } = found;
  state.activeDownloads[id] = { size: item.size, progress: 0, sources: [] };
  redraw();
  try {
    state.totalSyncedBytes += await invoke('download_file', { id: repo.backendId, path: item.path });
    await loadFolders();
    toasts.success('已下载 ' + item.name);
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
  if (!found.repo.received) return showPending('释放此文件的本地空间');
  try {
    const freed = await invoke('release_file', { id: found.repo.backendId, path: found.item.path });
    await loadFolders();
    toasts.success('已释放 ' + formatBytes(freed));
  } catch (error) {
    notices.error('释放空间失败', error, { blocking: true });
  }
}

async function openLocalFile(id) {
  const found = findItemAcrossRepos(id);
  if (!found || found.item.type !== 'file') return;
  if (found.item.availability !== 'local') {
    await startDownload(id);
    if (findItemAcrossRepos(id)?.item.availability !== 'local') return;
  }
  try {
    await invoke('open_file', { id: found.repo.backendId, path: found.item.path });
  } catch (error) {
    notices.error('打开文件失败', error, { blocking: true });
  }
}

function setAlwaysOffline(id) {
  notices.pending('始终可用');
  if (id === state.inspectedId) renderInspector();
}

function renderTransferBar() {
  const count = syncing.size + Number(connecting) + Object.keys(state.activeDownloads).length;
  byId('transferStatusIndicator').textContent = count ? `${count} 项同步中` : '传输空闲';
  byId('totalDownloadSpeed').textContent = count ? '—' : '0 B/s';
  byId('totalSyncedVolume').textContent = formatBytes(state.totalSyncedBytes);
  if (!state.transferDrawerOpen) return;
  const drawer = byId('transferDrawerContent');
  drawer.className = 'h-full flex items-center justify-center text-xs text-slate-400';
  drawer.textContent = state.transferTab === 'overview'
    ? (count ? '正在传输' : '当前无活动传输')
    : (count ? '正在与共享节点同步' : '当前无活跃传输节点');
}

async function loadFolders(preferred) {
  const request = ++foldersRequest;
  const result = await invoke('list_folders');
  if (request < foldersApplied) return;
  foldersApplied = request;
  const signature = JSON.stringify(result);
  if (signature === foldersSignature && !preferred) return;
  if (JSON.stringify(result[1].map(folder => folder.index.files)) !==
      JSON.stringify(folders[1].map(folder => folder.index.files))) revokePreviews();
  folders = result;
  foldersSignature = signature;
  updateRepositories(preferred);
}

async function submitIpConnect() {
  if (connecting) return;
  const pairing = byId('ipAddressInput').value.trim();
  if (!pairing) return notices.error('需要共享码或配对 ID', '请填写共享码或配对地址。');
  const target = byId('receivePath');
  if (!target.value.trim()) {
    await browsePath(target, byId('receiveBrowse'), byId('connectSubmit'), true);
    if (!target.value.trim()) return;
  }
  connecting = true;
  byId('connectSubmit').disabled = true;
  byId('receiveBrowse').disabled = true;
  renderTransferBar();
  try {
    const partial = await invoke('join_share', { pairing, directory: target.value.trim() });
    closeIpConnectModal();
    await loadFolders();
    if (partial) notices.error('已添加文件夹，部分文件待同步', partial, { blocking: true });
    else toasts.success('已连接并同步文件夹');
  } catch (error) {
    notices.error('建立连接失败', error, { blocking: true });
  } finally {
    connecting = false;
    byId('connectSubmit').disabled = false;
    byId('receiveBrowse').disabled = false;
    renderTransferBar();
  }
}

async function forceSync(id = state.activeRepoId) {
  closeRepoMenus();
  const repo = state.repos.find(item => item.id === id);
  if (!repo || syncing.has(id)) return false;
  syncing.add(id);
  renderTransferBar();
  try {
    const report = await invoke('sync_folder', { id: repo.backendId });
    await loadFolders();
    if (report) {
      state.totalSyncedBytes += report.downloaded_bytes;
      toasts.success('强制同步完成，共 ' + report.files + ' 个文件');
    } else {
      toasts.success('已重新扫描本地文件夹');
    }
    return true;
  } catch (error) {
    notices.error('强制同步失败', error, { blocking: true });
    return false;
  } finally {
    syncing.delete(id);
    renderTransferBar();
  }
}

function openAddRepoModal() {
  closeRepoMenus();
  byId('share-setup-form').reset();
  setup.showModal();
  toasts.attachToModal(setup);
}

function socketParts(socket) {
  const separator = socket.lastIndexOf(':');
  if (separator === -1) return { address: '', port: '' };
  return {
    address: socket.slice(0, separator).replace(/^\[|\]$/g, ''),
    port: socket.slice(separator + 1),
  };
}

function bindHost(value) {
  const address = value.trim().replace(/^\[(.*)\]$/, '$1');
  if (address.includes(':')) {
    const ip = address.replace(/%\d+$/, '');
    new URL(`http://[${ip}]/`);
    return `[${address}]`;
  } else if (/^(?:\d{1,3}\.){3}\d{1,3}$/.test(address)) {
    if (new URL(`http://${address}/`).hostname === address) return address;
  }
  throw new Error('请输入有效的 IPv4 或 IPv6 地址。');
}

function validateListenAddress() {
  try {
    const host = bindHost(listenAddressInput.value);
    listenAddressInput.setCustomValidity('');
    return host;
  } catch {
    listenAddressInput.setCustomValidity('请输入有效的 IPv4 或 IPv6 监听地址。');
    return null;
  }
}

listenAddressInput.addEventListener('input', validateListenAddress);
byId('listenSettingsForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  const host = validateListenAddress();
  if (!host) return listenAddressInput.reportValidity();
  const save = event.submitter;
  save.disabled = true;
  try {
    await invoke('configure_listener', { bind: host + ':' + listenPortInput.valueAsNumber });
    toasts.success('监听配置已立即生效');
  } catch (error) {
    notices.error('启动监听失败', error);
  } finally {
    await loadNetwork().catch(error => notices.error('读取监听状态失败', error));
    save.disabled = false;
  }
});

async function loadNetwork() {
  network = await invoke('network_settings');
  const { address, port } = socketParts(network.actual ?? '');
  byId('listenStatus').textContent = network.actual ? '监听中' : '未监听';
  byId('listenAddress').textContent = address || '—';
  byId('listenPort').textContent = port || '—';
}

function openAppSettings() {
  const { address, port } = socketParts(network.bind);
  listenAddressInput.value = address;
  listenAddressInput.setCustomValidity('');
  listenPortInput.value = port;
  byId('predefinedHostsInput').value = network.hosts.join('\n');
  byId('deviceNameInput').value = network.name;
  showSettings('app');
}

byId('deviceSettingsForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  const save = event.submitter;
  save.disabled = true;
  try {
    const hosts = [...new Set(byId('predefinedHostsInput').value.split(/\r?\n/).map(line => line.trim()).filter(Boolean))];
    await invoke('save_device', { name: byId('deviceNameInput').value, hosts });
    await loadNetwork();
    byId('predefinedHostsInput').value = network.hosts.join('\n');
    byId('deviceNameInput').value = network.name;
    updateRepositories();
    toasts.success('已保存设备设置');
  } catch (error) {
    notices.error('保存设备设置失败', error);
  } finally {
    save.disabled = false;
  }
});

function openRepoSettings(repoId) {
  const repo = state.repos.find(item => item.id === repoId);
  if (!repo) return;
  closeRepoMenus();
  selectRepo(repoId);
  renderRepoSettings();
  showSettings('repo');
  for (const id of ['indexTotalSizeLabel', 'indexMetaSizeText', 'indexThumbSizeText']) byId(id).textContent = '—';
  void invoke('index_sizes', { id: repo.backendId }).then(([metadata, thumbnails]) => {
    if (state.activeRepoId !== repoId) return;
    byId('indexTotalSizeLabel').textContent = formatBytes(metadata + thumbnails);
    byId('indexMetaSizeText').textContent = formatBytes(metadata);
    byId('indexThumbSizeText').textContent = formatBytes(thumbnails);
  }).catch(error => notices.error('读取本地索引大小失败', error));
}

function renderRepoSettings() {
  const repo = getActiveRepo();
  if (!repo.id) return;
  byId('settingsRepoName').textContent = repo.name;
  byId('settingsRepoPath').textContent = repo.localPath;
  document.querySelectorAll('[data-local-repo]').forEach(row => { row.hidden = repo.received; });
  document.querySelectorAll('[data-received-repo]').forEach(row => { row.hidden = !repo.received; });
  byId('repoNodeId').textContent = localDeviceId ?? '—';
  byId('settingsPeerLabel').textContent = repo.received ? '发布端配对地址' : '文件夹配对地址';
  byId('settingsPeerAddress').textContent = repo.pairing || '—';
  const peers = folders[0].find(share => share.share_id === repo.backendId)?.allowed ?? [];
  byId('settingsAuthorizedPeerList').replaceChildren(...peers.map(peer => {
    const item = document.createElement('li');
    item.textContent = peer;
    return item;
  }));
  if (!byId('backupDeleted').disabled) byId('backupDeleted').checked = repo.backupDeleted ?? false;
}

byId('backupDeleted').addEventListener('change', async (event) => {
  const input = event.target;
  const repo = getActiveRepo();
  input.disabled = true;
  try {
    await invoke('set_backup_deleted', { id: repo.backendId, enabled: input.checked });
    await loadFolders();
  } catch (error) {
    notices.error('保存删除备份设置失败', error);
  } finally {
    input.disabled = false;
    renderRepoSettings();
  }
});

function showPending(feature) {
  notices.dialog({ heading: feature, message: '此功能暂未实现。' });
}

function openShareDialog(id = state.activeRepoId) {
  const repo = state.repos.find(item => item.id === id);
  if (!repo || repo.received) return;
  closeRepoMenus();
  sharingRepo = repo.backendId;
  const dialog = byId('share-options');
  byId('share-options-name').textContent = repo.name;
  dialog.showModal();
  toasts.attachToModal(dialog);
}

for (const button of document.querySelectorAll('[data-share-code]')) {
  button.addEventListener('click', async () => {
    const kind = button.dataset.shareCode;
    const dialog = byId('share-options');
    const id = sharingRepo;
    dialog.close();
    try {
      const code = await invoke('get_share_code', { id, kind });
      const heading = kind === 'permanent' ? '永久共享码' : '临时共享码';
      notices.dialog({ heading, message: code, tone: 'success', copy: code });
    } catch (error) {
      notices.error('生成共享码失败', error, { blocking: true });
    }
  });
}

async function browsePath(input, browse, submit, receiving) {
  if (browse.disabled) return;
  browse.disabled = true;
  submit.disabled = true;
  try {
    const directory = await invoke('choose_folder', { receiving });
    if (directory) input.value = directory;
  } catch (error) {
    notices.error('选择文件夹失败', error);
  } finally {
    browse.disabled = false;
    submit.disabled = false;
  }
}

byId('receiveBrowse').addEventListener('click', () => browsePath(
  byId('receivePath'), byId('receiveBrowse'), byId('connectSubmit'), true));
byId('share-back').addEventListener('click', () => setup.close());
setup.addEventListener('cancel', (event) => { if (starting || shareBrowse.disabled) event.preventDefault(); });
shareBrowse.addEventListener('click', () => browsePath(byId('newRepoPathInput'), shareBrowse, shareStart, false));
byId('share-setup-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (starting || shareBrowse.disabled) return;
  const directory = byId('newRepoPathInput').value.trim();
  if (!directory) return notices.error('请选择本地文件夹', '请输入本地文件夹的完整路径。');
  starting = true;
  shareBrowse.disabled = true;
  shareStart.disabled = true;
  byId('share-back').disabled = true;
  try {
    const id = await invoke('start_share', { directory });
    setup.close();
    if (state.settingsScope) closeSettings();
    await loadFolders(id);
    toasts.success('已创建同步文件夹');
  } catch (error) {
    notices.error('创建同步文件夹失败', error, { blocking: true });
  } finally {
    starting = false;
    shareBrowse.disabled = false;
    shareStart.disabled = false;
    byId('share-back').disabled = false;
  }
});

byId('stopActivePeer').addEventListener('click', async (event) => {
  const repo = getActiveRepo();
  if (!repo.id) return;
  const button = event.currentTarget;
  button.disabled = true;
  try {
    await invoke('stop_share', { id: repo.backendId });
    await loadFolders();
    toasts.success('已停止此同步文件夹');
  } catch (error) {
    notices.error('停止同步失败', error, { blocking: true });
  } finally {
    button.disabled = false;
  }
});

const actions = {
  startDownload, freeLocalSpace, submitIpConnect, renderTransferBar, openLocalFile, setAlwaysOffline,
  openAddRepoModal, openAppSettings, openRepoSettings, openShareDialog, forceSync, showPending,
  cancelDownload: (_id, event) => { event?.stopPropagation(); notices.pending('停止下载'); },
  batchPinSelected: () => notices.pending('批量设为始终可用'),
};
Object.assign(window, actions);

const layoutActions = new Set(`batchDownloadSelected batchFreeSelected browseRepo clearSearch clearSelection
  closeContextMenu closeFilterPopover closeIpConnectModal closeSettings handleRowClick handleRowDblClick
  handleSearchInput openContextMenu openIpConnectModal resetAllFilters
  setDeviceFilter setReplicaOp setReplicaValue setSortBy setSortOrder setStatusFilter setTransferTab
  toggleAlwaysOffline toggleFilterPopover toggleFolderExpand toggleLeftSidebar toggleRepoDevices toggleRightSidebar
  toggleTheme toggleTransferDrawer toggleUnavailableFilter`.split(/\s+/));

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
    const topology = new window.__TAURI__.core.Channel();
    topology.onmessage = updateSharedConnections;
    const [id] = await Promise.all([
      invoke('device_id'), loadNetwork(), invoke('watch_direct_peers', { updates }),
      invoke('watch_shared_connections', { updates: topology }),
    ]);
    localDeviceId = id;
    byId('localNodeId').textContent = id;
    await loadFolders();
    setInterval(async () => {
      if (refreshing) return;
      refreshing = true;
      try { await loadFolders(); } catch (error) { console.error(error); }
      finally { refreshing = false; }
    }, 1500);
  } catch (error) {
    byId('listenStatus').textContent = '读取失败';
    notices.error('初始化失败', error, { blocking: true });
  }
}

void initialize();
