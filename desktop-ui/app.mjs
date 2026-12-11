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
const listenBindKey = 'rustsync-listen-bind';
const defaultListenBind = '0.0.0.0:48222';
const ids = new Map();
const previews = new Map();
const pendingPreviews = new Map();
const identify = (repo, path) => {
  const key = `${repo}/${path}`;
  if (!ids.has(key)) ids.set(key, `entry-${ids.size + 1}`);
  return ids.get(key);
};

let snapshot, publication;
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

function repository(id, name, records, { path = '', peers = [], shareId } = {}) {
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
    repoPassword: '', shareId, expandedInSidebar: previous?.expandedInSidebar ?? true,
    devices: [
      { name: '本机', online: true },
      ...peers.map(({ peerId, name }) => ({ peerId, name, ...connectionState(shareId, peerId) })),
    ],
    files: indexTree(records, id, identify, expanded, id === 'local'),
  };
}

function updateRepositories(preferred) {
  state.repos = [
    ...(snapshot ? [repository('incoming', '接收的同步文件夹', snapshot.files, {
      shareId: snapshot.share_id,
      peers: [
        { peerId: snapshot.peer.split('@', 1)[0], name: '目录维护节点' },
        ...shareMembers(snapshot.share_id, snapshot.peers ?? [], snapshot.peer.split('@', 1)[0]),
      ],
    })] : []),
    ...(publication ? [repository('local', publication.directory.split(/[\\/]/).filter(Boolean).at(-1), publication.entries, {
      path: publication.directory,
      shareId: publication.share_id,
      peers: shareMembers(publication.share_id, publication.allowed),
    })] : []),
  ];
  if (preferred || !state.repos.some((repo) => repo.id === state.activeRepoId)) {
    const nextRepoId = preferred ?? state.repos[0]?.id ?? null;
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
  if (snapshot && active.some(id => !snapshot.peers?.includes(id) && id !== snapshot.peer.split('@', 1)[0])) {
    const current = snapshot;
    void invoke('list_files').then(latest => {
      if (snapshot === current && latest?.peer === current.peer) {
        current.peers = latest.peers;
        updateRepositories();
      }
    }).catch(error => notices.error('读取共享成员失败', error));
  }
  if (publication && active.some(id => !publication.allowed.includes(id))) {
    const current = publication;
    void invoke('active_share').then(share => {
      if (publication === current && share?.pairing === current.pairing) {
        current.allowed = share.allowed;
        updateRepositories();
      }
    }).catch(error => notices.error('读取授权设备失败', error));
  }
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
    const [, downloadedBytes] = await invoke('get_file', { path: item.path });
    state.totalSyncedBytes += downloadedBytes;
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
    : (count ? '正在与共享节点同步' : '当前无活跃传输节点');
}

async function syncIncoming(pairing, { fromDialog = false, allFiles = false } = {}) {
  if (connecting) return;
  connecting = true;
  renderTransferBar();
  try {
    const report = await invoke(allFiles ? 'sync_all_files' : 'sync_index', { pairing });
    revokePreviews();
    snapshot = await invoke('list_files');
    if (fromDialog) closeIpConnectModal();
    updateRepositories(fromDialog ? 'incoming' : undefined);
    if (allFiles) {
      state.totalSyncedBytes += report.downloaded_bytes;
      toasts.success(`已同步 ${report.files} 个文件，下载 ${formatBytes(report.downloaded_bytes)}`);
    } else {
      toasts.success('已同步文件索引');
    }
  } catch (error) {
    if (allFiles) {
      try {
        snapshot = await invoke('list_files');
        revokePreviews();
        updateRepositories();
      } catch {
        // Keep the last view if reloading local status also fails.
      }
    }
    notices.error(allFiles ? '文件夹同步失败' : '建立连接失败', error, { blocking: true });
  } finally {
    connecting = false;
    renderTransferBar();
  }
}

function submitIpConnect() {
  const details = byId('ipAddressInput').value.trim();
  if (!details) return notices.error('需要共享码', '请粘贴共享创建者提供的共享码。');
  const pairing = snapshot?.peer.split('@')[1] === details ? snapshot.peer : details;
  return syncIncoming(pairing, { fromDialog: true });
}

function openAddRepoModal() {
  closeRepoMenus();
  if (publication) return notices.pending('同时同步多个本地文件夹');
  byId('share-setup-form').reset();
  setup.showModal();
  toasts.attachToModal(setup);
}

function listenBind() {
  return localStorage.getItem(listenBindKey) ?? defaultListenBind;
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
byId('listenSettingsForm').addEventListener('submit', (event) => {
  event.preventDefault();
  const host = validateListenAddress();
  if (!host) return listenAddressInput.reportValidity();
  try {
    localStorage.setItem(listenBindKey, `${host}:${listenPortInput.valueAsNumber}`);
    toasts.success('监听配置已保存，下次发布时生效');
  } catch (error) {
    notices.error('保存监听配置失败', error);
  }
});

function updateNetworkSettings() {
  const { address, port } = socketParts(publication?.listen_addr ?? '');
  byId('listenStatus').textContent = publication ? '监听中' : '未监听';
  byId('listenAddress').textContent = address || '—';
  byId('listenPort').textContent = port || '—';
}

function openAppSettings() {
  const { address, port } = socketParts(listenBind());
  listenAddressInput.value = address;
  listenAddressInput.setCustomValidity('');
  listenPortInput.value = port;
  showSettings('app');
  void invoke('index_sizes').then(([metadata, thumbnails]) => {
    byId('indexTotalSizeLabel').textContent = formatBytes(metadata + thumbnails);
    byId('indexMetaSizeText').textContent = formatBytes(metadata);
    byId('indexThumbSizeText').textContent = formatBytes(thumbnails);
  }).catch(() => {
    byId('indexTotalSizeLabel').textContent = '读取失败';
    byId('indexMetaSizeText').textContent = '—';
    byId('indexThumbSizeText').textContent = '—';
  });
}

function openRepoSettings(repoId) {
  if (!state.repos.some((repo) => repo.id === repoId)) return;
  closeRepoMenus();
  selectRepo(repoId);
  const share = repoId === 'local' ? publication : snapshot;
  byId('predefinedHostsInput').value = (share?.predefined_hosts ?? []).join('\n');
  renderRepoSettings();
  showSettings('repo');
}

function renderRepoSettings() {
  const repo = getActiveRepo();
  const share = repo.id === 'local' ? publication : null;
  byId('settingsRepoName').textContent = repo.name;
  byId('settingsRepoType').textContent = share ? '本地发布' : '远端接收';
  document.querySelectorAll('[data-local-repo]').forEach(row => { row.hidden = !share; });
  document.querySelectorAll('[data-received-repo]').forEach(row => { row.hidden = !!share; });
  byId('settingsRepoPath').textContent = repo.localPath;
  byId('settingsRepoFormat').textContent = repo.blockStorage ? '去重' : '文件';
  byId('settingsPeerLabel').textContent = share ? '本机配对地址' : '发布端配对地址';
  const pairing = share ? share.pairing : snapshot?.peer;
  byId('settingsPeerAddress').textContent = pairing ?? '—';
  const { port } = socketParts(pairing?.split('@')[1] ?? '');
  byId('predefinedHostsHint').textContent = share
    ? `每行填写一个可访问本机的 IP 或域名，无需加端口。共享码会附上已保存主机，接收端使用本机实际监听端口 ${port}。`
    : `每行填写一个发布端的 IP 或域名，无需加端口。刷新索引和下载时使用发布端监听端口 ${port}。`;
  const authorizedPeers = Array.from(new Set(share?.allowed), (peer) => {
    const item = document.createElement('li');
    item.textContent = peer;
    return item;
  });
  byId('settingsAuthorizedPeerList').replaceChildren(...authorizedPeers);
}

function showShareCode(heading, code, kind) {
  const label = kind === 'permanent' ? '永久共享码' : '临时共享码';
  notices.dialog({ heading: `${heading} · ${label}`, message: code, tone: 'success', copy: code });
}

byId('predefinedHostsForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  const repo = getActiveRepo();
  const share = repo.id === 'local' ? publication : snapshot;
  if (!share || state.settingsScope !== 'repo') return;
  const input = byId('predefinedHostsInput');
  const save = byId('savePredefinedHosts');
  const value = input.value;
  const hosts = value.split(/\r?\n/);
  save.disabled = true;
  try {
    const saved = repo.id === 'local'
      ? await invoke('set_published_predefined_hosts', { directory: share.directory, pairing: share.pairing, hosts })
      : await invoke('set_received_predefined_hosts', { pairing: share.peer, hosts });
    const current = repo.id === 'local' ? publication : snapshot;
    if (current && current.peer === share.peer && current.pairing === share.pairing && current.directory === share.directory) {
      current.predefined_hosts = saved;
      if (state.settingsScope === 'repo' && state.activeRepoId === repo.id && input.value === value) {
        input.value = saved.join('\n');
      }
    }
    toasts.success('已保存预定义主机');
  } catch (error) {
    notices.error('保存预定义主机失败', error);
  } finally {
    save.disabled = false;
  }
});

for (const button of document.querySelectorAll('[data-share-code]')) {
  button.addEventListener('click', async () => {
    if (!publication || state.activeRepoId !== 'local') return;
    const current = publication;
    const kind = button.dataset.shareCode;
    button.disabled = true;
    try {
      const code = await invoke('get_share_code', { kind });
      if (publication !== current) return;
      try {
        await navigator.clipboard.writeText(code);
        toasts.success(kind === 'permanent' ? '已复制永久共享码' : '已复制临时共享码');
      } catch {
        showShareCode('共享码', code, kind);
      }
    } catch (error) {
      notices.error('生成共享码失败', error);
    } finally {
      button.disabled = false;
    }
  });
}
byId('syncReceivedShare').addEventListener('click', () => {
  if (snapshot && state.activeRepoId === 'incoming') void syncIncoming(snapshot.peer);
});
byId('syncAllReceivedFiles').addEventListener('click', () => {
  if (snapshot && state.activeRepoId === 'incoming') void syncIncoming(snapshot.peer, { allFiles: true });
});

byId('share-back').addEventListener('click', () => setup.close());
setup.addEventListener('cancel', (event) => { if (starting || shareBrowse.disabled) event.preventDefault(); });
shareBrowse.addEventListener('click', async () => {
  shareBrowse.disabled = true;
  shareStart.disabled = true;
  try {
    const directory = await invoke('choose_folder');
    if (directory && setup.open) byId('newRepoPathInput').value = directory;
  } catch (error) {
    notices.error('选择文件夹失败', error);
  } finally {
    shareBrowse.disabled = false;
    shareStart.disabled = false;
  }
});
byId('share-setup-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (starting || publication || shareBrowse.disabled) return;
  const directory = byId('newRepoPathInput').value.trim();
  if (!directory) return notices.error('请选择本地文件夹', '请输入本地文件夹的完整路径。');
  const kind = byId('share-code-kind').value;
  starting = true;
  shareBrowse.disabled = true;
  shareStart.disabled = true;
  byId('share-back').disabled = true;
  try {
    const [share, code] = await invoke('start_share', { directory, bind: listenBind(), kind });
    publication = share;
    setup.close();
    if (state.settingsScope) closeSettings();
    updateRepositories('local');
    updateNetworkSettings();
    showShareCode('共享文件夹已创建', code, kind);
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
  if (!publication || state.settingsScope !== 'repo' || state.activeRepoId !== 'local') return;
  const button = event.currentTarget;
  button.disabled = true;
  try {
    await invoke('stop_share');
    publication = null;
    updateRepositories();
    updateNetworkSettings();
    toasts.success('已停止此同步文件夹');
  } catch (error) {
    notices.error('停止同步失败', error, { blocking: true });
  } finally {
    button.disabled = false;
  }
});

const actions = {
  startDownload, freeLocalSpace, submitIpConnect, renderTransferBar, openLocalFile, setAlwaysOffline,
  openAddRepoModal, openAppSettings, openRepoSettings,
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
    const [id, index, active] = await Promise.all([
      invoke('device_id'), invoke('list_files'), invoke('active_share'), invoke('watch_direct_peers', { updates }),
      invoke('watch_shared_connections', { updates: topology }),
    ]);
    localDeviceId = id;
    byId('localNodeId').textContent = id;
    snapshot = index;
    publication = active;
    updateRepositories();
    updateNetworkSettings();
  } catch (error) {
    byId('listenStatus').textContent = '读取失败';
    notices.error('初始化失败', error, { blocking: true });
  }
}

void initialize();
