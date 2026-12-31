import { folderStatus, summarizeFolder, syncRow } from './sync-home.mjs';
import { pluginManager } from './plugins.mjs';
import { webdavPanel } from './webdav.mjs';
import { sftpPanel } from './sftp.mjs';
import { webBridge } from './web.mjs';
import { openReview } from './review.mjs';
import { createNotices } from './notices.mjs';
import { createToasts } from './toast.mjs';
import { indexTree, parseAttribute } from './prototype-bridge.mjs';

const byId = (id) => document.getElementById(id);
const bridge = window.__TAURI__?.core ?? webBridge(() => loadFolders());
state.server = !!bridge.server;
const canExport = () => !state.server && !state.android;
const invoke = (command, args) => bridge.invoke(command, args);
const toasts = createToasts(byId('toastContainer'));
const notices = createNotices(byId('notice'), toasts);
// 原型脚本是经典脚本，通过 window 复用同一套 toast。
window.toasts = toasts;
byId('coverageDialog').addEventListener('close', () => {
  coverage = null;
  byId('coverageBody').replaceChildren();
});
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

let folders = [];
let foldersSignature = '';
let lastInventoryCheck = 0;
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
let inspectedPreview = null;
let directPeers = new Set();
let transfers = { active: [], synced_bytes: 0, sent_bytes: 0, received_bytes: 0 };
let transferSampleTime = null;
const speedWindowMs = 60_000;
let downloadSpeed = 0;
let uploadSpeed = 0;
const peerRates = new Map();
let reviewedCode = '';
let readingTransfers = false;
let invitationRequest = 0;
const downloads = new Map();
const readyDownloads = new Set();
let runningDownloads = 0;
const entryActions = new Set();
let renaming;
let localDeviceId;
let sharedConnections = new Map();

function connectionState(shareId, peerId) {
  const transferring = transfers.active.some(t => t.folder_id === shareId && t.peer === peerId);
  if (shareId && transfers.network) {
    const route = transfers.network.routes.find(r => r.share === shareId && r.peer === peerId);
    const direct = route?.path.length === 1 || sharedConnections.get(shareId)?.get(peerId)?.has(localDeviceId) === true;
    return { direct, online: direct || Boolean(route) || transferring };
  }
  const neighbors = sharedConnections.get(shareId)?.get(peerId);
  const direct = shareId ? neighbors?.has(localDeviceId) === true : directPeers.has(peerId);
  return { direct, online: direct || Boolean(neighbors?.size) || transferring };
}

function shareMembers(shareId, known, names = {}) {
  const ids = new Set([...known, ...(sharedConnections.get(shareId)?.keys() ?? [])]);
  for (const route of transfers.network?.routes ?? []) if (route.share === shareId) ids.add(route.peer);
  ids.delete(localDeviceId);
  return [...ids].map(peerId => ({ peerId, name: names[peerId] || '成员 ' + peerId.slice(0, 8) }));
}

function repository(backendId, directory, records, { peers = [], inventoryTimes = {}, shareId, pairing, backupDeleted, syncMode, paused = false, directories } = {}) {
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
  // A member can be uploading a new file before the host has committed its directory entry.
  for (const transfer of transfers.active) {
    if (transfer.upload || transfer.folder_id !== backendId || records.some(row => row.path === transfer.path)) continue;
    records = [...records, {path: transfer.path, size: transfer.size, content_hash: transfer.hash,
      receiving: true, holders: [transfer.peer]}];
  }
  const devices = [{ id: localDeviceId, name: network.name, local: true, online: true }];
  const names = new Map(peers.map(peer => [peer.peerId, peer.name]));
  // A holder report can arrive before the corresponding member announcement.
  for (const record of records) {
    for (const holder of record.holders ?? []) {
      if (!names.has(holder)) names.set(holder, '成员 ' + holder.slice(0, 8));
    }
  }
  for (const id of Object.keys(inventoryTimes)) {
    if (!names.has(id)) names.set(id, '成员 ' + id.slice(0, 8));
  }
  names.delete(localDeviceId);
  for (const [peerId, name] of [...names].sort(([a], [b]) => a.localeCompare(b))) {
    devices.push({ id: peerId, peerId, name, reported: inventoryTimes[peerId], ...connectionState(shareId, peerId) });
  }
  return {
    id, backendId, directory, name, pairing, backupDeleted, syncMode, paused,
    backend: 'local', blockStorage: false, localPath: directory.replace(/^\\\\\?\\/, ''), encrypted: true,
    repoPassword: '', shareId, expandedInSidebar: previous?.expandedInSidebar ?? true,
    devices,
    files: indexTree(records, id, identify, expanded, {
      localId: localDeviceId, directoryPaths: directories,
    }),
  };
}

function deletionSummary(tickets) {
  const dirs = tickets.filter(token => token.startsWith('dir:')).length;
  const files = tickets.length - dirs;
  return [dirs && dirs + ' 个文件夹', files && files + ' 个文件'].filter(Boolean).join('、');
}

function showExplorerActions() {
  const tickets = state.server ? [] : folders.flatMap(f => Object.values(f.view_deletes ?? {}));
  const count = tickets.length;
  const issue = folders.find(f => f.view_error);
  byId('viewActions').hidden = !count && !issue;
  byId('viewInspect').hidden = !issue;
  byId('viewReview').hidden = !count;
  byId('viewActionsText').textContent = count
    ? '挂载目录中有 ' + deletionSummary(tickets) + ' 等待确认删除，尚未从其他设备删除。'
    : issue ? '挂载操作未完成 · ' + issue.view_error : '';
}

function updateRepositories(preferred) {
  showExplorerActions();
  state.repos = folders.map(({ id, directory, index, backup_deleted, sync_mode, paused, pending, join_error, rejected }) => {
    const repo = repository(id, directory, index?.files ?? [], {
      backupDeleted: backup_deleted, syncMode: sync_mode, paused, directories: index?.directories,
      pairing: index?.peer, shareId: id, inventoryTimes: index?.inventory_times,
      peers: pending ? [] : shareMembers(id, index.peers ?? [], index.member_names)
        .filter(peer => !index.forgotten?.includes(peer.peerId)),
    });
    const summary = summarizeFolder(repo.files, repo.syncMode, repo.devices);
    return { ...repo, summary, pending, rejected, joinError: join_error, deleteRevision: index?.delete_revision };
  });
  const preferredId = repoIds.get(preferred);
  if (preferredId || !state.repos.some((repo) => repo.id === state.activeRepoId)) {
    const nextRepoId = preferredId ?? state.repos[0]?.id ?? null;
    if (state.settingsScope === 'repo' && nextRepoId !== state.activeRepoId) closeSettings();
    selectRepo(nextRepoId);
  }
  if (!state.repos.length && !state.home) setHome(true);
  renderSyncHome();
  plugins.repositoriesChanged();
  if (state.settingsScope === 'repo') {renderRepoSettings();renderNodes();}
  if (!findItemAcrossRepos(state.inspectedId)) state.inspectedId = null;
  for (const id of state.selectedIds) if (!findItemAcrossRepos(id)) state.selectedIds.delete(id);
  renderSidebar();
  renderFilterControls();
  renderFileTable();
  renderInspector();
  updateFloatingBar();
  return reconcileDownloads();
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
  return updateRepositories();
}

function updateDirectPeers(active) {
  directPeers = new Set(active);
  renderTransferBar();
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
  for (const repo of state.repos) repo.summary = summarizeFolder(repo.files, repo.syncMode, repo.devices);
  renderSyncHome();
  renderNodes();
  renderSidebar();
  renderFileTable();
  renderInspector();
  return reconcileDownloads();
}

const cardCache = new Map();
const queuedCards = new Set();
let activeCardRequests = 0;

function showCardImage(img, url) {
  if (url && img.isConnected) {
    img.onload = () => { img.hidden = false; };
    img.src = url;
  }
}

const cardObserver = new IntersectionObserver(changes => {
  for (const { target, isIntersecting } of changes) {
    if (!isIntersecting) {
      queuedCards.delete(target);
      continue;
    }
    queuedCards.add(target);
  }
  requestCardImages();
}, { rootMargin: '120px' });

window.observeCardThumbnails = function observeCardThumbnails(container) {
  cardObserver.disconnect();
  queuedCards.clear();
  // A hidden image has no layout box, so observe the visible preview frame until it enters view.
  container.querySelectorAll('[data-card-thumbnail]').forEach(img => !img.src && !img.dataset.loading && cardObserver.observe(img.parentElement));
};

function requestCardImages() {
  while (activeCardRequests < 4 && queuedCards.size) {
    const frame = queuedCards.values().next().value;
    queuedCards.delete(frame);
    cardObserver.unobserve(frame);
    if (!frame.isConnected) continue;
    const img = frame.querySelector('[data-card-thumbnail]');
    if (!img) continue;
    const found = findItemAcrossRepos(img.dataset.cardThumbnail);
    if (!found?.item.previewType) continue;
    const { repo, item } = found;
    const key = item.id + '/' + cardVersion(item);
    if (cardCache.has(key)) {
      const cached = cardCache.get(key);
      cardCache.delete(key);
      cardCache.set(key, cached);
      showCardImage(img, cached);
      continue;
    }
    img.dataset.loading = 'true';
    activeCardRequests += 1;
    void cardBlob(repo, item).then(blob => {
      const url = URL.createObjectURL(blob);
      if (cardCache.has(key)) URL.revokeObjectURL(cardCache.get(key));
      cardCache.set(key, url);
      if (cardCache.size > 96) {
        const oldest = cardCache.keys().next().value;
        URL.revokeObjectURL(cardCache.get(oldest));
        cardCache.delete(oldest);
      }
      showCardImage(img, url);
    }).catch(() => {
      // Avoid decoding broken media again on every transfer progress update.
      if (cardCache.size < 96 && !cardCache.has(key)) cardCache.set(key, null);
    }).finally(() => {
      delete img.dataset.loading;
      activeCardRequests -= 1;
      requestCardImages();
    });
  }
}

byId('fileCardView').addEventListener('keydown', event => {
  if (event.key !== 'Enter' || !event.target.matches('.file-card')) return;
  handleRowDblClick(event.target.dataset.entryId, state.activeRepoId, event);
});

function revokePreviews() {
  previewEpoch += 1;
  const player = byId('audioPreview');
  if (player.src) {
    player.pause();
    player.removeAttribute('src');
    player.load();
    player.hidden = true;
  }
  for (const preview of previews.values()) if (preview.url) URL.revokeObjectURL(preview.url);
  previews.clear();
  pendingPreviews.clear();
}

// The native command returns a bounded clip with a canonical 16-bit PCM header.
function wavPreview(bytes, withPlayer = true) {
  const view = new DataView(bytes);
  const rate = view.getUint32(24, true);
  const count = view.getUint32(40, true) / 2;
  const seconds = count / (rate * view.getUint16(22, true));
  const peaks = Array(48).fill(0);
  for (let i = 0; i < count; i++) {
    const bucket = Math.floor(i * peaks.length / count);
    peaks[bucket] = Math.max(peaks[bucket], Math.abs(view.getInt16(44 + i * 2, true)));
  }
  const peak = Math.max(1, ...peaks);
  return {
    audio: { duration: seconds.toFixed(1) + ' 秒', codec: 'PCM 16 bit', sampleRate: rate + ' Hz',
      peaks: peaks.map(value => Math.max(3, Math.round(value * 100 / peak))) },
    url: withPlayer ? URL.createObjectURL(new Blob([bytes], { type: 'audio/wav' })) : null,
  };
}

const drawInspector = window.renderInspector;
function jpeg(canvas) {
  return new Promise((resolve, reject) => canvas.toBlob(blob => blob ? resolve(blob) : reject(), 'image/jpeg', .85));
}

function waveform(bytes) {
  const { audio } = wavPreview(bytes, false);
  const canvas = document.createElement('canvas');
  canvas.width = 288;
  canvas.height = 160;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#171f30';
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = '#fb923c';
  audio.peaks.forEach((peak, i) => {
    const height = Math.round(peak * 1.2);
    ctx.fillRect(1 + i * 6, (canvas.height - height) / 2, 4, height);
  });
  return jpeg(canvas);
}

async function videoCover(bytes, ext) {
  const data = new Uint8Array(bytes);
  if (data[0] === 0xff && data[1] === 0xd8) return new Blob([data], { type: 'image/jpeg' });
  if (data[0] === 0x89 && data[1] === 0x50) return new Blob([data], { type: 'image/png' });
  // The web service returns a size-limited local video instead of an OS thumbnail.
  const type = ({ mov: 'quicktime', m4v: 'mp4', mkv: 'x-matroska', '3gp': '3gpp' })[ext] || ext;
  const url = URL.createObjectURL(new Blob([data], { type: 'video/' + type }));
  const video = document.createElement('video');
  video.muted = true;
  video.playsInline = true;
  let timer;
  try {
    await new Promise((resolve, reject) => {
      timer = setTimeout(reject, 10000);
      video.onerror = reject;
      video.onloadedmetadata = () => {
        if (Number.isFinite(video.duration) && video.duration > 0) video.currentTime = Math.min(1, video.duration / 4);
      };
      video.onloadeddata = () => { if (!video.seeking) resolve(); };
      video.onseeked = resolve;
      video.src = url;
      video.load();
    });
    const canvas = document.createElement('canvas');
    const scale = Math.min(1, 512 / Math.max(video.videoWidth, video.videoHeight));
    canvas.width = Math.max(1, Math.round(video.videoWidth * scale));
    canvas.height = Math.max(1, Math.round(video.videoHeight * scale));
    canvas.getContext('2d').drawImage(video, 0, 0, canvas.width, canvas.height);
    return jpeg(canvas);
  } finally {
    clearTimeout(timer);
    video.removeAttribute('src');
    video.load();
    URL.revokeObjectURL(url);
  }
}

async function cardBlob(repo, item) {
  const args = { id: repo.backendId, path: item.path };
  if (item.availability === 'local') {
    if (item.contentPreview === 'video') return videoCover(await invoke('preview_video', args), item.ext);
    if (item.contentPreview === 'audio') return waveform(await invoke('preview_wav', args));
    // Only keep small originals in the 96-entry card cache. Larger files
    // use the bounded JPEG path or remain available through the inspector.
    if (item.size <= 1024 * 1024 && ['gif', 'ico', 'avif'].includes(item.ext)) {
      return new Blob([await invoke('preview_file', args)], { type: item.previewType });
    }
  }
  return new Blob([await invoke('card_thumbnail', args)], { type: 'image/jpeg' });
}

window.stopFilePreview = () => {
  if (inspectedPreview !== null) revokePreviews();
  inspectedPreview = null;
};
window.renderInspector = function renderInspector() {
  if (state.home) return;
  const found = findItemAcrossRepos(state.inspectedId);
  const item = found?.item;
  const kind = item?.availability === 'local' && item.contentPreview;
  const command = kind === 'text' ? 'preview_text' : kind === 'audio' ? 'preview_wav'
    : kind === 'video' ? 'preview_video' : kind === 'thumbnail' ? 'card_thumbnail'
    : item?.previewType ? 'preview_file' : null;
  const key = command ? item.id + '/' + item.contentHash + '/' + item.availability : null;
  if (key !== inspectedPreview) {
    revokePreviews();
    inspectedPreview = key;
  }
  if (command) {
    const preview = previews.get(item.id);
    item.previewImage = preview?.audio ? null : preview?.url;
    item.previewCode = preview?.text;
    item.previewAudio = preview?.audio;
    item.previewError = preview?.error;
    const player = byId('audioPreview');
    if (preview?.audio && player.src !== preview.url) {
      player.src = preview.url;
      player.hidden = false;
    }
  }
  drawInspector();
  if (!command || previews.has(item.id) || pendingPreviews.has(item.id)) return;
  const epoch = previewEpoch;
  pendingPreviews.set(item.id, epoch);
  void invoke(command, { id: found.repo.backendId, path: item.path }).then(async (bytes) => {
    if (epoch !== previewEpoch) return;
    if (kind === 'text') previews.set(item.id, { text: bytes });
    else if (kind === 'audio') previews.set(item.id, wavPreview(bytes));
    else if (kind === 'video') {
      const blob = await videoCover(bytes, item.ext);
      if (epoch === previewEpoch) previews.set(item.id, { url: URL.createObjectURL(blob) });
    }
    else previews.set(item.id, { url: URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: item.previewType })) });
  }).catch(() => {
    if (epoch === previewEpoch) previews.set(item.id, { error: kind === 'audio' ? '无法解码此音频，请检查文件及声道格式' :
      kind === 'video' ? '无法提取视频封面，请检查系统解码支持或文件大小' :
      kind === 'text' ? '无法读取文本，请检查文件或 UTF-8 编码' : '无法读取图片' });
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

// A waiting file never occupies a network slot. Resolve holder state against
// the latest repository snapshot whenever topology or inventory changes.
function hasOnlineHolder(repo, item) {
  return item.devices.some(id => deviceInRepo(id, repo)?.online);
}

function downloadState(job) {
  return { phase: job.phase, progress: 0, speed: 0, eta: null, sources: [] };
}

function removeJob(job) {
  if (downloads.get(job.id) !== job) return;
  readyDownloads.delete(job);
  downloads.delete(job.id);
  delete state.activeDownloads[job.id];
}

function reconcileDownloads() {
  if (!downloads.size) return;
  const current = new Map();
  for (const repo of state.repos) {
    for (const item of collectAllFiles(repo.files)) {
      if (downloads.has(item.id)) current.set(item.id, { repo, item });
    }
  }
  let invalid = 0;
  for (const job of downloads.values()) {
    if (job.phase === 'running' || job.phase === 'stopping') continue;
    const found = current.get(job.id);
    // One-shot downloads bind to a version. Persistent availability requests
    // follow the path to the latest version, including while all peers are offline.
    const replaced = found && found.item.contentHash !== job.item.contentHash;
    if (!found || (replaced && job.policy !== 'inherit') || found.item.availability === 'local') {
      if (!found || found.item.availability !== 'local') invalid++;
      removeJob(job);
      continue;
    }
    Object.assign(job, found);
    job.phase = hasOnlineHolder(job.repo, job.item) ? 'queued' : 'waiting';
    if (job.phase === 'queued') readyDownloads.add(job);
    else readyDownloads.delete(job);
    state.activeDownloads[job.id] = downloadState(job);
  }
  if (invalid) toasts.warn(`${invalid} 个待下载文件已变更或移除，请重新选择`);
  return runDownloads();
}

function enqueueDownloads(files, policy) {
  let waiting = 0, added = 0, missing = 0;
  for (const { repo, item } of files) {
    if (item.availability !== 'cloud' || downloads.has(item.id) || state.activeDownloads[item.id]) continue;
    if (!item.devices.length && policy !== 'inherit') { missing++; continue; }
    const phase = hasOnlineHolder(repo, item) ? 'queued' : 'waiting';
    if (phase === 'waiting') waiting++;
    const job = { id: item.id, repo, item, phase, policy };
    downloads.set(item.id, job);
    if (phase === 'queued') readyDownloads.add(job);
    state.activeDownloads[item.id] = downloadState(job);
    added++;
  }
  if (missing) toasts.warn(`已跳过 ${missing} 个暂无已知副本的文件，请更新文件清单`);
  if (!added) {
    if (!missing) toasts.info('没有需要新增的下载任务');
    return;
  }
  if (waiting) toasts.info(`${waiting} 个文件正在等待，持有设备上线后将自动开始下载`);
  return runDownloads();
}

function enqueuePolicyDownloads(ids) {
  const files = [];
  for (const repo of state.repos) {
    for (const item of collectAllFiles(repo.files)) {
      if (!ids.has(item.id) || item.availability !== 'cloud') continue;
      const job = downloads.get(item.id);
      if (job) job.policy = 'inherit';
      else if (!state.activeDownloads[item.id]) files.push({ repo, item });
    }
  }
  if (files.length) return enqueueDownloads(files, 'inherit');
}

async function runDownloads() {
  let completed = 0, started = 0;
  const failures = [];
  async function worker() {
    while (readyDownloads.size) {
      const job = readyDownloads.values().next().value;
      readyDownloads.delete(job);
      if (job.phase !== 'queued') continue;
      const { id, repo, item, policy } = job;
      job.phase = 'running';
      state.activeDownloads[id] = downloadState(job);
      runningDownloads++;
      started++;
      try {
        const args = { id: repo.backendId, path: item.path };
        if (policy === 'inherit' || item.alwaysOffline) args.inherit = true;
        await invoke('download_file', args);
        completed++;
      } catch (error) {
        if (String(error) === '下载已停止') continue;
        const latest = findItemAcrossRepos(id);
        if (job.phase !== 'stopping' && latest?.item.contentHash === item.contentHash &&
            latest?.item.devices.length && !hasOnlineHolder(latest.repo, latest.item)) {
          job.phase = 'waiting';
          state.activeDownloads[id] = downloadState(job);
          toasts.info('连接已断开，持有设备上线后将自动开始下载');
        } else {
          failures.push(`${repo.name}/${item.path} · ${error}`);
        }
      } finally {
        runningDownloads--;
        if (job.phase !== 'waiting') removeJob(job);
      }
    }
  }
  const workers = Array.from({ length: Math.max(0, 3 - runningDownloads) }, worker);
  redraw();
  if (!started) return;
  await Promise.all(workers);
  await loadFolders().catch(error => notices.error('刷新文件列表失败', error));
  redraw();
  if (failures.length) notices.error(`已下载 ${completed} 个，失败 ${failures.length} 个`, failures.join('\n'));
  else if (completed) toasts.success(`已下载 ${completed} 个文件`);
}

function startDownload(id, event) {
  event?.stopPropagation();
  const found = findItemAcrossRepos(id);
  if (!found || state.activeDownloads[id] || downloads.has(id)) return;
  if (found.item.type === 'folder') {
    const files = collectAllFiles(found.item.children).filter(item => item.type === 'file');
    return enqueueDownloads(files.map(item => ({ repo: found.repo, item })));
  }
  if (found.item.availability === 'local') return openLocalFile(id);
  return enqueueDownloads([found]);
}

function batchDownloadSelected() {
  const files = [...selectedFiles()];
  clearSelection();
  return enqueueDownloads(files);
}

let pinningSelection = false;
async function batchPinSelected() {
  if (pinningSelection || !state.selectedIds.size) return;
  const groups = [];
  for (const repo of state.repos) {
    const paths = [], files = [];
    function visit(items, covered) {
      for (const item of items) {
        const selected = state.selectedIds.has(item.id);
        if (selected && !covered) paths.push(item.path);
        if (item.type === 'folder') visit(item.children, covered || selected);
        else if (covered || selected) files.push(item.id);
      }
    }
    visit(repo.files, false);
    if (paths.length) groups.push({ repo, paths, files });
  }
  pinningSelection = true;
  const downloadsToStart = new Set(), failures = [];
  let saved = 0;
  try {
    clearSelection();
    for (const { repo, paths, files } of groups) {
      try {
        await invoke('pin_paths', { id: repo.backendId, paths });
        saved += paths.length;
        for (const id of files) downloadsToStart.add(id);
      } catch (error) {
        failures.push(`${repo.name} · ${error}`);
      }
    }
    if (failures.length) notices.error('部分仓库未能更新固定策略', failures.join('\n'));
    if (saved) {
      toasts.success(`已为 ${saved} 项设置“始终保存在此设备”`);
      // Refresh policy badges even if all holders are offline.
      await loadFolders().catch(error => notices.error('刷新文件列表失败', error));
      return enqueuePolicyDownloads(downloadsToStart);
    }
  } finally {
    pinningSelection = false;
  }
}

async function cancelDownload(id, event, grouped = false) {
  event?.stopPropagation();
  const found = findItemAcrossRepos(id);
  const job = downloads.get(id);
  const active = state.activeDownloads[id];
  if (!found || !active || active.phase === 'stopping') return false;
  const phase = job?.phase;
  const queued = phase === 'waiting' || phase === 'queued';
  // Change phase synchronously so an online event cannot start a cancelled job.
  if (job) {
    readyDownloads.delete(job);
    job.phase = 'stopping';
  }
  active.phase = 'stopping';
  if (!grouped) redraw();
  try {
    const stopped = await invoke('cancel_download', {
      id: found.repo.backendId, path: found.item.path, queued,
    });
    if (stopped || queued) {
      if (job) removeJob(job);
      else if (state.activeDownloads[id] === active) delete state.activeDownloads[id];
      if (!grouped) toasts.info('已停止下载 ' + found.item.name);
      return true;
    } else {
      toasts.info('下载已结束或正在保存文件');
      return false;
    }
  } catch (error) {
    if (job && downloads.get(id) === job) {
      job.phase = phase;
      active.phase = phase;
      if (queued) void reconcileDownloads();
    } else delete active.phase;
    notices.error('停止下载失败', error);
    return false;
  } finally {
    if (!grouped) redraw();
  }
}

async function stopFolderDownloads(id, event) {
  event?.stopPropagation();
  const folder = findItemAcrossRepos(id)?.item;
  if (!folder?.children) return;
  const active = collectAllFiles(folder.children).filter(file => state.activeDownloads[file.id]);
  await Promise.all(active.map(file => cancelDownload(file.id, null, true)));
  redraw();
  toasts.info('已处理文件夹中的停止请求');
}

function freeLocalSpace(id, event) {
  event?.stopPropagation();
  return setEntryAvailability(id, 'online');
}

async function setEntryAvailability(id, availability) {
  const found = findItemAcrossRepos(id);
  if (!found) return;
  return applyAvailability(found.repo, found.item.path, availability, id);
}

function setRepoAvailability(id, availability) {
  closeRepoMenus();
  const repo = state.repos.find(repo => repo.id === id);
  if (repo) return applyAvailability(repo, '', availability, id);
}

async function applyAvailability(repo, path, availability, id) {
  if (availability === 'online' && repo.syncMode === 'full') return;
  if (entryActions.has(id)) return;
  entryActions.add(id);
  try {
    const files = collectAllFiles(repo.files).filter(item => item.type === 'file' &&
      (!path || item.path === path || item.path.startsWith(path + '/')));
    if (availability === 'online') {
      for (const item of files) {
        if (state.activeDownloads[item.id] && !await cancelDownload(item.id)) {
          throw new Error('下载未能停止或正在保存，未执行释放。请刷新后重试。');
        }
      }
    }
    const deferDownloads = availability !== 'online' && files.some(item => item.availability === 'cloud');
    await invoke('set_availability', { id: repo.backendId, path, availability, deferDownloads });
    if (deferDownloads) {
      // The policy is persisted. Do not prevent another policy change for
      // the whole duration of the data transfer.
      void enqueuePolicyDownloads(new Set(files.map(item => item.id)));
    }
    toasts.success(availability === 'online' ? '已节省本机空间，其他设备的文件不变' : '已更新可用性');
  } catch (error) {
    notices.error('更新可用性失败', error, { blocking: true });
  } finally {
    entryActions.delete(id);
    await loadFolders().catch(console.error);
  }
}

function showEntryProperties(id) {
  if (state.home) {
    const found = findItemAcrossRepos(id);
    if (found) browseRepo(found.repo.id);
  }
  state.inspectedId = id;
  if (state.rightCollapsed) toggleRightSidebar();
  renderInspector();
}

function revealEntry(id) {
  const found = findItemAcrossRepos(id);
  if (found) void invoke('reveal_entry', { id: found.repo.backendId, path: found.item.path, folder: found.item.type === 'folder' })
    .catch(error => notices.error(state.server ? '读取服务器路径失败' : '打开资源管理器失败', error));
}

let deleting;
const deleteDialog = byId('deleteEverywhere');

function openDelete(id) {
  if (deleting || byId('deleteConfirm').disabled) return;
  const requests = [], summary = [], backups = [];
  const targets = id ? new Set([id]) : state.selectedIds;
  for (const repo of state.repos) {
    // Stop descending at each selected root, so a selected child cannot
    // contribute twice to the confirmation or the signed batch.
    const roots = [];
    function visit(items) {
      for (const item of items) {
        if (targets.has(item.id)) roots.push(item);
        else if (item.children) visit(item.children);
      }
    }
    visit(repo.files);
    if (!roots.length) continue;
    const rows = collectAllFiles(roots);
    const files = rows.filter(row => row.type === 'file');
    if (files.some(file => !file.contentHash || file.receiving || state.activeDownloads[file.id])) {
      toasts.warn('请等待传输完成或停止下载后再删除');
      return;
    }
    const paths = roots.map(root => root.path);
    requests.push({ id: repo.backendId, path: paths[0], paths, revision: repo.deleteRevision,
      expected: Object.fromEntries(files.map(file => [file.path, file.contentHash])) });
    summary.push(repo.name + '（' + (rows.length - files.length) + ' 个文件夹、' + files.length + ' 个文件）\n' +
      roots.map(root => '・' + root.path + (root.children ? '/' : '')).join('\n'));
    backups.push(repo.name + (repo.backupDeleted
      ? ' 已开启备份。已下载的文件在使用分块存储时进入本机回收站，否则保留在 .RustSync/backup。'
      : ' 未开启备份，删除后无法从本机备份恢复。'));
  }
  if (!requests.length) return;
  deleting = requests;
  byId('deleteTarget').textContent = summary.join('\n');
  byId('deleteBackup').textContent = backups.join('\n');
  deleteDialog.showModal();
  toasts.attachToModal(deleteDialog);
}

let viewReview;
const reviewDialog = byId('viewDeleteDialog');
byId('viewInspect').addEventListener('click', () => {
  const issue = folders.find(f => f.view_error);
  if (issue) notices.error('挂载操作未完成', issue.directory + '\n' + issue.view_error +
    '\n请先保留本机修改，检查名称冲突、文件占用和设备连接，然后在文件夹设置中刷新挂载目录。', {blocking:true});
});
byId('viewReview').addEventListener('click', () => {
  const target = folders.find(f => Object.keys(f.view_deletes ?? {}).length);
  if (!target || viewReview?.busy) return;
  const paths = Object.keys(target.view_deletes);
  viewReview = { id: target.id, expected: {...target.view_deletes} };
  const summary = deletionSummary(Object.values(viewReview.expected));
  byId('viewDeleteRepo').textContent = target.directory + ' · ' + summary;
  byId('viewDeleteList').replaceChildren(...paths.map(path => {
    const li = document.createElement('li');
    li.textContent = viewReview.expected[path].startsWith('dir:') ? path + '/' : path;
    return li;
  }));
  byId('viewDelete').textContent = '在所有设备中删除 ' + paths.length + ' 项';
  reviewDialog.showModal();
  toasts.attachToModal(reviewDialog);
});
reviewDialog.addEventListener('cancel', event => { if (viewReview?.busy) event.preventDefault(); });
byId('viewLater').addEventListener('click', () => {
  if (!viewReview?.busy) { viewReview = null; reviewDialog.close(); }
});
async function decideExplorerDeletes(remove) {
  const request = viewReview;
  if (!request || request.busy) return;
  request.busy = true;
  const buttons = ['viewLater','viewRestore','viewDelete'].map(byId);
  buttons.forEach(button => button.disabled = true);
  byId('viewDeleteStatus').hidden = !remove;
  let issue;
  try {
    await invoke('resolve_explorer_deletes', {id: request.id, expected: request.expected, delete: remove});
  } catch (error) {
    issue = error;
  } finally {
    viewReview = null;
    reviewDialog.close();
    buttons.forEach(button => button.disabled = false);
    byId('viewDeleteStatus').hidden = true;
    await loadFolders().catch(console.error);
  }
  if (issue) notices.error('操作未完成，请重新核对', issue, {blocking:true});
  else toasts.success(remove ? '已保存到本机回收站，其他设备将在同步时删除' : '已取消删除，正在恢复显示');
}
byId('viewRestore').addEventListener('click', () => decideExplorerDeletes(false));
byId('viewDelete').addEventListener('click', () => decideExplorerDeletes(true));

byId('deleteCancel').addEventListener('click', () => deleteDialog.close());
deleteDialog.addEventListener('close', () => { deleting = null; });
byId('deleteForm').addEventListener('submit', async event => {
  event.preventDefault();
  if (!deleting || byId('deleteConfirm').disabled) return;
  const request = deleting;
  byId('deleteConfirm').disabled = true;
  deleteDialog.close();
  try {
    const failures = [];
    for (const batch of request) {
      try {
        await invoke('delete_everywhere', batch);
      } catch (error) {
        const repo = state.repos.find(repo => repo.backendId === batch.id);
        failures.push((repo?.name ?? batch.id) + ' · ' + error);
      }
    }
    if (failures.length) notices.error('未能完成全部删除，请刷新后核对', failures.join('\n'), {blocking:true});
    else toasts.success('已从共享目录删除，其他设备将在同步时处理');
  } finally {
    byId('deleteConfirm').disabled = false;
    await loadFolders().catch(console.error);
  }
});

function openRename(id) {
  const found = findItemAcrossRepos(id);
  if (!found) return;
  renaming = found;
  const dialog = byId('rename-entry');
  byId('renameInput').value = found.item.name;
  dialog.showModal();
  toasts.attachToModal(dialog);
  byId('renameInput').select();
}

byId('renameCancel').addEventListener('click', () => byId('rename-entry').close());
byId('renameForm').addEventListener('submit', async event => {
  event.preventDefault();
  const form = event.currentTarget;
  const save = event.submitter;
  const { repo, item } = renaming;
  const name = byId('renameInput').value.trim();
  if (!name) return;
  save.disabled = true;
  try {
    await invoke('rename_entry', { id: repo.backendId, path: item.path, name });
    form.closest('dialog').close();
    await loadFolders();
  } catch (error) {
    notices.error('重命名失败', error);
  } finally {
    save.disabled = false;
  }
});

async function openLocalFile(id) {
  let found = findItemAcrossRepos(id);
  if (!found || found.item.type !== 'file') return;
  if (found.item.availability !== 'local') {
    await startDownload(id);
    found = findItemAcrossRepos(id);
    if (found?.item.availability !== 'local') return;
  }
  try {
    if (state.server) {
      if (await plugins.openImage(found.repo, found.item)) return;
      toasts.info('正在准备下载：' + found.item.name);
    }
    await invoke('open_file', { id: found.repo.backendId, path: found.item.path });
    if (state.server) toasts.success('已交给浏览器下载：' + found.item.name);
  } catch (error) {
    notices.error('打开文件失败', error, { blocking: true });
  }
}

function setAlwaysOffline(id, enabled = true) {
  return setEntryAvailability(id, enabled ? 'pinned' : 'offline');
}

function renderDownloadChart(drawer) {
  const samples = state.speedHistory;
  const peak = Math.max(0, ...samples.map(sample => sample.speed));
  const limit = Math.max(1024, peak * 1.1);
  const now = transferSampleTime ?? performance.now();
  const points = samples.map(({ time, speed }) => {
    const x = 1000 * (1 - (now - time) / speedWindowMs);
    return [x.toFixed(2), (100 - 100 * speed / limit).toFixed(2)];
  });
  const line = points.length > 1
    ? `<polygon points="${points[0][0]},100 ${points.join(' ')} 1000,100" fill="url(#downloadFill)"/>
       <polyline points="${points.join(' ')}" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round" vector-effect="non-scaling-stroke"/>`
    : '';
  const current = formatBytes(downloadSpeed) + '/s';
  const highest = formatBytes(peak) + '/s';
  drawer.className = 'speed-chart';
  drawer.innerHTML = `
    <div class="speed-caption"><strong>下载速度</strong><b>${current}</b><span>峰值 ${highest}</span></div>
    <div class="speed-axis"><span>${formatBytes(limit)}/s</span><span>${formatBytes(limit / 2)}/s</span><span>0</span></div>
    <svg role="img" aria-label="最近 60 秒下载速度，当前 ${current}，峰值 ${highest}" viewBox="0 0 1000 100" preserveAspectRatio="none">
      <defs><linearGradient id="downloadFill" x1="0" y1="0" x2="0" y2="1">
        <stop offset="0" stop-color="currentColor" stop-opacity=".24"/>
        <stop offset="1" stop-color="currentColor" stop-opacity=".025"/>
      </linearGradient></defs>
      <path d="M0 0H1000 M0 50H1000 M0 100H1000 M250 0V100 M500 0V100 M750 0V100" stroke="currentColor" opacity=".18" vector-effect="non-scaling-stroke"/>
      ${line}
    </svg>
    <div class="speed-time"><span>60 秒前</span><span>30 秒前</span><span>现在</span></div>`;
}

const indexUpdates = new Map();

function indexTasks() {
  const jobs = (transfers.index_tasks ?? []).map(job => {
    const path = job.directory.replace(/^\\\\\?\\/, '');
    const repo = state.repos.find(repo => repo.localPath === path);
    return {...job, id: repo?.backendId, name: repo?.name ?? path.split(/[\\/]/).pop()};
  });
  for (const [id, update] of indexUpdates) {
    if (!jobs.some(job => job.id === id)) jobs.push({id, name:update.name, phase:'等待更新索引'});
  }
  return jobs;
}

function indexTaskRow(job) {
  const line = document.createElement('div');
  line.className = 'py-1 text-xs text-slate-600 dark:text-slate-300';
  const fraction = job.total ? ` · 本批 ${job.done} / ${job.total}（${Math.floor(job.done * 100 / job.total)}%）` : '';
  line.textContent = `${job.name} · ${job.phase}${fraction}`;
  const bar = document.createElement('progress');
  bar.className = 'block mt-1 h-1.5 w-full accent-orange-500';
  bar.setAttribute('aria-label', line.textContent);
  if (job.total) {
    bar.max = job.total;
    bar.value = job.done;
  }
  line.append(bar);
  return line;
}

function renderIndexProgress(tasks = indexTasks()) {
  if (state.settingsScope !== 'repo' || !storageView) return;
  const rebuild = tasks.find(job => job.id === storageView.id && ['重建仓库存储', '重建版本历史'].includes(job.phase));
  if (rebuild) {
    byId('layoutStatus').hidden = false;
    byId('layoutStatus').textContent = '正在' + rebuild.phase + ' · 已校验 ' + rebuild.done + ' / ' + rebuild.total + ' 项';
  }
  const rows = tasks.filter(job => job.id === storageView.id).map(indexTaskRow);
  byId('indexProgress').hidden = !rows.length;
  if (rows.length && byId('storageSaveStatus').textContent === '已更新可用索引。') {
    byId('storageSaveStatus').textContent = '';
  }
  byId('indexProgress').replaceChildren(...rows);
  const pending = indexUpdates.has(storageView.id);
  byId('refreshIndex').textContent = pending ? '后台更新中…' : '更新索引';
  byId('refreshIndex').disabled = pending || !storageView.options || storageView.saving;
}

function renderTransferBar() {
  renderSyncHome();
  const count = transfers.active.length;
  const pending = [...downloads.values()].filter(job => ['waiting', 'queued'].includes(job.phase));
  const waiting = pending.filter(job => job.phase === 'waiting').length;
  const tasks = indexTasks();
  renderIndexProgress(tasks);
  const labels = [tasks.length && tasks.length + ' 项后台索引', count && count + ' 项传输中', waiting && waiting + ' 项等待上线',
    pending.length > waiting && (pending.length - waiting) + ' 项排队中'].filter(Boolean);
  byId('transferStatusIndicator').textContent = labels.length ? labels.join(' · ') :
    (connecting || syncing.size ? '检查同步' : '传输空闲');
  byId('totalDownloadSpeed').textContent = formatBytes(downloadSpeed) + '/s';
  byId('totalUploadSpeed').textContent = formatBytes(uploadSpeed) + '/s';
  byId('activeConnectionCount').textContent = directPeers.size + ' 条直连';
  byId('totalSyncedVolume').textContent = formatBytes(transfers.synced_bytes);
  if (!state.transferDrawerOpen) return;
  const drawer = byId('transferDrawerContent');
  if (state.transferTab === 'overview') return renderDownloadChart(drawer);
  drawer.className = 'space-y-1 text-xs text-slate-500';
  const deviceName = peer => state.repos.flatMap(repo => repo.devices)
    .find(device => device.peerId === peer)?.name ?? peer.slice(0, 8);
  function addStop(line, id) {
    const stop = document.createElement('button');
    stop.textContent = '停止下载';
    stop.className = 'ml-2 text-rose-500';
    stop.addEventListener('click', event => cancelDownload(id, event));
    line.append(stop);
  }
  const rows = transfers.active.map(transfer => {
    const line = document.createElement('div');
    const folder = state.repos.find(repo => repo.backendId === transfer.folder_id);
    const status = [transfer.upload ? '上传' : '下载', folder?.name, deviceName(transfer.peer)].filter(Boolean).join(' · ');
    const progress = transfer.size ? Math.floor(100 * transfer.processed / transfer.size) : 0;
    line.textContent = status + ' · ' + transfer.path + ' · ' + progress + '%';
    line.className = 'break-all';
    if (!transfer.upload && folder) {
      const id = ids.get(folder.id + '/file:' + transfer.path);
      if (id && state.activeDownloads[id]) addStop(line, id);
    }
    return line;
  });
  for (const job of pending) {
    const line = document.createElement('div');
    line.className = 'break-all';
    line.textContent = downloadPhaseLabel(job) + ' · ' + job.repo.name + ' / ' + job.item.path;
    addStop(line, job.id);
    rows.push(line);
  }
  const totals = document.createElement('div');
  totals.textContent = '本次运行实际传输  ↓ ' + formatBytes(transfers.received_bytes) +
    '  ↑ ' + formatBytes(transfers.sent_bytes);
  if (transfers.network) totals.textContent += '  ·  已中继 ' + formatBytes(transfers.network.forwarded);
  rows.unshift(totals);
  const devices = new Map();
  for (const repo of state.repos) {
    for (const d of repo.devices) {
      if (d.local) continue;
      const previous = devices.get(d.id);
      if (!previous || d.direct || (!previous.online && d.online)) devices.set(d.id, d);
    }
  }
  const peers = new Set([...devices.keys(), ...directPeers, ...transfers.active.map(t => t.peer), ...peerRates.keys()]);
  const names = [...devices.values()];
  const rates = [];
  for (const id of peers) {
    const d = devices.get(id);
    const speed = peerRates.get(id);
    const online = d?.online || directPeers.has(id);
    if (!d && !online && !speed && !transfers.active.some(t => t.peer === id)) continue;
    const line = document.createElement('div');
    line.className = 'node-rate';
    const name = d ? deviceLabel(d, names) : id.slice(0, 8);
    line.innerHTML = `<span title="${escapeText(id)}">${escapeText(name)} <small>${online ? '在线' : '未连接'}</small></span>
      <span>↓ 下载 ${formatBytes(speed?.down)}/s</span><span>↑ 上传 ${formatBytes(speed?.up)}/s</span>`;
    rates.push(line);
    for (const route of transfers.network?.routes ?? []) {
      if (route.peer !== id) continue;
      const detail = document.createElement('div');
      const repo = state.repos.find(r => r.shareId === route.share);
      const path = route.path.map(peer => devices.get(peer)?.name || peer.slice(0, 8));
      const mode = route.path.length === 1 ? '直连' : '成员中继';
      detail.textContent = [repo?.name, mode, route.path.length + ' 跳', '约 ' + route.latency_ms + ' ms', '本机 → ' + path.join(' → ')].filter(Boolean).join(' · ');
      detail.title = route.path.join(' → ');
      detail.style.overflowWrap = 'anywhere';
      rates.push(detail);
    }
  }
  rows.splice(1, 0, ...tasks.map(indexTaskRow), ...rates);
  drawer.replaceChildren(...rows);
}

async function sampleTransfers() {
  const next = await invoke('transfer_status');
  const now = performance.now();
  const elapsed = transferSampleTime === null ? 0 : Math.max(1, now - transferSampleTime) / 1000;
  if (elapsed) {
    downloadSpeed = Math.max(0, next.received_bytes - transfers.received_bytes) / elapsed;
    uploadSpeed = Math.max(0, next.sent_bytes - transfers.sent_bytes) / elapsed;
  }
  peerRates.clear();
  for (const [id, total] of Object.entries(next.peers ?? {})) {
    const before = transfers.peers?.[id];
    const down = elapsed ? Math.max(0, total.received - (before?.received ?? 0)) / elapsed : 0;
    const up = elapsed ? Math.max(0, total.sent - (before?.sent ?? 0)) / elapsed : 0;
    if (down || up) peerRates.set(id, { down, up });
  }
  state.speedHistory.push({ time: now, speed: downloadSpeed });
  while (state.speedHistory[0].time < now - speedWindowMs) state.speedHistory.shift();
  const previous = new Map(transfers.active.map(transfer => [transfer.id, transfer]));
  const started = next.active.some(t => !t.upload && !previous.has(t.id));
  const ended = transfers.active.some(t => !t.upload && !next.active.some(current => current.id === t.id));
  const paths = snapshot => JSON.stringify(snapshot.network?.routes.map(r => [r.share, r.path]));
  const changedPaths = paths(next) !== paths(transfers);
  transfers = next;
  if (ended && state.repos.some(repo => collectAllFiles(repo.files).some(item => item.receiving))) {
    await loadFolders().catch(console.error);
  }
  if (started || ended || changedPaths) updateRepositories();
  const active = {};
  for (const [id, job] of downloads) active[id] = downloadState(job);
  if (next.active.some(transfer => !transfer.upload)) {
    for (const repo of state.repos) {
      for (const item of collectAllFiles(repo.files)) {
        if (item.type !== 'file') continue;
        const download = next.active.find(transfer => !transfer.upload &&
          transfer.folder_id === repo.backendId && transfer.hash === item.contentHash && transfer.path === item.path);
        if (!download) continue;
        const old = previous.get(download.id);
        const logical = elapsed && old ? (download.processed - old.processed) / elapsed : 0;
        const speed = elapsed && old ? (download.bytes - old.bytes) / elapsed : 0;
        const name = repo.devices.find(device => device.peerId === download.peer)?.name ?? '共享节点';
        if (active[item.id]?.phase === 'stopping') continue;
        active[item.id] = {
          progress: download.size ? 100 * download.processed / download.size : 0,
          speed, eta: logical > 0 ? Math.ceil((download.size - download.processed) / logical) : null,
          sources: [{ name, speed }],
        };
      }
    }
  }
  const changed = JSON.stringify(active) !== JSON.stringify(state.activeDownloads);
  state.activeDownloads = active;
  transferSampleTime = now;
  if (changed) redraw();
  else renderTransferBar();
}

const lastRuns = new Map();
let statusError = '';
let loadingFolders = true;
let transferError = '';
function renderSyncHome() {
  const empty = !state.repos.length;
  document.body.classList.toggle('no-folders', empty);
  const problem = statusError || transferError;
  byId('syncLoading').hidden = !loadingFolders || !!problem;
  byId('syncWelcome').hidden = loadingFolders || !empty || !!problem;
  byId('syncDashboard').hidden = loadingFolders || empty || !!problem;
  byId('syncProblem').hidden = !problem;
  if (byId('syncProblemText').textContent !== problem) byId('syncProblemText').textContent = problem;
  if (!state.home || problem || loadingFolders) return;
  const jobs = [...downloads.values()];
  const totals = new Map();
  const list = byId('syncFolders');
  const markup = state.repos.map(repo => {
    const run = lastRuns.get(repo.backendId);
    const status = folderStatus(repo, run, transfers.active, jobs, syncing.has(repo.id), networkRestricted);
    totals.set(status.tone, (totals.get(status.tone) || 0) + 1);
    return syncRow(repo, status, run, escapeText, deviceLabel);
  }).join('');
  if (list.panelMarkup === markup) return;
  const expanded = [...list.querySelectorAll('details[open]')].map(el => el.parentElement.dataset.folder);
  const focused = document.activeElement;
  const restore = list.contains?.(focused) && focused.closest('[data-folder]');
  list.innerHTML = list.panelMarkup = markup;
  for (const id of expanded) {
    const details = list.querySelector('[data-folder="' + id + '"] details');
    if (details) details.open = true;
  }
  if (restore) {
    const row = list.querySelector('[data-folder="' + restore.dataset.folder + '"]');
    const action = focused.getAttribute('data-on-click');
    row?.querySelector(action ? '[data-on-click="' + action + '"]' : 'summary')?.focus({preventScroll:true});
  }
  const labels = {issue:'待处理', working:'同步中', waiting:'等待中', paused:'已暂停', ok:'本机已同步'};
  const overview = Object.entries(labels).filter(([key]) => totals.has(key))
    .map(([key,label]) => totals.get(key) + ' 个文件夹' + label).join('  ·  ');
  if (byId('syncOverview').textContent !== overview) byId('syncOverview').textContent = overview;
}
window.renderSyncHome = renderSyncHome;

function showTransfers(id) {
  browseRepo(id);
  setTransferTab('nodes');
}

function connectionSettings() {
  openAppSettings();
  jumpSettings('deviceHeading');
}

async function pollTransfers() {
  if (readingTransfers) return;
  readingTransfers = true;
  try {
    await sampleTransfers();
    if (transferError) {
      transferError = '';
      renderSyncHome();
    }
  } catch (error) {
    transferError = '无法读取传输进度，请检查连接后重试。' + String(error);
    renderSyncHome();
  } finally {
    readingTransfers = false;
  }
}

async function retryStatus() {
  await Promise.allSettled([loadFolders(), pollTransfers()]);
}

async function loadFolders(preferred) {
  const request = ++foldersRequest;
  let result;
  try {
    result = await invoke('list_folders');
  } catch (error) {
    if (request < foldersApplied) return;
    statusError = '无法读取同步文件夹，当前进度未知。请检查设备连接和目录权限。' + String(error);
    renderSyncHome();
    throw error;
  }
  if (request < foldersApplied) return;
  foldersApplied = request;
  loadingFolders = false;
  statusError = '';
  // Clock ticks must not rebuild the file tree, previews or library.
  lastRuns.clear();
  const entries = result.map(({last_run, ...entry}) => {
    lastRuns.set(entry.id, last_run);
    return entry;
  });
  const signature = JSON.stringify(entries);
  if (signature === foldersSignature && !preferred) {
    renderSyncHome();
    // Expiration can change the estimate even without a new topology event.
    if (state.repos.some(repo => repo.devices.some(device =>
      device.online && device.reported && device.reported + 60000 > lastInventoryCheck
      && device.reported + 60000 <= Date.now()))) {
      renderFileTable();
      renderInspector();
    }
    lastInventoryCheck = Date.now();
    return;
  }
  lastInventoryCheck = Date.now();
  folders = entries;
  foldersSignature = signature;
  updateRepositories(preferred);
}

async function submitIpConnect() {
  if (connecting) return;
  const pairing = byId('ipAddressInput').value.trim();
  if (!pairing || pairing !== reviewedCode) return readInvitationMode();
  const target = byId('receivePath');
  if (!target.value.trim()) {
    if (state.android) return notices.error('需要文件夹名称', '请填写接收文件的文件夹名称。');
    if (bridge.server && byId('receiveBrowse').hidden) return notices.error('请填写服务器存放位置', '请使用相对目录。');
    return browsePath(target, byId('receiveBrowse'), byId('connectSubmit'), true);
  }
  const directory = target.value.trim();
  connecting = true;
  byId('ipConnectModal').inert = true;
  byId('connectSubmit').disabled = true;
  byId('receiveBrowse').disabled = true;
  renderTransferBar();
  try {
    const mode = byId('receiveMode').value;
    const choice = storageChoice('receive', directory);
    const id = await invoke('join_share', { pairing, directory, mode, ...choice });
    closeIpConnectModal();
    byId('ipAddressInput').value = '';
    await returnToSync(id);
  } catch (error) {
    if (requestConversion('receive', directory, error)) return;
    if (await offerStaleRemoval(directory, error)) return;
    if (/仓库已添加|共享文件夹已添加/.test(String(error))) { closeIpConnectModal(); await returnToSync(); }
    notices.error('添加文件夹失败', error, { blocking: true });
  } finally {
    connecting = false;
    byId('ipConnectModal').inert = false;
    byId('connectSubmit').disabled = !reviewedCode;
    byId('receiveBrowse').disabled = false;
    renderTransferBar();
  }
}

function nodeInventory(repo) {
  const counts=new Map(repo.devices.map(d=>[d.id,{files:0,unique:0}]));
  for(const file of collectAllFiles(repo.files)){
    if(file.type!=='file') continue;
    for(const id of file.devices||[]){
      const item=counts.get(id);
      if(item){item.files++; if(file.devices.length===1) item.unique++;}
    }
  }
  return counts;
}

function renderNodes(){
  if(state.settingsScope!=='repo') return;
  const repo=state.repos.find(r=>r.id===state.activeRepoId);
  if(!repo) return;
  const list=byId('nodeList'), counts=nodeInventory(repo);
  const online=repo.devices.filter(d=>d.online).length;
  byId('nodeCount').textContent=repo.devices.length+' 台设备 · '+online+' 在线 · '+(repo.devices.length-online)+' 离线';
  const expanded=new Set(Array.from(list.children||[]).filter(row=>row.firstChild?.open).map(row=>row.dataset.device));
  list.replaceChildren();
  for(const d of repo.devices){
    const row=document.createElement('div'), detail=document.createElement('details');
    row.className='setting-row';row.dataset.device=d.id;
    detail.open=expanded.has(d.id);
    const heading=document.createElement('summary'), info=document.createElement('small');
    const {files,unique}=counts.get(d.id);
    const transfer=transfers.active.some(t=>t.folder_id===repo.shareId && t.peer===d.id);
    const connection=d.local?'本机':d.online?d.direct?'直连':'间接连接':'离线';
    heading.textContent=d.name+' · '+connection+(d.online?' · 在线':'')+' · '+files+' 个文件';
    info.className='break-all select-text';
    info.style.whiteSpace='pre-line';
    info.textContent=['设备 ID · '+d.id,'当前清单仅此节点持有 '+unique+' 个文件',
      d.reported?'清单更新 · '+new Date(d.reported).toLocaleString():'清单更新时间未知',
      d.online?'当前在线':'最后在线时间未知',d.local?'本机路径 · '+repo.localPath:'连接地址未知',
      repo.paused?'仓库已暂停':transfer?'正在传输':'同步进度未知'].join('\n');
    detail.append(heading,info);row.append(detail);
    if(!d.local && !d.online && d.peerId){
      const remove=document.createElement('button');
      remove.type='button';remove.className='settings-button';remove.textContent='移除设备';
      remove.addEventListener('click',()=>askForgetPeer(repo.id,d.peerId));
      row.append(remove);
    }
    list.append(row);
  }
}

function askForgetPeer(id, device) {
  const repo = state.repos.find(item => item.id === id);
  const peer = repo?.devices.find(item => item.peerId === device);
  if (!peer || peer.local || peer.online) return;
  const dialog = byId('forgetPeerDialog');
  const confirm = byId('forgetPeerConfirm');
  byId('forgetPeerName').textContent = repo.name + ' · ' + peer.name;
  byId('forgetPeerId').textContent = device;
  const unique=nodeInventory(repo).get(peer.id)?.unique;
  byId('forgetRisk').textContent='按当前清单，仅该设备持有 '+unique+' 个文件。离线清单可能过期，无法确认未上报的数据。';
  byId('forgetPeerTime').textContent = peer.reported ? '上次清单更新：' + new Date(peer.reported).toLocaleString() : '';
  confirm.onclick = async () => {
    if (confirm.disabled) return;
    const current = state.repos.find(item => item.id === id)?.devices.find(item => item.peerId === device);
    if (!current || current.online) {
      dialog.close();
      notices.error('无法移除设备', current ? '设备已重新上线。' : '设备列表已更新。');
      return;
    }
    confirm.disabled = true;
    try {
      await invoke('forget_peer', { id: repo.backendId, device });
      dialog.close();
      await loadFolders().catch(error => notices.error('刷新设备列表失败', error));
      toasts.success('已从本机的此共享中移除离线设备');
    } catch (error) {
      dialog.close();
      notices.error('移除设备失败', error);
    } finally {
      confirm.disabled = false;
    }
  };
  dialog.showModal();
}

async function removePending(id) {
  closeRepoMenus();
  const repo = state.repos.find(item => item.id === id);
  if (!repo?.pending) return;
  try {
    await invoke('stop_share', { id: repo.backendId, pendingOnly: true });
    await loadFolders();
    toasts.success('已移除等待中的文件夹，本地文件已保留');
  } catch (error) {
    notices.error('移除失败', error);
  }
}

const pauseRequests = new Set();
async function toggleSyncPause(id = state.activeRepoId) {
  closeRepoMenus();
  const repo = state.repos.find(item => item.id === id);
  if (!repo || pauseRequests.has(id)) return;
  const paused = !repo.paused;
  pauseRequests.add(id);
  if (getActiveRepo().id === id) byId('pauseSync').disabled = true;
  try {
    await invoke('set_sync_paused', { id: repo.backendId, paused });
    await loadFolders();
    toasts.success(repo.name + (paused ? ' 已暂停同步' : ' 已恢复同步'));
  } catch (error) {
    notices.error(paused ? '暂停同步失败' : '恢复同步失败', error);
  } finally {
    pauseRequests.delete(id);
    if (getActiveRepo().id === id) renderRepoSettings();
  }
}

async function forceSync(id = state.activeRepoId) {
  closeRepoMenus();
  const repo = state.repos.find(item => item.id === id);
  if (!repo || repo.pending || repo.paused || syncing.has(id)) return false;
  syncing.add(id);
  renderTransferBar();
  try {
    const report = await invoke('sync_folder', { id: repo.backendId });
    await loadFolders();
    if (report.peers && (!report.peers.succeeded || report.peers.succeeded < report.peers.attempted)) {
      const { succeeded, attempted } = report.peers;
      toasts.warn(succeeded ? '部分对端未响应，已查询 ' + succeeded + '/' + attempted + ' 台设备' :
        (attempted ? '对端均未响应' : '暂无可查询的对端') + '，仅使用本地索引');
      return false;
    }
    toasts.success(repo.syncMode === 'selective' ? '已重新检查文件索引' :
      '已检查同步，共 ' + report.files + ' 个文件');
    return true;
  } catch (error) {
    notices.error('同步失败', error, { blocking: true });
    return false;
  } finally {
    syncing.delete(id);
    renderTransferBar();
  }
}

const windowsStorage = !bridge.server && /^Win/.test(globalThis.navigator?.platform);
function clearConversion(scope) {
  const notice = byId(scope + 'BlockNotice');
  notice.hidden = true;
  delete notice.dataset.directory;
  byId(scope + 'BlockConsent').checked = false;
}

for (const scope of ['create', 'receive']) {
  byId(scope + 'Mode').addEventListener('change', () => updateSetupHint(scope));
  byId(scope + 'Storage').addEventListener('change', () => {
    clearConversion(scope);
    updateSetupHint(scope);
  });
  byId(scope === 'create' ? 'newRepoPathInput' : 'receivePath').addEventListener('input', () => clearConversion(scope));
}

function updateSetupHint(scope) {
  const blocks = byId(scope + 'Storage').value === 'blocks';
  byId(scope + 'StorageLabel').textContent = blocks ? '分块存储' : '普通文件';
  const selective = byId(scope + 'Mode').value === 'selective';
  byId(scope + 'Warning').textContent = (selective
    ? '先同步文件列表，需要时再下载。' + (blocks ? '' : '用文件管理器删除只影响本机。')
    : '自动下载全部文件，请预留足够空间。' + (blocks ? '' : '在此文件夹中删除文件也会同步到其他设备。'))
    + (selective || blocks ? '在 RustSync 中选择“在所有设备中删除”会同步删除。' : '');
}

function resetStorageChoice(scope) {
  byId(scope + 'StorageRow').open = false;
  byId(scope + 'StorageRow').hidden = !windowsStorage && !bridge.server;
  if (bridge.server) {
    byId(scope + 'StorageInfo').textContent = '分块仓库可通过 WebDAV 访问，无需挂载目录。切换存储类型需要重建仓库。';
  }
  byId(scope + 'Storage').value = 'files';
  updateSetupHint(scope);
  clearConversion(scope);
}

function storageChoice(scope, directory) {
  if (!windowsStorage && !bridge.server) return {};
  if (byId(scope + 'Storage').value !== 'blocks') return { storage: 'files' };
  const notice = byId(scope + 'BlockNotice');
  if (notice.dataset.directory !== directory) return { storage: 'blocks' };
  if (!byId(scope + 'BlockConsent').checked) {
    byId(scope + 'StorageRow').open = true;
    throw new Error('请先阅读并确认原文件转换提示。');
  }
  return { storage: 'blocks', confirmed: true };
}

function requestConversion(scope, directory, error) {
  if (String(error?.message ?? error).trim() !== 'BLOCK_CONVERSION_REQUIRED') return false;
  const input = byId(scope === 'create' ? 'newRepoPathInput' : 'receivePath');
  if (input.value.trim() !== directory || byId(scope + 'Storage').value !== 'blocks') return true;
  const notice = byId(scope + 'BlockNotice');
  byId(scope + 'StorageRow').open = true;
  notice.dataset.directory = directory;
  notice.hidden = false;
  const consent = byId(scope + 'BlockConsent');
  consent.checked = false;
  consent.focus?.();
  return true;
}

function openAddRepoModal() {
  closeRepoMenus();
  byId('share-setup-form').reset();
  if (state.android) describeLocation(byId('newRepoPathInput'), false);
  resetStorageChoice('create');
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

function renderListener() {
  if (!network.bind) return;
  const status = byId('listenStatus');
  status.textContent = network.actual ? '监听中' : '未监听';
  status.dataset.active = String(Boolean(network.actual));
  const { address, port } = socketParts(network.actual ?? '');
  for (const [id, actual, input] of [
    ['activeListenAddress', address, listenAddressInput],
    ['activeListenPort', port, listenPortInput],
  ]) {
    const hint = byId(id);
    hint.hidden = !actual || actual === input.value;
    hint.textContent = hint.hidden ? '' : '当前生效：' + actual;
  }
}

listenAddressInput.addEventListener('input', validateListenAddress);
for (const input of [listenAddressInput, listenPortInput]) input.addEventListener('input', renderListener);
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
  const initializing = !network.bind;
  network = await invoke('network_settings');
  if (initializing && state.settingsScope === 'app') fillNetworkFields();
  renderListener();
}

function fillNetworkFields() {
  const { address, port } = socketParts(network.bind);
  listenAddressInput.value = address;
  listenAddressInput.setCustomValidity('');
  listenPortInput.value = port;
  byId('predefinedHostsInput').value = network.hosts.join('\n');
  byId('deviceNameInput').value = network.name;
  byId('relayEnabled').checked = network.relay !== false;
  byId('relayLimit').value = network.relay_kib ?? 0;
}

let navigationRequest = 0;

function confirmRemoval(title, paths, warning, action, run) {
  const dialog = byId('removalDialog');
  if (dialog.open) return;
  const cancel = byId('removalCancel'), confirm = byId('removalConfirm');
  byId('removalHeading').textContent = title;
  byId('removalPaths').textContent = paths.join('\n');
  byId('removalWarning').textContent = warning;
  confirm.textContent = action;
  cancel.disabled = confirm.disabled = false;
  cancel.onclick = () => dialog.close();
  dialog.oncancel = event => { if (confirm.disabled) event.preventDefault(); };
  confirm.onclick = async () => {
    if (!dialog.open || confirm.disabled) return;
    cancel.disabled = confirm.disabled = true;
    confirm.textContent = '正在处理…';
    try {
      await run();
      dialog.close();
    } catch (error) {
      dialog.close();
      notices.error(action + '失败', String(error), {blocking:true});
    }
  };
  dialog.showModal();
}

function askForgetStale([id, directory]) {
  confirmRemoval('解除失效的同步登记？', [directory],
    '此目录缺少原仓库记录。解除后将清除本机的旧同步配置和服务设置，保留现有文件，不影响其他设备。若准备恢复原仓库，请取消并先恢复备份。' + (windowsStorage ? '资源管理器中的旧导航项请在导航栏设置中单独核对。' : ''),
    '解除登记', async () => {
      await invoke('forget_stale', {id, directory, confirmed:true});
      byId('staleRows').textContent = '';
      if (windowsStorage && state.settingsScope === 'app') void loadNavigation();
      toasts.success('已解除登记，请重新创建或加入同步文件夹。');
    });
}

async function offerStaleRemoval(directory, error) {
  if (!/同步目录不能重叠|共享文件夹已添加/.test(String(error?.message ?? error))) return false;
  try {
    const entries = await invoke('stale_folders');
    // The daemon resolves relative names against its selected disk. Match
    // only the exact root reported by the backend, never a basename alone.
    const match = entries.find(([,path]) => path === directory ||
      String(error?.message ?? error).endsWith('冲突目录为「' + path + '」。'));
    if (!match) return false;
    askForgetStale(match);
    return true;
  } catch {
    return false;
  }
}

byId('checkStale').onclick = async () => {
  const button = byId('checkStale'), rows = byId('staleRows');
  button.disabled = true;
  rows.textContent = '';
  try {
    const entries = await invoke('stale_folders');
    if (!entries.length) rows.textContent = '未发现可解除的失效登记。请确认存储权限和目录是否可用。';
    for (const entry of entries) {
      const row = document.createElement('div'), path = document.createElement('span');
      row.className = 'setting-row';
      path.className = 'break-all';
      path.textContent = entry[1];
      const remove = document.createElement('button');
      remove.type = 'button';
      remove.className = 'settings-button';
      remove.textContent = '解除登记';
      remove.onclick = () => askForgetStale(entry);
      row.append(path, remove);
      rows.append(row);
    }
  } catch (error) {
    notices.error('检查失效登记失败', error);
  } finally {
    button.disabled = false;
  }
};

function askDeleteRepository(repoId = state.activeRepoId) {
  closeRepoMenus();
  const repo = state.repos.find(item => item.id === repoId);
  if (!repo || repo.pending) return;
  const {backendId:id, directory, localPath, name} = repo;
  confirmRemoval('删除本机仓库「' + name + '」？', [localPath],
    '将停止本机同步和共享，移除本机注册并永久删除 .RustSync 中的历史版本、快照、备份、回收站和缓存。普通文件会保留，本机已有的分块文件将还原到原目录，请预留磁盘空间。仅在线文件不会下载，其他设备不受影响。此操作无法撤销。',
    '确认删除本机仓库', async () => {
      if (!state.repos.some(item => item.backendId === id && item.directory === directory && !item.pending))
        throw new Error('仓库已变化，请刷新后重试。');
      try {
        await invoke('delete_repository', {id, directory, confirmed:true});
      } finally {
        await loadFolders().catch(error => notices.error('刷新仓库列表失败', error));
      }
      toasts.success('已删除本机仓库，普通文件已保留');
    });
}

let navigationWrites = Promise.resolve();
let loginRequest = 0;
async function loginSetting(enabled) {
  const request = ++loginRequest;
  const input = byId('loginStart');
  input.disabled = true;
  try {
    const value = await invoke('login_start', {enabled:enabled ?? null});
    if (request !== loginRequest) return;
    input.checked = value;
    byId('loginHint').textContent = '静默进入托盘，按原设置同步。单击托盘图标恢复窗口。';
  } catch (error) {
    if (request !== loginRequest) return;
    if (enabled != null) input.checked = !enabled;
    byId('loginHint').textContent = String(error);
  } finally {
    if (request !== loginRequest) return;
    // Keep the setting recoverable when registry access is denied or a stale
    // RustSync Run entry points at another installation.
    input.disabled = false;
    input.onchange = () => loginSetting(input.checked);
  }
}
async function loadNavigation(view = null) {
  if (!view) {
    byId('loginJump').hidden = byId('loginSection').hidden = false;
    void loginSetting();
  }
  const request = ++navigationRequest;
  const current = () => request === navigationRequest &&
    (view ? storageView === view && state.settingsScope === 'repo' : state.settingsScope === 'app');
  byId('repoNavigationRow').hidden = true;
  byId('navigationJump').hidden = byId('navigationSection').hidden = true;
  try {
    await navigationWrites;
    if (!current()) return;
    const rows = await invoke('navigation_entries');
    if (!current()) return;
    const controls = new Map();
    const otherButtons = [byId('refreshRoots')];
    byId('refreshRoots').onclick = () => loadNavigation();
    const managed = rows.filter(row => !row.unmanaged);
    const buttons = [byId('showRoots'), byId('hideRoots')];
    const matches = (row, value) => (row.preferred_visible ?? row.visible) === value &&
      (row.visible == null || row.visible === value) && !row.error;
    function refresh(busy) {
      for (const button of otherButtons) button.disabled = busy;
      for (const [row, input] of controls) {
        input.checked = row.preferred_visible ?? row.visible ?? false;
        input.disabled = busy || !!row.unmanaged;
      }
      buttons.forEach((button, index) => {
        button.disabled = busy || managed.every(row => matches(row, index === 0));
      });
    }
    async function apply(targets, visible) {
      if (!current()) return;
      const errors = [];
      refresh(true);
      navigationWrites = navigationWrites.then(async () => {
        for (const row of targets) {
          if (row.unmanaged || matches(row, visible)) continue;
          try {
            await invoke('set_navigation', {id: row.id, visible});
          } catch (error) { errors.push(row.path + ' · ' + error); }
        }
      });
      await navigationWrites;
      if (current()) await loadNavigation(view);
      if (errors.length) notices.error('部分导航栏设置未能保存', errors.join('\n'));
    }
    function askUnregister(targets) {
      if (!current() || !targets.length) return;
      confirmRemoval('注销 ' + targets.length + ' 个 Windows 同步根？', targets.map(row => row.path),
        '将从资源管理器和 Windows 中移除这些注册。普通文件和已完整下载的文件会保留，仅在线或未完整下载的占位文件将被移除。其他设备不受影响。',
        '确认注销', async () => {
          if (!current()) throw new Error('入口列表已变化，请刷新后重试。');
          refresh(true);
          const errors = [];
          navigationWrites = navigationWrites.then(async () => {
            for (const {id,path,missing} of targets) {
              try { await invoke('unregister_navigation', {id,path,missing}); }
              catch (error) { errors.push(path + ' · ' + error); }
            }
          });
          await navigationWrites;
          if (current()) await loadNavigation();
          if (errors.length) throw new Error(errors.join('\n'));
        });
    }
    function detail(row) {
      if (row.unmanaged) {
        const visibility = row.visible == null ? '无导航栏入口' : row.visible ? '已显示' : '已隐藏';
        return visibility + ' · ' + (row.error || (row.missing ? '目录已失效' : '未连接'));
      }
      if (row.error) return row.error;
      if (row.visible == null) return '暂未检测到可用的导航栏入口，连接或刷新后将重新检查';
      if (row.preferred_visible != null && row.visible !== row.preferred_visible)
        return '实际已' + (row.visible ? '显示' : '隐藏') + '，开关表示保存的偏好';
      return '';
    }
    function bind(row, input) {
      controls.set(row, input);
      input.onchange = () => apply([row], input.checked);
    }
    if (view) {
      const row = managed.find(item => item.id === view.id);
      if (!row) return;
      byId('repoNavigationDetail').textContent = detail(row) || '隐藏入口后仍可从原路径按需访问文件。';
      bind(row, byId('repoNavigation'));
      byId('repoNavigationRow').hidden = false;
    } else {
      const list = byId('navigationList'), other = byId('otherRootList');
      list.replaceChildren();
      other.replaceChildren();
      for (const row of rows) {
        const label = document.createElement(row.unmanaged ? 'div' : 'label');
        label.className = 'setting-toggle';
        const title = document.createElement('span');
        title.className = 'min-w-0 break-all';
        title.textContent = state.repos.find(repo => repo.backendId === row.id)?.name || row.path.split(/[\\/]/).pop();
        const path = document.createElement('small');
        path.textContent = [row.path, detail(row)].filter(Boolean).join(' · ');
        title.append(path);
        if (row.unmanaged) {
          label.className = 'setting-toggle flex-wrap';
          title.className += ' flex-1 basis-48';
          label.append(title);
          if (row.visible != null && !row.error && !row.missing) {
            const button = document.createElement('button');
            button.type = 'button';
            button.className = 'settings-button shrink-0';
            button.textContent = row.visible ? '移出导航栏' : '恢复显示';
            otherButtons.push(button);
            button.onclick = async () => {
              if (!current() || button.disabled) return;
              refresh(true);
              navigationWrites = navigationWrites.then(async () => {
                try {
                  await invoke('set_other_navigation', {id: row.id, path: row.path, visible: !row.visible});
                } catch (error) {
                  notices.error('无法修改旧入口', row.path + ' · ' + error);
                }
              });
              await navigationWrites;
              if (current()) await loadNavigation();
            };
            label.append(button);
          }
          if (row.removable && !row.error) {
            const remove = document.createElement('button');
            remove.type = 'button';
            remove.className = 'settings-button shrink-0 text-rose-700 dark:text-rose-300';
            remove.textContent = '注销同步根';
            remove.onclick = () => askUnregister([row]);
            otherButtons.push(remove);
            label.append(remove);
          }
          other.append(label);
          continue;
        }
        const input = document.createElement('input');
        input.type = 'checkbox';
        input.className = 'switch';
        input.setAttribute('role', 'switch');
        bind(row, input);
        label.append(title, input);
        list.append(label);
      }
      if (!managed.length) list.textContent = '暂无仓库';
      byId('otherRoots').hidden = !other.childElementCount;
      const missing = rows.filter(row => row.unmanaged && row.missing && row.removable && !row.error);
      const clean = byId('cleanMissingRoots');
      clean.hidden = !missing.length;
      clean.textContent = '清理失效注册（' + missing.length + '）';
      clean.onclick = () => askUnregister(missing);
      otherButtons.push(clean);
      buttons.forEach((button, index) => { button.onclick = () => apply(managed, index === 0); });
      byId('navigationJump').hidden = byId('navigationSection').hidden = false;
    }
    refresh(false);
  } catch (error) {
    if (current()) notices.error('无法读取资源管理器导航栏设置', error);
  }
}

function openAppSettings() {
  releaseComparison();
  fillNetworkFields();
  renderListener();
  showSettings('app');
  if (state.android) refreshPermissions();
  if (windowsStorage) void loadNavigation();
}

// save_device writes the entire record. A relay toggle must not submit other drafts.
byId('relayEnabled').addEventListener('change', async (event) => {
  const toggle = event.target;
  const save = byId('saveDevice');
  const relay = toggle.checked;
  toggle.disabled = save.disabled = true;
  try {
    const saved = await invoke('network_settings');
    await invoke('save_device', {
      name: saved.name, hosts: saved.hosts, relay, relayKib: saved.relay_kib ?? 0,
    });
    network.relay = toggle.checked = relay;
    toasts.success(relay ? '已开启中继' : '已关闭中继');
  } catch (error) {
    toggle.checked = network.relay !== false;
    notices.error('保存中继设置失败', error);
  } finally {
    toggle.disabled = save.disabled = false;
  }
});

byId('deviceSettingsForm').addEventListener('submit', async (event) => {
  event.preventDefault();
  const save = event.submitter;
  byId('relayEnabled').disabled = save.disabled = true;
  try {
    const hosts = [...new Set(byId('predefinedHostsInput').value.split(/\r?\n/).map(line => line.trim()).filter(Boolean))];
    const relayKib = Number(byId('relayLimit').value);
    if (!Number.isInteger(relayKib) || relayKib < 0 || relayKib > 4294967295) throw new Error('请输入有效的中继带宽上限');
    await invoke('save_device', { name: byId('deviceNameInput').value, hosts, relay: byId('relayEnabled').checked, relayKib });
    await loadNetwork();
    byId('predefinedHostsInput').value = network.hosts.join('\n');
    byId('deviceNameInput').value = network.name;
    byId('relayEnabled').checked = network.relay !== false;
    byId('relayLimit').value = network.relay_kib ?? 0;
    updateRepositories();
    toasts.success('已保存设备设置');
  } catch (error) {
    notices.error('保存设备设置失败', error);
  } finally {
    byId('relayEnabled').disabled = save.disabled = false;
  }
});

async function copySetting(id, label) {
  const element = byId(id);
  const text = element.textContent;
  if (!text || text === '—') return;
  try {
    await navigator.clipboard.writeText(text);
    toasts.success('已复制' + label);
  } catch {
    const range = document.createRange();
    range.selectNodeContents(element);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    toasts.info('已选中' + label + '，请手动复制');
  }
}

byId('copyNodeId').addEventListener('click', () => copySetting('localNodeId', '本机节点 ID'));
byId('copyRepoId').addEventListener('click', () => copySetting('settingsPeerAddress', '仓库 ID'));
byId('repoPathAction').addEventListener('click', async () => {
  if (state.server || state.android || storageView?.options?.kind === 'blocks') return copySetting('settingsRepoPath', '保存路径');
  try {
    await invoke('reveal_entry', { id: getActiveRepo().backendId, path: '', folder: true });
  } catch (error) {
    notices.error('打开目录失败', error);
  }
});

const storageFields = ['idleDays', 'autoRelease', 'storeThumbnails', 'storeMetadata', 'generateForPeers', 'indexQuality', 'historyLimit', 'historyDays'].map(byId);
let storageView;

const layoutNames = { files: '普通文件', blocks: '分块存储' };
const layoutKind = options => options.kind || 'files';

function displayHistoryMethod(options) {
  byId('historyMethod').textContent = options.history_limit === 0 ? '当前仅保留最新版。增加下方保留数量即可自动记录历史。' : options.block_store
    ? '自动记录文件版本，仅保存有变化的分块。'
    : '自动保存完整副本，文件名添加时间戳后缀，例如 报告_20261214_153000.docx。';
}

function renderExplorerMode(options, explorer) {
  const kind = layoutKind(options);
  const packed = kind === 'blocks';
  const automatic = explorer?.automatic ?? kind === 'files';
  byId('explorerEnable').hidden = !!explorer?.path || automatic || !!options.rebuilding;
  byId('explorerDisable').hidden = automatic || !explorer?.path || !explorer.connected || !!options.rebuilding;
  byId('explorerForget').hidden = automatic || !explorer?.path || explorer.connected !== false || !!options.rebuilding;
  byId('explorerAccess').textContent = packed ? (explorer?.path ? '可编辑' : '可选') : automatic ? '自动连接' : '只读';
  byId('explorerEnable').textContent = packed ? '选择挂载目录' : '选择空目录';
  byId('explorerDisable').textContent = packed ? '取消挂载' : '关闭独立目录';
  byId('explorerTitle').textContent = packed ? '分块仓库挂载目录' : automatic ? '工作目录云文件' : '独立浏览目录';
  byId('explorerHint').textContent = explorer?.cleanup_pending
    ? '存储已转换为普通文件，旧挂载清理尚未完成。请关闭旧目录。无法重连时可仅解除本机配置。'
    : packed
    ? explorer?.path
      ? '可直接编辑、新建、改名或移动文件和文件夹。删除或移出后，请在 RustSync 核对。释放空间只清理挂载缓存。'
      : '未挂载也可同步。需要在资源管理器中访问文件时，请选择独立的本地空目录。'
    : automatic
      ? getActiveRepo().syncMode === 'full'
        ? '全量同步已开启。在资源管理器中删除工作目录内的文件会同步到所有设备。请先备份重要文件。'
        : '在资源管理器中删除已同步文件后，本机转为仅在线，其他设备保留文件。打开或预览云文件时按需读取，也可重新下载或固定。在 RustSync 内从共享目录删除会同步到其他设备。'
      : '关闭独立目录后，RustSync 会自动在原工作目录启用云文件。';
}

function displayLayout(options) {
  const kind = layoutKind(options);
  const packed = kind === 'blocks';
  byId('repoPathAction').textContent = state.server || state.android || packed ? '复制路径' : '打开目录';
  byId('storageAdvanced').hidden = byId('layoutPanel').hidden = !options.supports_blocks;
  if (options.rebuilding) byId('storageAdvanced').open = true;
  byId('repoStorageKind').value = options.rebuilding || kind;
  displayHistoryMethod(options);
  renderExplorerMode(options, storageView?.explorer);
  byId('layoutStatus').hidden = true;
  showLayoutWarning(options);
}

function showLayoutWarning(options) {
  const target = byId('repoStorageKind').value;
  byId('layoutConfirm').hidden = !options.rebuilding && target === layoutKind(options);
  byId('layoutCancel').hidden = !!options.rebuilding;
  byId('layoutApply').textContent = options.rebuilding ? '继续重建' : '确认重建';
  byId('layoutHeading').textContent = (options.rebuilding ? '重建尚未完成，继续转换为' : '从' + layoutNames[layoutKind(options)] + '切换为') + layoutNames[target];
  byId('layoutWarning').textContent = '大型仓库可能需要数小时。请先备份并完成同步，为文件、版本历史和临时副本预留足够空间，可能需要原数据的数倍。重建期间暂停同步，请勿编辑文件、移动目录或退出应用。已有历史也将转换，版本仍可恢复。' +
    (state.server ? (target === 'blocks' ? '转换后将移除已验证的工作文件，可通过 WebDAV 访问。' : '将还原本地文件。') :
      target === 'blocks' ? '转换后将移除已验证的工作文件。可稍后在文件夹设置中选择挂载目录。' :
      '将还原本地文件并断开分块挂载，原挂载目录可能保留下载副本。');
}
byId('repoStorageKind').addEventListener('change', () => showLayoutWarning(storageView.options));
byId('layoutCancel').addEventListener('click', () => displayLayout(storageView.options));
byId('layoutApply').addEventListener('click', async () => {
  const view = storageView;
  if (!view?.options || view.saving) return;
  const target = byId('repoStorageKind').value;
  if (!view.options.rebuilding && target === layoutKind(view.options)) return;
  setStorageBusy(true);
  const status = byId('layoutStatus');
  try {
    status.hidden = false;
    status.textContent = '正在校验并重建仓库，请勿关闭应用…';
    await invoke('rebuild_storage', { id: view.id, target, confirmed: true });
    toasts.success('本机存储已切换为' + layoutNames[target]);
    await loadFolders();
  } catch (error) {
    notices.error(String(error).includes('存储已转换为普通文件') ? '存储已转换，旧挂载待清理' : '无法完成存储重建', error, { blocking: true });
  } finally {
    if (storageView === view) {
      try {
        view.options = await invoke('storage_options', { id: view.id });
        if (storageView === view) {
          displayStorageOptions(view.options);
          if (windowsStorage && state.settingsScope === 'repo') {
            void loadNavigation(view);
            void explorerAction(view);
          }
        }
      } catch (error) {
        if (storageView === view) notices.error('请重新打开文件夹设置检查存储状态', error);
      } finally {
        if (storageView === view) setStorageBusy(false);
      }
    }
  }
});

function renderReleaseSettings() {
  const full = getActiveRepo().syncMode === 'full';
  byId('autoReleaseRow').hidden = full;
  byId('idleDaysRow').hidden = full || !byId('autoRelease').checked;
}

function displayStorageOptions(options) {
  displayLayout(options);
  byId('historyLimit').value = options.history_limit ?? 5;
  byId('historyDays').value = options.history_days ?? 0;
  byId('historyDaysRow').hidden = Number(byId('historyLimit').value) === 0;
  byId('retentionConfirm').hidden = true;
  byId('historyRow').hidden = false;
  byId('autoRelease').checked = options.idle_days > 0;
  renderReleaseSettings();
  byId('idleDays').value = options.idle_days || 30;
  byId('storeThumbnails').checked = options.thumbnails;
  byId('indexQuality').value = options.quality ?? 'standard';
  byId('storeMetadata').checked = options.metadata;
  byId('generateForPeers').checked = options.generate_for_peers ?? false;
}

function setStorageBusy(busy) {
  const pending = Boolean(storageView.options?.rebuilding);
  for (const field of storageFields) field.disabled = busy || pending;
  byId('repoStorageKind').disabled = busy || pending;
  byId('layoutApply').disabled = byId('layoutCancel').disabled = busy;
  storageView.saving = busy;
  renderIndexProgress();
}

async function readIndexSizes(view) {
  const request = ++view.sizesRequest;
  try {
    const [metadata, thumbnails] = await invoke('index_sizes', { id: view.id });
    if (storageView !== view || request !== view.sizesRequest) return;
    byId('indexTotalSizeLabel').textContent = formatBytes(metadata + thumbnails);
    byId('indexMetaSizeText').textContent = formatBytes(metadata);
    byId('indexThumbSizeText').textContent = formatBytes(thumbnails);
  } catch (error) {
    if (storageView === view && request === view.sizesRequest) notices.error('读取本地索引大小失败', error);
  }
}

function reviewFile(id, path, anchor, compare) {
  return openReview({ id, path, anchor, compare, invoke, formatBytes, canExport: canExport(),
    onChange() {
      if (storageView?.id === id && !byId('historyPanel').hidden) void showHistory(storageView);
      void loadFolders().catch(error => notices.error('刷新文件列表失败', error));
    }
  });
}

function openFileHistory(id, compare = false) {
  const found = findItemAcrossRepos(id);
  if (found?.item.type === 'file') return reviewFile(found.repo.backendId, found.item.path, null, compare);
}

const servicePanels = [webdavPanel({ byId, document, navigator, notices, toasts, copySetting }), sftpPanel({byId, notices})];
const plugins = pluginManager({
  async downloadFile(repo,file) {
    const current=()=>findItemAcrossRepos(file.id);
    const found=current();
    if(!found || found.repo.backendId!==repo.backendId || found.item.contentHash!==file.contentHash)
      throw Error('文件已变化，请刷新列表');
    if(found.repo.paused)throw Error('请先恢复仓库同步');
    if(found.item.availability!=='local')await enqueueDownloads([found]);
    if(current()?.item.availability==='local')return true;
    if(state.activeDownloads[file.id])return false;
    throw Error('暂时无法下载，请检查文件副本和传输记录');
  },
  async createFolder(id,directory,name) {
    await invoke('create_repo_directory',{id,directory,name});
    await loadFolders();
  },
  cardBlob, native: !bridge.server,
  byId, document, invoke, state, panels: servicePanels, closeDrawers, files: collectAllFiles, formatBytes,
  serviceChanged() {
    if(state.settingsScope==='repo') {
      window.clearServiceSettings();
      void loadServices(storageView);
    }
  },
  async configure(id, panel) {
    await openRepoSettings(id);
    if (state.settingsScope === 'repo' && state.activeRepoId === id) {
      if (panel) await panel.configure();
      else jumpSettings('repoPlugins');
    }
  },
});
window.refreshPluginLinks = plugins.links;
let serviceRequest = 0;
window.clearServiceSettings = () => {
  serviceRequest++;
  for (const panel of servicePanels) panel.clear();
};

async function loadServices(view) {
  const request = serviceRequest;
  try {
    const catalog = await invoke('service_plugins',{id:view.id});
    if (request !== serviceRequest || storageView !== view) return;
    for (const panel of servicePanels) {
      if (catalog?.some(plugin => plugin.id === panel.id && plugin.api_version === panel.apiVersion)) {
        panel.show(async change => {
          const status=await invoke('service_command', { id: view.id, plugin: panel.id, change });
          if(status && storageView===view && request===serviceRequest) plugins.serviceStatus(panel.id,view.id,status);
          return status;
        });
      }
    }
  } catch (error) {
    if (request === serviceRequest && storageView === view) notices.error('读取服务插件失败', error);
  }
}

async function openRepoSettings(repoId, historyPath = null) {
  const repo = state.repos.find(item => item.id === repoId);
  if (!repo) return;
  closeRepoMenus();
  selectRepo(repoId);
  byId('storageAdvanced').open = false;
  releaseComparison();
  const view = storageView = { id: repo.backendId, sizesRequest: 0, historyPath };
  window.clearServiceSettings();
  byId('snapshotPanel').hidden = true;
  byId('snapshotItems').replaceChildren();
  for (const id of snapshotControls) byId(id).disabled = false;
  byId('historyPanel').hidden = true;
  byId('historyPrev').hidden = byId('historyNext').hidden = true;
  byId('showHistory').textContent = historyPath ? '查看全部版本' : '查看版本';
  byId('verifyPanel').hidden = true;
  byId('verifyBlocks').disabled = false;
  byId('historyItems').replaceChildren();
  renderRepoSettings();
  showSettings('repo');
  if (windowsStorage) void loadNavigation(view);
  renderNodes();
  plugins.links();
  byId('explorerPanel').hidden = byId('explorerConfirm').hidden = true;
  if (windowsStorage) void explorerAction(view);
  for (const id of ['indexTotalSizeLabel', 'indexMetaSizeText', 'indexThumbSizeText']) byId(id).textContent = '—';
  setStorageBusy(true);
  displayStorageOptions({ idle_days: 0, thumbnails: false, metadata: false });
  byId('storageSaveStatus').textContent = '正在读取设置…';
  const history = historyPath ? showHistory(view) : null;
  try {
    const [options] = await Promise.all([invoke('storage_options', { id: view.id }), readIndexSizes(view), loadServices(view)]);
    if (storageView !== view) return;
    view.options = { ...view.options, ...options };
    displayStorageOptions(options);
    renderRepoSettings();
    setStorageBusy(false);
    byId('storageSaveStatus').textContent = '';
  } catch (error) {
    if (storageView !== view) return;
    byId('storageSaveStatus').textContent = '无法读取设置，请重新打开文件夹设置。';
    notices.error('读取存储设置失败', error);
  }
  if (history) {
    await history;
    if (storageView === view && state.settingsScope === 'repo') {
      byId('historyPanel').scrollIntoView?.({ block: 'center' });
    }
  }
}

async function explorerAction(view, action = 'status') {
  const current = () => storageView === view && state.settingsScope === 'repo';
  if (!current()) return;
  if (view.explorerBusy) {
    if (action === 'status') view.reloadExplorer = true;
    return;
  }
  clearTimeout(view.explorerTimer);
  view.explorerBusy = true;
  let failed = false;
  const changesRoot = ['enable', 'disable', 'forget', 'refresh'].includes(action);
  const panel = byId('explorerPanel');
  const buttons = panel.querySelectorAll('button');
  for (const button of buttons) button.disabled = true;
  try {
    let directory;
    if (action === 'enable') {
      directory = await invoke('choose_folder', { receiving: false, explorer: true });
      if (!directory || !current()) return;
    }
    const result = await invoke('explorer_view', { id: view.id, action, directory });
    if (!current()) return;
    const previous = view.explorer;
    view.explorer = result;
    const rootChanged = previous && (previous.path !== result.path || previous.connected !== result.connected);
    renderExplorerMode(view.options || {}, result);
    panel.hidden = false;
    byId('explorerDetails').hidden = !result.path;
    const cache = Number(result.cache_bytes || 0);
    byId('explorerCache').hidden = !result.path && cache < 65536;
    byId('explorerCacheSize').textContent = cache >= 1048576
      ? (cache / 1048576).toFixed(1) + ' MiB' : Math.ceil(cache / 1024) + ' KiB';
    byId('explorerClear').hidden = cache < 65536;
    if (rootChanged || !result.path || result.automatic || changesRoot) byId('explorerConfirm').hidden = true;
    byId('explorerPath').textContent = result.path ?? '';
    byId('explorerRefresh').textContent = result.connected ? '刷新' : '重连';
    byId('explorerStatus').textContent = result.paused ? '已暂停同步' : result.error ||
      (!result.connected ? '未连接，请重连' : result.busy ? '正在更新…' : '已连接 · ' + result.count + ' 个文件');
    if (rootChanged || changesRoot || view.reloadNavigation) {
      view.reloadNavigation = false;
      await loadNavigation(view);
    }
  } catch (error) {
    failed = true;
    if (current()) {
      notices.error('资源管理器按需浏览操作失败', error);
      if (changesRoot) {
        view.reloadExplorer = true;
        view.reloadNavigation = true;
        byId('explorerConfirm').hidden = true;
      } else if (action === 'status') {
        byId('explorerStatus').textContent = '状态暂不可用，稍后重试';
        byId('explorerDisable').hidden = byId('explorerForget').hidden = true;
        byId('explorerConfirm').hidden = true;
      }
    }
  } finally {
    view.explorerBusy = false;
    if (current()) {
      for (const button of buttons) button.disabled = false;
      const reload = view.reloadExplorer;
      view.reloadExplorer = false;
      if (reload && !(failed && action === 'status')) {
        await explorerAction(view);
      } else if (failed || view.explorer?.path) {
        view.explorerTimer = setTimeout(() => void explorerAction(view), !failed && view.explorer?.busy ? 1200 : 6000);
      }
    }
  }
}

for (const [button, action] of [['Enable', 'enable'], ['Open', 'open'], ['Refresh', 'refresh'], ['Clear', 'clear_cache']]) {
  byId('explorer' + button).addEventListener('click', () => void explorerAction(storageView, action));
}
for (const [button, action] of [['Disable', 'disable'], ['Forget', 'forget']]) {
  byId('explorer' + button).addEventListener('click', () => {
    const view = storageView;
    byId('explorerCloseHint').hidden = action === 'forget';
    byId('explorerForgetHint').hidden = action !== 'forget';
    const packed = view.options?.kind === 'blocks';
    byId('explorerCloseHint').textContent = packed
      ? '取消挂载会先保存本机编辑，再移除仅在线占位文件。已完整下载的文件会保留，仓库继续同步。'
      : '关闭后将移除仅在线占位文件，保留已完整下载的文件。原工作目录和其他设备不受影响。';
    byId('explorerRemove').textContent = action === 'forget' ? '确认解除配置' : packed ? '确认取消挂载' : '确认关闭';
    byId('explorerRemove').onclick = () => explorerAction(view, action);
    byId('explorerConfirm').hidden = false;
  });
}
byId('explorerCancel').addEventListener('click', () => { byId('explorerConfirm').hidden = true; });

function renderRepoSettings() {
  const repo = getActiveRepo();
  if (!repo.id) return;
  byId('settingsRepoName').textContent = repo.name;
  byId('pauseSync').textContent = repo.paused ? '恢复同步' : '暂停同步';
  byId('pauseSync').disabled = pauseRequests.has(repo.id);
  byId('pauseHint').textContent = repo.paused
    ? '已暂停。可继续编辑本机文件，恢复后再同步。未下载的云文件暂时无法读取。'
    : '暂停后保留仓库和本机文件。已开始的传输可能会先完成。';
  byId('forceSyncNow').disabled = repo.paused;
  byId('explorerRefresh').hidden = repo.paused;
  const images = collectAllFiles(repo.files).filter(item => /^(jpe?g|jfif|png|gif|webp|bmp|ico|tiff?|qoi|pnm|ppm|pgm|pbm|pam)$/.test(item.ext));
  const previews = images.filter(item => item.hasPreview).length;
  const sizes = images.filter(item => item.meta['图片分辨率']).length;
  const coverageText = `共 ${images.length} 张图片，已缓存 ${previews} 张缩略图、${sizes} 条尺寸记录。`;
  const remote = images.filter(item => item.availability === 'cloud');
  const ready = remote.filter(item => item.hasPreview).length;
  byId('thumbCoverage').hidden = !remote.length || storageView?.id !== repo.backendId || !storageView.options?.thumbnails;
  if (!byId('thumbCoverage').hidden) {
    byId('thumbBar').max = remote.length;
    byId('thumbBar').value = ready;
    byId('thumbStatus').textContent = `未下载图片的缩略图已缓存 ${ready} / ${remote.length}（${Math.floor(100 * ready / remote.length)}%）` +
      (ready === remote.length ? '' : `，还缺 ${remote.length - ready} 张`);
  }
  if (byId('indexCoverage').textContent !== coverageText) {
    byId('indexCoverage').textContent = coverageText;
    if (storageView?.id === repo.backendId && storageView.options && !storageView.saving) {
      void readIndexSizes(storageView);
    }
  }
  byId('settingsRepoPath').textContent = repo.localPath;
  byId('settingsPeerAddress').textContent = repo.pairing || '—';
  renderReleaseSettings();
  if (storageView?.id === repo.backendId && storageView.options && windowsStorage)
    renderExplorerMode(storageView.options, storageView.explorer);
  if (!byId('repoSyncMode').disabled) byId('repoSyncMode').value = repo.syncMode ?? 'full';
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

byId('repoSyncMode').addEventListener('change', async event => {
  const input = event.target;
  const repo = getActiveRepo();
  const mode = input.value;
  if (!repo.id || mode === repo.syncMode) return;
  async function apply() {
    if (getActiveRepo().backendId !== repo.backendId || getActiveRepo().directory !== repo.directory)
      throw new Error('文件夹已变化，请重新选择。');
    input.disabled = true;
    try {
      await invoke('set_sync_mode', { id: repo.backendId, mode });
      await loadFolders();
    } finally {
      input.disabled = false;
      renderRepoSettings();
    }
  }
  if (mode === 'full') {
    input.value = repo.syncMode;
    return confirmRemoval('改为全量同步？', [repo.localPath],
      '将下载全部文件，不能单独释放本机副本。在普通文件夹中删除文件会同步到其他设备。请先检查空间并备份重要文件。',
      '切换到全量同步', apply);
  }
  try { await apply(); }
  catch (error) { notices.error('保存同步方式失败', error); }
});

function openReceiveDialog() {
  if (state.android) void refreshNetworkPermission();
  const path = byId('receivePath');
  path.value = '';
  byId('ipAddressInput').value = '';
  if (bridge.server) {
    const disk = path.parentElement.previousElementSibling;
    if (disk?.tagName === 'SELECT') disk.selectedIndex = 0;
    path.dispatchEvent(new Event('input'));
  }
  if (state.android) describeLocation(path, true);
  void readInvitationMode();
  openIpConnectModal();
  toasts.attachToModal(byId('ipConnectModal'));
}

function shareIdentity(id) {
  return '共享标识 ' + id.slice(0, 6) + ' · ' + id.slice(-6);
}

async function readInvitationMode() {
  const request = ++invitationRequest;
  const pairing = byId('ipAddressInput').value.trim();
  const info = byId('invitationInfo');
  if (reviewedCode && pairing !== reviewedCode) {
    const path = byId('receivePath');
    path.value = '';
    if (bridge.server) path.dispatchEvent(new Event('input'));
    if (state.android) describeLocation(path, true);
  }
  reviewedCode = '';
  byId('connectSubmit').disabled = true;
  byId('receiveOptions').hidden = true;
  byId('receiveMode').value = 'full';
  resetStorageChoice('receive');
  info.hidden = !pairing;
  if (!pairing) return;
  info.dataset.error = 'true';
  if (!pairing.startsWith('RS4-')) {
    info.textContent = '请重新复制以 RS4- 开头的完整共享码。';
    return;
  }
  info.textContent = '正在核对共享码…';
  try {
    const [id, mode] = await invoke('invitation_preview', { pairing });
    if (request !== invitationRequest || pairing !== byId('ipAddressInput').value.trim()) return;
    byId('receiveMode').value = mode ?? 'full';
    updateSetupHint('receive');
    info.dataset.error = 'false';
    info.textContent = shareIdentity(id) + ' · ' + (mode === 'selective' ? '按需下载' : '全量同步')
      + '。请核对两端标识，加入后仍需在线设备授权。';
    reviewedCode = pairing;
    byId('receiveOptions').hidden = false;
    byId('connectSubmit').disabled = false;
  } catch (error) {
    if (request === invitationRequest) info.textContent = '无法核对共享码。' + (error?.message ?? error);
  }
}

byId('ipAddressInput').addEventListener('input', readInvitationMode);
byId('ipConnectModal').addEventListener('cancel', event => {
  if (connecting || byId('receiveBrowse').disabled) event.preventDefault();
});
byId('ipConnectModal').addEventListener('close', () => {
  invitationRequest++;
  reviewedCode = '';
  byId('ipAddressInput').value = '';
});

async function refreshIndex(view = storageView) {
  if (!view?.options) return;
  const id = view.id;
  const existing = indexUpdates.get(id);
  if (existing) {
    existing.repeat = true;
    return;
  }
  const job = {name: state.repos.find(r => r.backendId === id)?.name, repeat: false};
  indexUpdates.set(id, job);
  if (storageView?.id === id) byId('storageSaveStatus').textContent = '已在后台更新索引，可继续使用其他功能。';
  renderTransferBar();
  const finished = new bridge.Channel();
  const complete = async error => {
    if (indexUpdates.get(id) !== job) return;
    indexUpdates.delete(id);
    if (job.repeat) return refreshIndex(view);
    renderTransferBar();
    if (storageView?.id === id) {
      byId('storageSaveStatus').textContent = error ? '索引更新失败，请检查连接后重试。' : '已更新可用索引。';
      void readIndexSizes(storageView);
    }
    if (error) notices.error(`${job.name} 更新索引失败`, error);
    else {
      revokePreviews();
      for (const url of cardCache.values()) URL.revokeObjectURL(url);
      cardCache.clear();
    }
    await loadFolders().catch(console.error);
  };
  finished.onmessage = complete;
  try {
    await invoke('refresh_index_only', { id, finished });
  } catch (error) {
    await complete(error);
  }
}

byId('refreshIndex').addEventListener('click', () => refreshIndex());

byId('verifyBlocks').addEventListener('click', async () => {
  const view = storageView;
  const button = byId('verifyBlocks');
  if (!view || button.disabled) return;
  const status = byId('verifyStatus');
  button.disabled = true;
  byId('verifyPanel').hidden = false;
  byId('verifyIssues').replaceChildren();
  status.textContent = '正在校验本机副本、数据块和版本清单…';
  try {
    const report = await invoke('verify_local_blocks', { id: view.id });
    if (storageView !== view) return;
    const summary = report.versions + ' 个版本，' + (report.objects ? report.objects + ' 个快照或回收站对象，' : '') + report.blocks + ' 个数据块';
    status.textContent = report.damaged ? summary + '，发现 ' + report.damaged + ' 个异常版本'
      : report.versions || report.objects ? '校验通过，' + summary : '尚无本机版本。';
    if (report.orphan_blocks) status.textContent += ' · ' + report.orphan_blocks + ' 个无引用块';
    if (report.damaged > report.issues.length) status.textContent += ' · 仅列出前 ' + report.issues.length + ' 项';
    byId('verifyIssues').replaceChildren(...report.issues.map(message => {
      const item = document.createElement('li');
      item.textContent = message;
      return item;
    }));
  } catch (error) {
    if (storageView === view) status.textContent = '未能完成检查，' + String(error);
  } finally {
    if (storageView === view) button.disabled = false;
  }
});

const snapshotControls = ['snapshotCreate', 'snapshotTrash', 'snapshotList', 'snapshotPrev', 'snapshotNext'];

function snapshotButton(text, onClick) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'settings-button';
  button.textContent = text;
  button.addEventListener('click', onClick);
  return button;
}

async function showSnapshotFiles(view, item, cursors = []) {
  if (view !== storageView || view.snapshotBusy) return;
  view.snapshotBusy = true;
  const box = byId('snapshotItems');
  const status = byId('snapshotStatus');
  byId('snapshotPrev').hidden = byId('snapshotNext').hidden = true;
  const back = snapshotButton('返回快照', () => showSnapshots(view, false, view.snapshotPage.cursors));
  box.replaceChildren(back);
  status.textContent = '正在读取快照清单…';
  try {
    const entries = await invoke('snapshot_entries', { id: view.id, snapshot: item.id, after: cursors.at(-1) ?? null });
    if (storageView !== view) return;
    status.textContent = `快照 #${item.id} · ${item.files} 个文件 · 第 ${cursors.length + 1} 页`;
    box.scrollTop = 0;
    for (const entry of entries.slice(0, 50)) box.append(snapshotRow(view, item, entry));
    if (cursors.length) box.append(snapshotButton('上一页', () => showSnapshotFiles(view, item, cursors.slice(0, -1))));
    if (entries.length > 50) box.append(snapshotButton('下一页', () => showSnapshotFiles(view, item, [...cursors, entries[49].path])));
  } catch (error) {
    if (storageView === view) status.textContent = '读取快照清单失败，' + String(error);
  } finally {
    view.snapshotBusy = false;
  }
}

function releaseComparison(view = storageView) {
  const generation = view?.comparison;
  if (!generation) return;
  view.comparison = null;
  void invoke('comparison_page', { id: view.id, generation, offset: null }).catch(console.error);
}
window.releaseSnapshotComparison = releaseComparison;

function comparisonTarget(view, item, base) {
  const row = document.createElement('div');
  row.className = 'setting-row flex-wrap';
  const label = document.createElement('span');
  label.textContent = `快照 #${item.id} · ${new Date(item.created_ms).toLocaleString()} · ${item.files} 个文件`;
  row.append(label);
  if (item.id === base) row.append(snapshotButton('取消选择', () => showSnapshots(view, false)));
  else row.append(snapshotButton('与此快照比较', () => showComparison(view, base, item.id)));
  return row;
}

function differenceRow(view, base, target, change) {
  const missing = target === null ? '本机缺少' : '已移除';
  const kind = change.before === null ? '新增' : change.after === null ? missing : '已修改';
  const size = value => value === null ? '无' : formatBytes(value);
  const description = `${kind} · ${change.path} · ${size(change.before)} → ${size(change.after)}`;
  const source = change.before === null ? target : base;
  if (source !== null) {
    return snapshotRow(view, { id: source, trash: false }, {
      path: change.path, description: description + ` · 操作来源 #${source}`,
    });
  }
  const label = document.createElement('div');
  label.className = 'setting-row break-all';
  label.textContent = description;
  return label;
}

async function showComparison(view, base, target, offset = 0, generation = null) {
  if (view !== storageView || view.snapshotBusy) return;
  const status = byId('snapshotStatus');
  const box = byId('snapshotItems');
  view.snapshotBusy = true;
  for (const id of snapshotControls) byId(id).disabled = true;
  byId('snapshotPrev').hidden = byId('snapshotNext').hidden = true;
  box.replaceChildren();
  status.textContent = target === null && !generation
    ? '正在读取并校验本机工作目录，文件较多时可能需要几分钟…' : '正在比较快照…';
  const current = () => view === storageView && state.settingsScope === 'repo';
  try {
    let page;
    if (generation === null) {
      const result = await invoke('compare_snapshots', { id: view.id, base, target });
      page = result.page;
      generation = result.generation;
      if (page.more) view.comparison = generation;
    } else {
      page = await invoke('comparison_page', { id: view.id, generation, offset });
    }
    if (!current()) return releaseComparison(view);
    const { added, removed, modified, unchanged } = page.summary;
    const dest = target === null ? '本机工作目录' : '快照 #' + target;
    status.textContent = `快照 #${base} → ${dest} · 新增 ${added} · 修改 ${modified} · ${target === null ? '本机缺少' : '移除'} ${removed} · 未变 ${unchanged}`;
    if (target === null) status.textContent += '。只比较本机已下载的文件，缺少不代表远端已删除。';
    if (added + modified + removed === 0) status.textContent += ' 文件内容一致。';
    else status.textContent += ` 第 ${offset / 50 + 1} 页`;
    box.scrollTop = 0;
    for (const change of page.items) box.append(differenceRow(view, base, target, change));
    if (offset > 0) box.append(snapshotButton('上一页', () => showComparison(view, base, target, offset - 50, generation)));
    if (page.more) box.append(snapshotButton('下一页', () => showComparison(view, base, target, offset + 50, generation)));
  } catch (error) {
    if (current()) status.textContent = '比较失败，' + String(error);
  } finally {
    view.snapshotBusy = false;
    if (view === storageView) {
      for (const id of snapshotControls) byId(id).disabled = false;
      box.append(snapshotButton('返回快照', () => showSnapshots(view, false, view.snapshotPage.cursors)));
    }
  }
}

function snapshotRow(view, item, entry = null) {
  const row = document.createElement('div');
  row.className = 'setting-row flex-wrap';
  const label = document.createElement('span');
  label.className = 'break-all';
  if (entry) {
    label.textContent = entry.description ?? (entry.path + ' · ' + formatBytes(entry.size));
    if (entry.hash) label.title = entry.hash;
  } else {
    const title = item.trash ? `#${item.id} · ${item.first_path}` : `快照 #${item.id} · ${item.files} 个文件`;
    label.textContent = title + ' · ' + new Date(item.created_ms).toLocaleString() + ' · ' + formatBytes(item.bytes);
  }
  row.append(label);
  if (item.pending) {
    label.textContent += ' · 删除中断，暂存文件待核验';
    row.append(snapshotButton('保全暂存文件', () => showSnapshots(view, true, [], { action: 'rescue', snapshot: item.id })));
  }
  for (const [action, text, confirm] of [['recover', '恢复副本', '确认恢复并同步'], ['remove', '删除', '确认永久删除']]) {
    if ((entry || item.pending) && action === 'remove') continue;
    const button = snapshotButton(text, () => {
      if (button.textContent === confirm) return showSnapshots(view, item.trash, [], { action, snapshot: item.id, selection: entry?.path });
      button.textContent = confirm;
      button.addEventListener('blur', () => { button.textContent = text; }, { once: true });
    });
    row.append(button);
  }
  if (canExport()) row.append(snapshotButton('导出到仓库外', () =>
    showSnapshots(view, item.trash, view.snapshotPage.cursors, { action: 'export', snapshot: item.id, selection: entry?.path })));
  if (!entry && !item.trash) {
    row.append(snapshotButton('比较', () => showSnapshots(view, false, view.snapshotPage.cursors, { base: item.id })));
    row.append(snapshotButton('浏览文件', () => showSnapshotFiles(view, item)));
  }
  return row;
}

async function showSnapshots(view, trash, cursors = [], options = {}) {
  const { action = null, snapshot = null, selection = null, base = null } = options;
  if (!view || view !== storageView || view.snapshotBusy) return;
  releaseComparison(view);
  view.snapshotBusy = true;
  const status = byId('snapshotStatus');
  const title = trash ? '本机回收站' : '本机快照';
  const items = byId('snapshotItems');
  byId('snapshotPanel').hidden = false;
  for (const id of snapshotControls) byId(id).disabled = true;
  byId('snapshotPrev').hidden = byId('snapshotNext').hidden = true;
  items.replaceChildren();
  status.textContent = action ? '正在处理，请勿关闭应用…' : '正在读取' + title + '…';
  let result = '';
  try {
    if (action) {
      result = action === 'export'
        ? await invoke('export_snapshot', { id: view.id, snapshot, selection })
        : await invoke('change_snapshot', { id: view.id, action, snapshot, selection });
      if (view !== storageView) return;
      if (result) toasts.success(result);
    }
    const page = await invoke('local_snapshots', { id: view.id, trash, before: cursors.at(-1) ?? null });
    if (view !== storageView) return;
    view.snapshotPage = { trash, cursors, next: page.next_before, base };
    byId('snapshotPrev').hidden = !cursors.length;
    byId('snapshotNext').hidden = !page.next_before;
    items.scrollTop = 0;
    if (base !== null) {
      status.textContent = `基准快照 #${base} · 选择另一份快照，或比较本机目录中的所有普通文件。`;
      items.append(snapshotButton('与本机目录比较', () => showComparison(view, base, null)));
      for (const item of page.items) items.append(comparisonTarget(view, item, base));
      return;
    }
    items.replaceChildren(...page.items.map(item => snapshotRow(view, item)));
    status.textContent = [result, title, page.items.length ? `第 ${cursors.length + 1} 页` : '暂无记录'].filter(Boolean).join(' · ');
  } catch (error) {
    if (storageView === view) status.textContent = (result ? result + ' 刷新列表失败，' : title + '操作失败，') + String(error);
  } finally {
    view.snapshotBusy = false;
    if (storageView === view) for (const id of snapshotControls) byId(id).disabled = false;
  }
}

byId('snapshotCreate').addEventListener('click', () => showSnapshots(storageView, false, [], { action: 'create' }));
byId('snapshotList').addEventListener('click', () => showSnapshots(storageView, false));
byId('snapshotTrash').addEventListener('click', () => showSnapshots(storageView, true));
byId('snapshotPrev').addEventListener('click', () => {
  const page = storageView?.snapshotPage;
  if (page?.cursors.length) return showSnapshots(storageView, page.trash, page.cursors.slice(0, -1), { base: page.base });
});
byId('snapshotNext').addEventListener('click', () => {
  const page = storageView?.snapshotPage;
  if (page?.next) return showSnapshots(storageView, page.trash, [...page.cursors, page.next], { base: page.base });
});

async function showHistory(view, action = 'list', version = null, cursors = [], expected = null) {
  if (!view || view.readingHistory || storageView !== view) return;
  view.readingHistory = true;
  const stats = byId('historyStats');
  byId('historyPanel').hidden = false;
  stats.textContent = '正在读取本机版本…';
  try {
    const before = cursors.at(-1);
    const path = view.historyPath;
    const data = await invoke('local_versions', {
      id: view.id, action, version, ...(before ? { before } : {}), ...(path ? { path } : {}),
      ...(expected ? { expected } : {}),
    });
    if (storageView !== view) return;
    if (action === 'copy') {
      stats.textContent = '已恢复到 ' + data + '，下一轮同步将添加此副本。';
      return;
    }
    const rows = data.versions.filter(v => !v.current);
    view.historyCursors = cursors;
    view.nextBefore = data.next_before;
    byId('historyPrev').hidden = !cursors.length;
    byId('historyNext').hidden = !data.next_before;
    byId('historyItems').scrollTop = 0;
    stats.textContent = (action === 'restore' ? '已恢复，下一轮同步将提交变更。' : '') +
      (path ? '本机文件 ' + path : '本机版本数据 ' + formatBytes(data.stored_bytes) + ' / 原始内容 ' + formatBytes(data.logical_bytes)) +
      (data.history_count || rows.length ? ' · 共 ' + (data.history_count ?? rows.length) + ' 个历史版本 · 第 ' + (cursors.length + 1) + ' 页' : ' · 暂无历史版本');
    if (path && !data.history_count && !rows.length) stats.textContent += '。更早或已删除的记录可在全部版本中查找。';
    byId('historyItems').replaceChildren(...rows.map(v => {
      const row = document.createElement('div');
      row.className = 'setting-row';
      const label = document.createElement('span');
      label.className = 'break-all';
      label.textContent = v.path + ' · ' + new Date(v.recorded_ms).toLocaleString() + ' · ' + formatBytes(v.size);
      row.append(label);
      for (const [op, name] of [['restore', '恢复'], ['copy', '恢复副本'], ['remove', '删除']]) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'settings-button';
        button.textContent = name;
        button.addEventListener('click', () => {
          if (button.textContent === name) {
            button.textContent = { restore: '确认覆盖本机文件', copy: '确认新建同步副本', remove: '确认删除此版本' }[op];
            button.addEventListener('blur', () => { button.textContent = name; }, { once: true });
          } else {
            button.textContent = name;
            return showHistory(view, op, v.id, [], op === 'restore' ? v.path : null);
          }
        });
        row.append(button);
      }
      const preview = document.createElement('button');
      preview.type = 'button';
      preview.className = 'settings-button';
      preview.textContent = '预览与比较';
      preview.addEventListener('click', () => reviewFile(view.id, v.path, v.id, false));
      row.append(preview);
      return row;
    }));
  } catch (error) {
    if (storageView === view) stats.textContent = '本机版本操作失败，' + String(error);
  } finally { view.readingHistory = false; }
}
byId('showHistory').addEventListener('click', () => {
  const view = storageView;
  if (!view || view.readingHistory) return;
  view.historyPath = null;
  byId('showHistory').textContent = '查看版本';
  return showHistory(view);
});
byId('historyPrev').addEventListener('click', () => {
  const view = storageView;
  if (view?.historyCursors?.length) return showHistory(view, 'list', null, view.historyCursors.slice(0, -1));
});
byId('historyNext').addEventListener('click', () => {
  const view = storageView;
  if (view?.nextBefore) return showHistory(view, 'list', null, [...view.historyCursors, view.nextBefore]);
});

byId('retentionCancel').addEventListener('click', () => {
  if (!storageView?.pendingOptions) return;
  storageView.pendingOptions = null;
  displayStorageOptions(storageView.options);
  setStorageBusy(false);
});
byId('retentionApply').addEventListener('click', () => {
  const view = storageView;
  if (!view?.pendingOptions) return;
  const options = view.pendingOptions;
  view.pendingOptions = null;
  byId('retentionConfirm').hidden = true;
  return saveStorage(view, options);
});

for (const field of storageFields) {
  field.addEventListener('change', async () => {
    const view = storageView;
    if (!view?.options || field.disabled) return;
    const days = byId('idleDays');
    const autoRelease = byId('autoRelease').checked;
    renderReleaseSettings();
    if (autoRelease && !days.reportValidity()) {
      displayStorageOptions(view.options);
      return;
    }
    const blocks = Boolean(view.options.block_store);
    byId('historyDaysRow').hidden = Number(byId('historyLimit').value) === 0;
    if ((!byId('historyLimit').reportValidity() || !byId('historyDays').reportValidity())) {
      displayStorageOptions(view.options);
      return;
    }
    const options = {
      block_store: blocks,
      history_limit: Number(byId('historyLimit').value),
      history_days: Number(byId('historyDays').value),
      quality: byId('indexQuality').value,
      idle_days: autoRelease ? Number(days.value) : 0,
      thumbnails: byId('storeThumbnails').checked,
      metadata: byId('storeMetadata').checked,
      generate_for_peers: byId('generateForPeers').checked,
    };
    const oldDays = view.options.history_days || Infinity;
    if ((options.history_limit < view.options.history_limit ||
        (options.history_limit > 0 && (options.history_days || Infinity) < oldDays))) {
      view.pendingOptions = options;
      setStorageBusy(true);
      byId('retentionConfirm').hidden = false;
      return;
    }
    return saveStorage(view, options);
  });
}

async function saveStorage(view, options) {
  const enabledIndex = (options.thumbnails && (!view.options.thumbnails || options.quality !== (view.options.quality ?? 'standard')))
    || (options.metadata && !view.options.metadata);
  setStorageBusy(true);
  try {
    await invoke('save_storage_options', { id: view.id, options });
  } catch (error) {
    if (storageView !== view) return;
    displayStorageOptions(view.options);
    byId('storageSaveStatus').textContent = '未能保存，已恢复原设置。';
    notices.error('保存文件夹设置失败', error);
    return;
  } finally {
    if (storageView === view) setStorageBusy(false);
  }
  if (storageView !== view) return;
  view.options = { ...view.options, ...options };
  displayHistoryMethod(view.options);
  renderRepoSettings();
  byId('storageSaveStatus').textContent = '已保存设置。';
  if (!byId('historyPanel').hidden) await showHistory(view);
  if (enabledIndex) return refreshIndex(view);
  await Promise.all([loadFolders().catch(error => notices.error('刷新文件列表失败', error)), readIndexSizes(view)]);
}

async function returnToSync(id) {
  showSyncHome();
  await loadFolders(id).catch(() => {}); // Registration already succeeded, don't submit it again.
  if (!id) return;
  const repo = state.repos.find(item => item.backendId === id);
  if (repo) byId('syncFolders').querySelector('[data-folder="' + repo.id + '"]')?.scrollIntoView?.({block:'nearest'});
  return repo;
}

function openShareDialog(id = state.activeRepoId, created = false) {
  const repo = state.repos.find(item => item.id === id);
  if (!repo) return;
  closeRepoMenus();
  sharingRepo = repo.backendId;
  const dialog = byId('share-options');
  byId('share-options-title').textContent = created ? '已创建共享，邀请另一台设备' : '分享文件夹';
  byId('share-options-name').textContent = repo.name;
  byId('permanentOptions').open = false;
  byId('shareIdentity').textContent = shareIdentity(repo.backendId);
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
      const heading = (kind === 'permanent' ? '永久共享码' : '临时共享码 · 15 分钟') + ' · ' + shareIdentity(id);
      notices.dialog({ heading, message: code, qr: true, tone: 'success', copy: code, copyLabel: '复制共享码', button: '完成' });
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
    if (directory) {
      input.value = directory;
      clearConversion(receiving ? 'receive' : 'create');
      if (state.android) describeLocation(input, receiving);
    }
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
  if (!directory && state.android) return notices.error('需要文件夹名称', '请输入文件夹名称。');
  if (!directory) return notices.error('请选择本地文件夹', '请输入本地文件夹的完整路径。');
  starting = true;
  shareBrowse.disabled = true;
  shareStart.disabled = true;
  byId('share-back').disabled = true;
  try {
    const choice = storageChoice('create', directory);
    if (choice.storage === 'blocks') shareStart.textContent = '正在建立分块仓库…';
    const id = await invoke('start_share', { directory, mode: byId('createMode').value, ...choice });
    setup.close();
    const repo = await returnToSync(id);
    if (repo) openShareDialog(repo.id, true);
  } catch (error) {
    if (requestConversion('create', directory, error)) return;
    if (await offerStaleRemoval(directory, error)) return;
    if (String(error).includes('仓库已添加')) { setup.close(); await loadFolders(); }
    notices.error('创建同步文件夹失败', error, { blocking: true });
  } finally {
    starting = false;
    shareStart.textContent = '创建共享';
    shareBrowse.disabled = false;
    shareStart.disabled = false;
    byId('share-back').disabled = false;
  }
});

byId('deleteRepository').addEventListener('click', () => askDeleteRepository());
byId('stopActivePeer').addEventListener('click', () => {
  const repo = getActiveRepo();
  if (!repo.id || repo.pending) return;
  confirmRemoval('停止这台设备的同步？', [repo.localPath],
    '将移除本机同步登记和此文件夹的服务与插件设置。保留本机文件和历史，其他设备不受影响。仅在线文件不会下载。如需临时中断，请改用“暂停同步”。',
    '停止本机同步', async () => {
      if (!state.repos.some(r => r.backendId === repo.backendId && r.directory === repo.directory && !r.pending))
        throw new Error('文件夹已变化，请重新选择。');
      await invoke('stop_share', { id: repo.backendId });
      await returnToSync();
    });
});

const actions = {
  pluginFolderActions:plugins.folderActions,
  openPluginFolder(plugin,id){
    const found=findItemAcrossRepos(id);
    if(found?.item.type==='folder')return plugins.openFolder(plugin,found.repo,found.item);
  },
  showTransfers, connectionSettings, manageNetwork, retryStatus, startDownload, batchDownloadSelected, freeLocalSpace, setEntryAvailability, setRepoAvailability, revealEntry, openRename, openDelete, openFileHistory, showEntryProperties, submitIpConnect, renderTransferBar, openLocalFile, setAlwaysOffline,
  openAddRepoModal, openReceiveDialog, openAppSettings, openRepoSettings, openShareDialog, forceSync, toggleSyncPause, removePending, askForgetPeer, askDeleteRepository,
  cancelDownload, stopFolderDownloads,
  batchPinSelected,
};
Object.assign(window, actions);

const layoutActions = new Set(`showSyncHome batchFreeSelected browseRepo clearSearch clearSelection
  closeContextMenu closeDrawers closeFilterPopover closeIpConnectModal closeSettings handleRowClick handleRowDblClick
  handleSearchInput openCardDirectory openContextMenu openIpConnectModal resetAllFilters
  sortColumn setDeviceFilter setReplicaOp setReplicaValue setSortBy setSortOrder setStatusFilter setTransferTab
  toggleAlwaysOffline toggleFilterPopover toggleFolderExpand toggleLeftSidebar toggleRepoDevices toggleRightSidebar
  openCoverage refreshCoverage inspectCoverage changeCopyGoal coveragePage locateCopy
  jumpSettings cycleTheme toggleTheme toggleTransferDrawer toggleUnavailableFilter setFileView toggleSelection`.split(/\s+/));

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

function describeLocation(input, receiving) {
  const hint = byId(receiving ? 'receiveLocation' : 'shareLocation');
  hint.hidden = false;
  const value = input.value?.trim();
  hint.textContent = value?.startsWith('/')
    ? '手机存储 · ' + value + (receiving ? '' : '。此目录内的文件将参与同步。')
    : '输入名称使用应用内目录，卸载时会删除本机副本。也可选择手机文件夹。';
}

let permissionRequest = 0;
let storageGranted;
async function refreshStoragePermission(manage = false) {
  const request = ++permissionRequest;
  const button = byId('managePermission');
  const status = byId('permissionStatus');
  const help = byId('permissionHelp');
  button.disabled = true;
  try {
    const { supported, granted } = await invoke('storage_permission', { manage });
    if (request !== permissionRequest) return;
    button.hidden = !supported;
    button.textContent = granted ? '管理权限' : '前往设置';
    status.textContent = !supported ? '不支持' : granted ? '已授权' : '未授权';
    help.textContent = !supported ? '手机文件夹需要 Android 11 或更高版本。可使用应用内文件夹。'
      : granted ? '已允许访问共享存储。仅同步你选择并确认的文件夹。'
        : '同步手机文件夹需要此权限。授权范围覆盖共享存储，应用内文件夹无需授权。';
    const previous = storageGranted;
    storageGranted = granted;
    if (previous && !granted) notices.error('存储权限已撤销', '请在「软件设置 → 应用权限」重新授权，恢复手机文件夹同步。');
    if (previous === false && granted) await loadFolders();
  } catch (error) {
    if (request !== permissionRequest) return;
    status.textContent = '检查失败';
    help.textContent = '请在系统设置的特殊应用权限中查看 RustSync 的所有文件访问权限。';
    if (manage) notices.error('无法管理存储权限', error);
  } finally {
    if (request === permissionRequest) button.disabled = false;
  }
}

let networkRestricted = false;
let networkCheck = 0;
async function refreshNetworkPermission() {
  const request = ++networkCheck;
  try {
    const status = await invoke('network_permission', {manage:false});
    if (request !== networkCheck || !status) return;
    const blocked = status.supported && status.granted === false;
    byId('networkPermissionRow').hidden = !status.supported;
    byId('networkPermissionStatus').textContent = blocked ? '受限' : '已授权';
    byId('networkWarning').hidden = !blocked;
    if (networkRestricted !== blocked) {
      networkRestricted = blocked;
      renderSyncHome();
    }
  } catch {
    if (request === networkCheck) byId('networkPermissionStatus').textContent = '无法检查';
  }
}

function refreshPermissions() {
  return Promise.all([refreshStoragePermission(), refreshNetworkPermission()]);
}

async function manageNetwork() {
  try { await invoke('network_permission', {manage:true}); }
  catch (error) { notices.error('无法打开应用权限', error); }
}

async function scanInvitation() {
  const button = byId('scanInvitation');
  if (button.disabled || connecting) return;
  const request = invitationRequest;
  button.disabled = true;
  try {
    const {code} = await invoke('scan_invitation');
    if (!code || request !== invitationRequest || !byId('ipConnectModal').open) return;
    if (!code.startsWith('RS4-')) throw new Error('请扫描 RustSync 生成的共享二维码，或手动粘贴共享码。');
    byId('ipAddressInput').value = code;
    await readInvitationMode();
  } catch (error) {
    if (request === invitationRequest) notices.error('扫码失败', error);
  } finally {
    button.disabled = false;
  }
}

function configureAndroid() {
  state.android = true;
  byId('permissionSection').hidden = byId('permissionJump').hidden = false;
  byId('managePermission').addEventListener('click', () => refreshStoragePermission(true));
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) return refreshPermissions();
  });
  byId('scanInvitation').hidden = false;
  byId('joinWelcomeHint').textContent = '扫码或粘贴共享码，选择存放位置。';
  byId('scanInvitation').addEventListener('click', scanInvitation);
  byId('manageNetwork').addEventListener('click', manageNetwork);
  byId('joinNetworkSettings').addEventListener('click', manageNetwork);
  window.addEventListener?.('rustsync-network-permission', refreshNetworkPermission);
  refreshPermissions();
  document.body.classList.add('android');
  byId('androidSyncHint').hidden = false;
  byId('globalSearchInput').placeholder = '搜索所有文件';
  const wide = window.matchMedia?.('(min-width: 1024px)');
  const tablet = window.matchMedia?.('(min-width: 760px)');
  let desktopPanels = [true, true];
  let tabletPanels = [true, false];
  function adaptLayout() {
    const current = [!state.leftCollapsed, !state.rightCollapsed];
    if (state.tablet) tabletPanels = current;
    else if (state.compact === false) desktopPanels = current;
    state.tablet = !wide?.matches && !!tablet?.matches;
    state.compact = !wide?.matches && !state.tablet;
    document.body.classList.toggle('compact', state.compact);
    closeContextMenu();
    closeFilterPopover();
    const [left, right] = state.compact ? [false, false] : state.tablet ? tabletPanels : desktopPanels;
    if (left === state.leftCollapsed) toggleLeftSidebar();
    if (right === state.rightCollapsed) toggleRightSidebar();
    updateDrawerShade();
    renderFileTable();
  }
  adaptLayout();
  wide?.addEventListener('change', adaptLayout);
  tablet?.addEventListener('change', adaptLayout);
  if (state.compact) state.fileView = 'tiles';
  for (const [input, browse] of [['receivePath', 'receiveBrowse'], ['newRepoPathInput', 'share-browse']]) {
    byId(browse).textContent = '手机文件夹';
    byId(input).placeholder = '应用内文件夹名称';
    const receiving = input === 'receivePath';
    describeLocation(byId(input), receiving);
    byId(input).addEventListener('input', () => describeLocation(byId(input), receiving));
  }
}

async function reportStartupIssues() {
  try {
    const issues = await invoke('startup_issues');
    if (issues?.length) {
      notices.error('部分同步文件夹未能打开', issues.join('\n\n') +
        '\n\n这些文件夹的设置已保留。请核对文件和路径，解决问题后重新启动应用。', { blocking: true });
    }
  } catch (error) {
    notices.error('无法读取启动检查结果', error);
  }
}

const importDialog = byId('importDialog');
const importRepo = byId('importRepo'), importDir = byId('importDir');
let incomingTicket = null, importing = false;
byId('addFiles').hidden = state.server;
function importOption(value, label) {
  const option = document.createElement('option');
  option.value = value;
  option.textContent = label;
  return option;
}
function importDirectories() {
  const repo = state.repos.find(r => r.backendId === importRepo.value);
  const dirs = [''];
  function walk(items) {
    for (const item of items) if (item.children) { dirs.push(item.path); walk(item.children); }
  }
  walk(repo?.files ?? []);
  importDir.replaceChildren(...dirs.map(path => importOption(path, path || '根目录')));
  importDir.value = repo?.id === state.activeRepoId && state.fileView !== 'list' && dirs.includes(state.cardDirectory)
    ? state.cardDirectory : '';
}
function showImport(incoming) {
  if (importing) return;
  closeRepoMenus();
  const repos = state.repos.filter(r => r.backendId && !r.pending && !r.paused);
  incomingTicket = incoming?.ticket ?? null;
  importRepo.replaceChildren(...repos.map(r => importOption(r.backendId, r.name)));
  importRepo.value = (repos.find(r => r.id === state.activeRepoId) ?? repos[0])?.backendId ?? '';
  importDirectories();
  byId('importTitle').textContent = incomingTicket ? `接收分享的 ${incoming.count} 个文件` : '添加文件';
  byId('importHint').textContent = repos.length ? '文件将复制到所选目录并同步到其他设备。同名文件会跳过。' : '请先创建或恢复一个同步文件夹。';
  byId('importConfirm').textContent = incomingTicket ? '确认导入' : '选择文件';
  byId('importConfirm').disabled = !repos.length;
  if (!importDialog.open) importDialog.showModal();
}
async function checkIncoming(dismiss = null) {
  if (!state.android) return;
  try {
    const pending = await invoke('incoming_files', {dismiss});
    if (pending?.ticket && !importing) showImport(pending);
  } catch (error) { notices.error('读取分享失败', error); }
}
byId('addFiles').addEventListener('click', () => showImport());
importRepo.addEventListener('change', importDirectories);
byId('importCancel').addEventListener('click', () => importDialog.close());
importDialog.addEventListener('cancel', e => { if (importing) e.preventDefault(); });
importDialog.addEventListener('close', () => {
  const ticket = incomingTicket;
  incomingTicket = null;
  void checkIncoming(ticket);
});
byId('importConfirm').addEventListener('click', async () => {
  if (importing || !importRepo.value) return;
  const controls = [importRepo, importDir, byId('importConfirm'), byId('importCancel')];
  importing = true;
  controls.forEach(el => el.disabled = true);
  byId('importHint').textContent = '正在等待选择或复制文件…';
  try {
    const [added, errors] = await invoke('import_files', {id:importRepo.value, directory:importDir.value, ticket:incomingTicket});
    // Closing checks for the next Android share. Finish refreshing first so
    // the close event cannot consume that notification while we are busy.
    if (added) {
      toasts.success(`已添加 ${added} 个文件`);
      await loadFolders().catch(error => notices.error('刷新文件列表失败', error));
    }
    importDialog.close();
    if (errors.length) notices.error(`${errors.length} 个文件未添加`, errors.join('\n'), {blocking:true});
  } catch (error) {
    byId('importHint').textContent = String(error);
  } finally {
    importing = false;
    controls.forEach(el => el.disabled = false);
  }
});

async function initialize() {
  initTheme();
  if (bridge.server) await bridge.ready;
  setHome(true);
  updateRepositories();
  renderTransferBar();
  try {
    if (await invoke('is_android')) configureAndroid();
    const updates = new bridge.Channel();
    updates.onmessage = updateDirectPeers;
    const topology = new bridge.Channel();
    topology.onmessage = updateSharedConnections;
    const [id] = await Promise.all([
      invoke('device_id'), loadNetwork(), invoke('watch_direct_peers', { updates }),
      invoke('watch_shared_connections', { updates: topology }),
    ]);
    localDeviceId = id;
    byId('localNodeId').textContent = id;
    const view = localStorage.getItem('rustsync-file-view');
    if (['list', 'tiles', 'grid'].includes(view)) state.fileView = view;
    void reportStartupIssues();
    void plugins.refresh();
    await retryStatus();
    if (state.android) {
      window.addEventListener('rustsync-incoming', () => void checkIncoming());
      void checkIncoming();
    }
    plugins.links();
    setInterval(pollTransfers, 750);
    setInterval(async () => {
      if (refreshing) return;
      refreshing = true;
      try { await loadFolders(); } catch (error) { console.error(error); }
      finally { refreshing = false; }
    }, 1500);
  } catch (error) {
    loadingFolders = false;
    statusError = '初始化未完成。请检查设备权限和连接，重新启动 RustSync。';
    renderSyncHome();
    byId('listenStatus').textContent = '读取失败';
    notices.error('初始化失败', error, { blocking: true });
  }
}

void initialize();
