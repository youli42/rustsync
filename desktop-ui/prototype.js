import { createCoverage } from './coverage.js';
import { createPreviews } from './previews.mjs';

export function createLayout(host) {
    const {byId, invoke, renderSyncHome, renderTransferBar, startDownload, openLocalFile,
      freeLocalSpace, setAlwaysOffline, clearServiceSettings, releaseComparison} = host;
    const DEVICE_COLORS = {
      '本机': 'bg-rust-500',
      'NAS-Linux': 'bg-emerald-500',
      'Workstation-B': 'bg-sky-500',
      'MacBook-Pro': 'bg-indigo-500',
      'Pixel-8': 'bg-amber-500'
    };

    const state = {
      home: true,
      activeRepoId: null,
      inspectedId: null,
      selectedIds: new Set(),
      lastClickedId: null,
      statusFilter: 'all',
      replicaOp: 'all',
      replicaValue: '',
      deviceFilter: 'all',
      sortBy: 'default',
      sortOrder: 'asc',
      fileView: 'list',
      cardDirectory: '',
      filterPopoverOpen: false,
      searchQuery: '',
      searchExpanded: new Set(),
      settingsScope: null,
      android: false,
      leftCollapsed: false,
      rightCollapsed: false,
      transferDrawerOpen: false,
      transferTab: 'overview',
      speedHistory: [],
      activeDownloads: {},
      repos: []
    };

    // ==========================================
    // 基础工具函数
    // ==========================================
    const emptyRepo = {
      id: '', name: '同步文件夹', backend: 'local', blockStorage: false, localPath: '',
      encrypted: true, repoPassword: '', devices: [], files: []
    };

    const {renderInspector, observeCardThumbnails, stopFilePreview, clearPreviews, cardBlob} =
      createPreviews({state, byId, invoke, findItemAcrossRepos, cardVersion, drawInspector});
    const coverage = createCoverage({state, getActiveRepo, deviceInRepo, deviceLabel, connectionLabel,
      formatBytes, escapeText, findItemAcrossRepos, collectAllFiles, setHome, selectRepo, resetAllFilters,
      renderFileTable, renderInspector});
    const {copyLabels, copyStatus, summarizeCopies, coverageMessage, coverageStrip, closeCoverageFiles} = coverage;

    function getActiveRepo() {
      return state.repos.find(r => r.id === state.activeRepoId) || state.repos[0] || emptyRepo;
    }

    function escapeText(value) {
      return String(value).replace(/[&<>"']/g, char => ({
        '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
      })[char]);
    }

    function formatBytes(bytes) {
      if (!bytes || bytes <= 0) return '0 B';
      const units = ['B', 'KB', 'MB', 'GB', 'TB'];
      const i = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
      const val = bytes / Math.pow(1024, i);
      return `${val >= 100 || i === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[i]}`;
    }

    function formatEta(seconds) {
      if (!seconds || seconds <= 0) return '1s';
      if (seconds < 60) return `${seconds}s`;
      const mins = Math.floor(seconds / 60);
      const secs = seconds % 60;
      if (mins < 60) return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
      const hrs = Math.floor(mins / 60);
      return `${hrs}h ${mins % 60}m`;
    }

    function sortColumn(key) {
      state.sortOrder = state.sortBy === key && state.sortOrder === 'asc' ? 'desc' : 'asc';
      setSortBy(key);
    }

    function orderedItems(items) {
      const sign = state.sortOrder === 'desc' ? -1 : 1;
      if (state.sortBy === 'default') return sign < 0 ? [...items].reverse() : items;
      return [...items].sort((a, b) => {
        let diff = 0;
        if (state.sortBy === 'replicas') diff = a.devices.length - b.devices.length;
        if (state.sortBy === 'size') diff = (a.totalSize ?? a.size ?? 0) - (b.totalSize ?? b.size ?? 0);
        return sign * (diff || a.name.localeCompare(b.name, 'zh-CN', { numeric: true }));
      });
    }

    function flattenFiles(items, searchRepo = null) {
      const rows = [];
      const query = searchRepo && state.searchQuery.trim().toLowerCase();
      function visit(children, depth, showChildren) {
        for (const item of orderedItems(children)) {
          const visible = showChildren || item.name.toLowerCase().includes(query);
          const expanded = searchRepo ? state.fileView === 'list' && state.searchExpanded.has(item.id) : item.expanded;
          if (visible) rows.push({ ...item, expanded, _depth: depth, _repo: searchRepo });
          if (item.type !== 'folder') continue;
          if (visible && expanded) visit(item.children, depth + 1, true);
          else if (searchRepo) visit(item.children, 0, false);
        }
      }
      visit(items, 0, !searchRepo);
      return rows;
    }

    function collectAllFiles(items) {
      let res = [];
      for (const item of items) {
        res.push(item);
        if (item.type === 'folder' && item.children) {
          res = res.concat(collectAllFiles(item.children));
        }
      }
      return res;
    }

    function findItemInTree(items, id, parent = null) {
      for (const item of items) {
        if (item.id === id) return { item, parent };
        if (item.type === 'folder' && item.children) {
          const found = findItemInTree(item.children, id, item);
          if (found) return found;
        }
      }
      return null;
    }

    function findItemAcrossRepos(id) {
      for (const repo of state.repos) {
        const found = findItemInTree(repo.files, id);
        if (found) return { ...found, repo };
      }
      return null;
    }

    function deviceInRepo(id, repo) {
      return repo.devices.find(device => device.id === id);
    }

    function deviceLabel(device, devices) {
      if (!device) return '未知设备';
      if (!devices.some(other => other.id !== device.id && other.name === device.name)) return device.name;
      return device.name + ' · ' + (device.local ? '本机' : device.id.slice(0, 8));
    }

    function filterDevices() {
      const repos = state.searchQuery.trim() ? state.repos : [getActiveRepo()];
      const devices = new Map();
      for (const repo of repos) {
        for (const device of repo.devices) devices.set(device.id, device);
      }
      return [...devices.values()];
    }

    function connectionLabel(device) {
      if (device?.local) return '本机';
      if (!device?.online) return '未连接';
      return device.direct === false ? '间接连接' : '直接连接';
    }

    function downloadPhaseLabel(job) {
      if (job.phase === 'waiting') return '等待持有设备上线';
      if (job.phase === 'queued') return '等待下载';
      if (job.phase === 'stopping') return '正在停止下载';
      return '';
    }

    function isFileUnavailable(item, repo) {
      return item.availability === 'cloud' && copyStatus(item, repo) !== 'online';
    }

    function getFileIconName(item) {
      if (item.contentPreview === 'audio') return 'file-audio';
      if (item.contentPreview === 'video') return 'file-video';
      if (item.previewType || item.previewAfterDownload || item.contentPreview === 'thumbnail') return 'image';
      const map = {
        rs: 'file-code-2',
        toml: 'file-cog',
        md: 'file-text',
        pdf: 'file-text',
        xlsx: 'file-spreadsheet',
        png: 'image',
        exr: 'image',
        fbx: 'box'
      };
      return map[item.ext] || 'file';
    }

    function getVisibleFiles() {
      const repo = getActiveRepo();
      const q = state.searchQuery.trim().toLowerCase();
      const hasReplicaFilter = state.replicaOp !== 'all' && state.replicaValue !== '' && !Number.isNaN(Number(state.replicaValue));
      const hasFilter = state.statusFilter !== 'all' || hasReplicaFilter || state.deviceFilter !== 'all';
      const cards = state.fileView !== 'list';
      const entries = cards && !q ? cardTrail(repo).at(-1)?.children ?? repo.files : repo.files;

      let rows = [];
      if (q) {
        rows = state.repos.flatMap(r => flattenFiles(r.files, r));
      } else if (cards && !hasFilter) {
        rows = [...entries];
        if (state.sortBy === 'default' && state.sortOrder === 'desc') rows.reverse();
      } else if (hasFilter) {
        rows = collectAllFiles(entries)
          .filter(item => item.type === 'file')
          .map(item => ({ ...item, _depth: 0 }));
        if (state.sortBy === 'default' && state.sortOrder === 'desc') rows.reverse();
      } else {
        rows = flattenFiles(repo.files);
      }

      if (state.statusFilter !== 'all') {
        rows = rows.filter(item => {
          const targetRepo = item._repo || repo;
          const unavailable = isFileUnavailable(item, targetRepo);
          if (state.statusFilter === 'unavailable') return unavailable;
          if (state.statusFilter === 'offline') return !!item.alwaysOffline && item.availability === 'local';
          if (state.statusFilter === 'local') return item.availability === 'local';
          if (state.statusFilter === 'cloud') return item.availability === 'cloud' && !unavailable;
          return true;
        });
      }

      if (hasReplicaFilter) {
        const targetN = Number(state.replicaValue);
        rows = rows.filter(item => {
          if (item.type === 'folder') return false;
          const count = (item.devices || []).length;
          if (state.replicaOp === 'eq') return count === targetN;
          if (state.replicaOp === 'gt') return count > targetN;
          if (state.replicaOp === 'lt') return count < targetN;
          return true;
        });
      }

      if (state.deviceFilter !== 'all') {
        rows = rows.filter(item => (item.devices || []).includes(state.deviceFilter));
      }

      if (!q && (cards || hasFilter) && state.sortBy !== 'default') rows = orderedItems(rows);

      return rows;
    }

    // ==========================================
    // 主题与侧边栏折叠
    // ==========================================
    let systemTheme;
    function initTheme() {
      systemTheme = window.matchMedia('(prefers-color-scheme: dark)');
      systemTheme.addEventListener('change', applyTheme);
      window.addEventListener('rustsync-theme', applyTheme);
      applyTheme();
    }

    function toggleTheme(mode = document.getElementById('settingsTheme').value) {
      localStorage.setItem('rustsync-theme', mode);
      applyTheme();
    }

    function cycleTheme() {
      const select = document.getElementById('settingsTheme');
      select.value = { system: 'light', light: 'dark', dark: 'system' }[select.value];
      toggleTheme();
    }

    function applyTheme() {
      const saved = localStorage.getItem('rustsync-theme');
      const mode = ['light', 'dark'].includes(saved) ? saved : 'system';
      const dark = mode === 'system' ? window.rustSyncDark ?? systemTheme.matches : mode === 'dark';
      document.documentElement.classList.toggle('dark', dark);
      document.documentElement.style.colorScheme = dark ? 'dark' : 'light';
      document.getElementById('settingsTheme').value = mode;
      const loginTheme = document.getElementById('loginTheme');
      if (loginTheme) loginTheme.value = mode;
      const icon = document.getElementById('themeIcon');
      icon.setAttribute('data-lucide', { system: 'monitor', light: 'sun', dark: 'moon' }[mode]);
      icon.parentElement.title = { system: '跟随系统，切换到亮色', light: '亮色，切换到暗色', dark: '暗色，切换到跟随系统' }[mode];
      lucide.createIcons();
    }

    document.addEventListener('rustsync-back', event => {
      if (androidBack()) event.preventDefault();
    });

    // Consume one navigation layer per system back gesture.
    function androidBack() {
      const dialog = document.activeElement?.closest('dialog[open]') ||
        Array.from(document.querySelectorAll('dialog[open]')).at(-1);
      if (dialog) {
        if (dialog.id === 'coverageDialog' && closeCoverageFiles(dialog)) return true;
        if (dialog.dispatchEvent(new Event('cancel', { cancelable: true }))) dialog.close();
      } else if (!document.getElementById('menuShade').hidden) closeContextMenu();
      else if (document.querySelector('.repo-menu[open]')) closeRepoMenus();
      else if (state.filterPopoverOpen) closeFilterPopover();
      else if (state.compact && (!state.leftCollapsed || !state.rightCollapsed)) closeDrawers();
      else if (state.settingsScope) closeSettings();
      else if (state.tablet && !state.rightCollapsed) toggleRightSidebar();
      else if (state.transferDrawerOpen) toggleTransferDrawer();
      else if (state.selectedIds.size) clearSelection();
      else if (state.searchQuery) clearSearch();
      else if (state.deviceFilter !== 'all' || state.statusFilter !== 'all' || state.replicaOp !== 'all') resetAllFilters();
      else if (state.cardDirectory && state.fileView !== 'list') {
        openCardDirectory(cardTrail(getActiveRepo()).at(-2)?.id || '');
      } else if (!state.home) showSyncHome();
      else return false;
      return true;
    }

    function closeDrawers() {
      if (!state.compact) return;
      closeRepoMenus();
      if (!state.leftCollapsed) toggleLeftSidebar();
      if (!state.rightCollapsed) toggleRightSidebar();
    }

    function updateDrawerShade() {
      document.getElementById('drawerShade').hidden = !state.compact || (state.leftCollapsed && state.rightCollapsed);
    }

    function toggleLeftSidebar() {
      if (state.compact && state.leftCollapsed && !state.rightCollapsed) toggleRightSidebar();
      state.leftCollapsed = !state.leftCollapsed;
      const el = document.getElementById('leftSidebar');
      el.classList.toggle('w-60', !state.leftCollapsed);
      el.classList.toggle('w-0', state.leftCollapsed);
      el.classList.toggle('border-r', !state.leftCollapsed);
      el.inert = state.leftCollapsed;
      updateDrawerShade();
    }

    function toggleRightSidebar() {
      if (state.compact && state.settingsScope && state.rightCollapsed) return;
      if (state.compact && !state.leftCollapsed && state.rightCollapsed) toggleLeftSidebar();
      state.rightCollapsed = !state.rightCollapsed;
      const el = document.getElementById('rightSidebar');
      el.classList.toggle('w-72', !state.rightCollapsed);
      el.classList.toggle('w-0', state.rightCollapsed);
      el.classList.toggle('p-4', !state.rightCollapsed);
      el.classList.toggle('p-0', state.rightCollapsed);
      el.classList.toggle('border-l', !state.rightCollapsed);
      el.inert = state.rightCollapsed;
      updateDrawerShade();
    }

    // ==========================================
    // 左侧边栏渲染
    // ==========================================
    function renderSidebar() {
      const container = document.getElementById('repoListContainer');
      if (!container) return;
      const openMenu = container.querySelector('.repo-menu[open]')?.dataset.repoId;

      const markup = state.repos.map(repo => {
        const isActive = !state.home && repo.id === state.activeRepoId;
        const onlineCount = repo.devices.filter(device => device.online).length;
        const status = repo.paused ? '已暂停' : repo.joinError ? '加入失败' : repo.pending ? '等待设备' : '在线 ' + onlineCount + '/' + repo.devices.length;

        const devicesHtml = repo.expandedInSidebar ? `
          <div class="pl-6 pr-2 py-1 space-y-1">
            ${repo.devices.map(dev => `
              <div class="flex items-center justify-between gap-1 text-[11px] py-0.5 text-slate-500 dark:text-slate-400" ${dev.peerId ? `data-peer-id="${escapeText(dev.peerId)}"` : ''}>
                <div class="flex items-center gap-1.5 min-w-0">
                  <span class="w-1.5 h-1.5 rounded-full ${dev.online ? (DEVICE_COLORS[dev.name] || 'bg-emerald-500') : 'bg-slate-300 dark:bg-slate-700'} shrink-0"></span>
                  <span class="truncate ${dev.online ? 'text-slate-700 dark:text-slate-300' : 'opacity-60'}" title="${escapeText(dev.id)}">${escapeText(deviceLabel(dev, repo.devices))}</span>
                </div>
                ${dev.peerId ? `<span class="shrink-0 text-[10px] ${dev.online ? 'text-emerald-600 dark:text-emerald-400' : 'text-slate-400'}">${connectionLabel(dev)}</span>` : ''}
              </div>
            `).join('')}
          </div>
        ` : '';

        return `
          <div class="rounded-xl ${isActive ? 'bg-white dark:bg-slate-800/90 shadow-2xs' : 'hover:bg-white/60 dark:hover:bg-slate-800/40'} transition-colors">
            <div class="px-2.5 py-1.5 flex items-center gap-1.5">
              <button type="button" data-action="toggleRepoDevices" data-id="${repo.id}" aria-expanded="${repo.expandedInSidebar}" aria-label="设备列表" class="p-0.5 rounded hover:bg-slate-200/70 dark:hover:bg-slate-700 text-slate-400">
                <i data-lucide="${repo.expandedInSidebar ? 'chevron-down' : 'chevron-right'}" class="w-3 h-3"></i>
              </button>
              <button type="button" data-action="browseRepo" data-id="${repo.id}" class="flex flex-1 items-center gap-1.5 min-w-0 text-left py-0.5">
                <i data-lucide="folder-sync" class="w-3.5 h-3.5 ${isActive ? 'text-rust-500' : 'text-slate-400'} shrink-0"></i>
                <span class="text-xs font-medium truncate" title="${escapeText(repo.name)}">${escapeText(repo.name)}</span>
              </button>
              <div class="flex items-center gap-1.5 shrink-0">
                ${repo.blockStorage && repo.repoPassword ? '<i data-lucide="key-round" class="w-3 h-3 text-amber-500/80" title="已设仓库密码"></i>' : ''}
                <span class="repo-badge text-[10px] px-1.5 py-0.5 rounded bg-slate-200/60 dark:bg-slate-900 text-slate-500 dark:text-slate-400" title="${repo.pending ? escapeText(repo.joinError || repo.localPath) : '在线设备 / 全部设备（含本机）'}">${status}</span>
              </div>
              <details class="repo-menu relative shrink-0" data-repo-id="${repo.id}" ${openMenu === repo.id ? 'open' : ''}>
                <summary class="list-none cursor-pointer rounded p-1 text-slate-500 hover:bg-slate-200 dark:text-slate-400 dark:hover:bg-slate-700" aria-label="${escapeText(repo.name)}的文件夹菜单" title="文件夹菜单">
                  <i data-lucide="ellipsis" class="w-4 h-4"></i>
                </summary>
                <div class="absolute right-0 top-full z-20 mt-1 w-32 rounded-lg border border-slate-200 dark:border-slate-700 bg-white dark:bg-slate-900 p-1 shadow-lg">
                  ${repo.pending ? `
                  <button type="button" data-action="removePending" data-id="${repo.id}" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="x" class="w-3.5 h-3.5"></i>移除等待项
                  </button>` : `
                  <button type="button" data-action="openShareDialog" data-id="${repo.id}" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="share-2" class="w-3.5 h-3.5"></i>分享
                  </button>
                  <button type="button" data-action="setRepoAvailability" data-id="${repo.id}" data-policy="pinned" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="pin" class="w-3.5 h-3.5"></i>始终保存在此设备
                  </button>
                  ${repo.syncMode === 'full' ? '' : `<button type="button" data-action="setRepoAvailability" data-id="${repo.id}" data-policy="online" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="cloud-off" class="w-3.5 h-3.5"></i>节省本机空间
                  </button>`}`}
                  <button type="button" data-action="toggleSyncPause" data-id="${repo.id}" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="${repo.paused ? 'play' : 'pause'}" class="w-3.5 h-3.5"></i>${repo.paused ? '恢复同步' : '暂停同步'}
                  </button>
                  ${repo.pending ? '' : `
                  <button type="button" ${repo.paused ? 'disabled' : ''} data-action="forceSync" data-id="${repo.id}" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="refresh-cw" class="w-3.5 h-3.5"></i>立即同步
                  </button>
                  <button type="button" data-action="openRepoSettings" data-id="${repo.id}" class="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs hover:bg-slate-100 dark:hover:bg-slate-800">
                    <i data-lucide="settings" class="w-3.5 h-3.5"></i>文件夹设置
                  </button>`}
                </div>
              </details>
            </div>
            ${devicesHtml}
          </div>
        `;
      }).join('');

      if (container.panelMarkup === markup) return;
      container.panelMarkup = markup;
      container.innerHTML = markup;
      lucide.createIcons();
    }

    function setHome(home) {
      state.home = home;
      document.body.classList.toggle('sync-home', home);
      document.getElementById('syncNav').setAttribute('aria-current', home ? 'page' : 'false');
      if (home) {
        renderSyncHome();
        stopFilePreview();
      }
    }

    function showSyncHome() {
      if (state.settingsScope) closeSettings();
      closeDrawers();
      setHome(true);
      if (state.searchQuery) clearSearch();
      clearSelection();
      renderSidebar();
    }

    function browseRepo(repoId) {
      if (state.repos.find(repo => repo.id === repoId)?.pending) {
        showSyncHome();
        document.getElementById('syncFolders').querySelector('[data-folder="' + repoId + '"]')?.scrollIntoView({block:'nearest'});
        return;
      }
      if (state.home) resetAllFilters();
      setHome(false);
      if (state.searchQuery) clearSearch();
      if (state.settingsScope) closeSettings();
      closeDrawers();
      selectRepo(repoId);
    }

    function selectRepo(repoId) {
      state.activeRepoId = repoId;
      host.plugins.links();
      state.cardDirectory = '';
      state.selectedIds.clear();
      state.deviceFilter = 'all';
      updateFloatingBar();
      const repo = getActiveRepo();
      state.inspectedId = repo.files[0]?.id ?? null;
      renderSidebar();
      renderFilterControls();
      renderFileTable();
      renderInspector();
    }

    function toggleRepoDevices(repoId, event) {
      event.stopPropagation();
      const repo = state.repos.find(r => r.id === repoId);
      if (repo) {
        repo.expandedInSidebar = !repo.expandedInSidebar;
        renderSidebar();
      }
    }

    // ==========================================
    // 中央文件浏览器与四态流转
    // ==========================================
    function renderRepoHeader() {
      const repo = getActiveRepo();
      const titleEl = document.getElementById('currentRepoTitle');

      if (titleEl) {
        titleEl.textContent = state.searchQuery.trim() ? `跨设备搜索: "${state.searchQuery.trim()}"` : repo.name;
        titleEl.title = titleEl.textContent;
      }
      document.getElementById('currentRepoDetails')?.classList.toggle('hidden', !repo.id);
      const summary = document.getElementById('coverageSummary');
      summary.hidden = !repo.id || Boolean(state.searchQuery.trim());
      document.getElementById('fileDetails').hidden = summary.hidden || repo.pending;
      if (!repo.id) return;

      const pillEl = document.getElementById('currentRepoBackendPill');
      const lockEl = document.getElementById('currentRepoLockIcon');
      const healthEl = document.getElementById('repoHealthPill');
      if (pillEl) {
        pillEl.textContent = `${repo.backend.toUpperCase()} · ${repo.blockStorage ? '去重' : '文件'}`;
      }
      if (lockEl) {
        lockEl.title = repo.blockStorage && repo.repoPassword
          ? '端到端加密已开启 · 已配置仓库访问密码'
          : '端到端传输加密已默认开启';
      }

      const stats = summarizeCopies([repo]);
      if (!summary.hidden) summary.innerHTML = coverageStrip(stats);
      const pending = stats.count - stats.online;
      healthEl.className = pending ? 'text-[11px] text-amber-600' : 'text-[11px] text-slate-500';
      healthEl.textContent = coverageMessage(stats);
      healthEl.title = pending ? '查看暂未确认可获取的文件' : '按本机索引和在线设备近期上报的副本统计';
      healthEl.hidden = Boolean(state.searchQuery.trim());
    }

    const rowColors = {
      selected: 'entry-selected bg-rust-500/10 dark:bg-rust-500/15',
      inspected: 'bg-slate-100/80 dark:bg-slate-800/60',
      idle: 'hover:bg-slate-50 dark:hover:bg-slate-900/50',
    };

    function rowColor(id) {
      return state.selectedIds.has(id) ? rowColors.selected :
        state.inspectedId === id ? rowColors.inspected : rowColors.idle;
    }

    function updateRowColors() {
      document.getElementById('fileCardView').cardMarkup = null;
      const colors = Object.values(rowColors).flatMap(value => value.split(' '));
      for (const row of document.querySelectorAll('#fileTableBody [data-entry-id], #fileCardView [data-entry-id]')) {
        row.classList.remove(...colors);
        row.classList.add(...rowColor(row.dataset.entryId).split(' '));
      }
    }

    function cardTrail(repo) {
      const trail = [];
      let items = repo.files;
      if (state.cardDirectory) {
        for (const name of state.cardDirectory.split('/')) {
          const folder = items.find(item => item.type === 'folder' && item.name === name);
          if (!folder) break;
          trail.push(folder);
          items = folder.children;
        }
      }
      return trail;
    }

    function openCardDirectory(id, event) {
      event?.stopPropagation();
      const target = id ? findItemAcrossRepos(id) : null;
      if (id && target?.item.type !== 'folder') return;
      if (target && target.repo.id !== state.activeRepoId) selectRepo(target.repo.id);
      state.cardDirectory = target?.item.path ?? '';
      state.selectedIds.clear();
      state.lastClickedId = null;
      state.inspectedId = target?.item.id ?? null;
      if (state.searchQuery.trim()) clearSearch();
      else renderFileTable();
      document.getElementById('fileScrollArea').scrollTop = 0;
      updateFloatingBar();
      renderInspector();
    }

    function renderDirectoryTrail(repo) {
      const nav = document.getElementById('directoryTrail');
      const trail = cardTrail(repo);
      state.cardDirectory = trail.at(-1)?.path ?? '';
      nav.hidden = state.fileView === 'list' || !!state.searchQuery.trim() || !trail.length;
      if (nav.hidden) return;
      const crumbs = [{ id: '', name: repo.name }, ...trail];
      nav.innerHTML = `<button type="button" title="返回上级目录" aria-label="返回上级目录"
        data-action="openCardDirectory" data-id="${crumbs.at(-2).id}"><i data-lucide="arrow-up"></i></button>
        <div>${crumbs.map((entry, i) => i === crumbs.length - 1
          ? `<span aria-current="page" title="${escapeText(entry.name)}">${escapeText(entry.name)}</span>`
          : `<button type="button" data-action="openCardDirectory" data-id="${entry.id}" title="${escapeText(entry.name)}">${escapeText(entry.name)}</button><i data-lucide="chevron-right"></i>`
        ).join('')}</div>`;
      const path = nav.querySelector('div');
      if (path) path.scrollLeft = path.scrollWidth;
    }

    function setFileView(view) {
      if (!['list', 'tiles', 'grid'].includes(view)) return;
      if (view === 'list' && state.fileView !== 'list' && !state.searchQuery.trim()) {
        for (const folder of cardTrail(getActiveRepo())) folder.expanded = true;
      }
      state.fileView = view;
      localStorage.setItem('rustsync-file-view', view);
      renderFileTable();
    }

    function fullyLocal(item) {
      return item.type === 'folder' ? item.filesCount > 0 && item.localCount === item.filesCount : item.availability === 'local';
    }

    function touchMenu(item, repo) {
      if (!state.android) return '';
      return `<button type="button" class="entry-more" aria-label="更多操作 · ${escapeText(item.name)}"
        data-action="openContextMenu" data-id="${item.id}" data-repo-id="${repo.id}">
        <i data-lucide="ellipsis" aria-hidden="true"></i></button>`;
    }

    function renderFileCards(container, rows, repo) {
      const tiles = state.fileView === 'tiles';
      container.dataset.layout = state.fileView;
      const markup = rows.map(item => {
        const home = item._repo || repo;
        const folder = item.type === 'folder';
        const icon = folder ? 'folder' : getFileIconName(item);
        const thumb = item.previewType ? `<img data-card-thumbnail="${item.id}" data-version="${escapeText(cardVersion(item))}" alt="" hidden>` : '';
        const badge = item.contentPreview === 'video'
          ? '<span class="absolute bottom-1 left-1 rounded bg-slate-950/75 p-1 text-white"><i data-lucide="film" class="w-3 h-3" aria-label="视频"></i></span>' : '';
        const toggle = folder ? `<button type="button" class="file-card-toggle" title="进入文件夹" aria-label="进入文件夹"
          data-action="openCardDirectory" data-id="${item.id}">
          <i data-lucide="arrow-right" aria-hidden="true"></i>
        </button>` : '';
        const download = state.activeDownloads[item.id];
        const cardStatus = folder ? item.filesCount + ' 个文件' + (item.alwaysOffline && fullyLocal(item) ? ' · 始终保存在此设备' : '') : download ? downloadPhaseLabel(download) || Math.round(download.progress) + '% 下载中' :
          item.availability === 'cloud' ? copyLabels[copyStatus(item, home)] :
          item.alwaysOffline ? '始终保存在此设备' : '已下载';
        const info = folder
          ? [formatBytes(item.totalSize), item.localCount + ' 个已下载'].join(' · ')
          : [formatBytes(item.size), (item.devices?.length ?? 0) + ' 副本'].join(' · ');
        const details = tiles ? [info, item.modified].filter(Boolean)
          .map(line => `<span class="file-card-details" title="${escapeText(line)}">${escapeText(line)}</span>`).join('') : '';
        const parent = item.path.includes('/') ? item.path.slice(0, item.path.lastIndexOf('/')) : '';
        const location = [item._repo?.name, item._repo || parent !== state.cardDirectory ? parent : ''].filter(Boolean).join(' / ');
        return `<article class="file-card ${rowColor(item.id)}" data-entry-id="${item.id}" tabindex="0"
          data-action="handleRowClick" data-repo-id="${home.id}"
          data-dblclick-action="handleRowDblClick"
          data-contextmenu-action="openContextMenu">
          <div class="file-card-image ${folder ? 'file-card-folder' : ''}"><i data-lucide="${icon}" aria-hidden="true"></i>${thumb}${badge}${toggle}</div>
          <div class="file-card-text">
            <div class="file-card-name" title="${escapeText(item.name)}">${escapeText(item.name)}</div>
            <div class="file-card-details">${escapeText(cardStatus)}</div>${details}
            ${location ? `<div class="file-card-path" title="${escapeText(location)}">${escapeText(location)}</div>` : ''}
          </div>
          ${touchMenu(item, home)}
        </article>`;
      }).join('');
      // Keep loaded and in-flight images alive across index and progress updates.
      if (container.childElementCount && container.cardMarkup === markup) return false;
      container.cardMarkup = markup;
      const images = container.querySelectorAll?.('[data-card-thumbnail]');
      if (!images?.length) {
        container.innerHTML = markup;
      } else {
        const previous = new Map(Array.from(images, img => [img.dataset.cardThumbnail, img]));
        const template = document.createElement('template');
        template.innerHTML = markup;
        for (const img of template.content.querySelectorAll('[data-card-thumbnail]')) {
          const old = previous.get(img.dataset.cardThumbnail);
          if (old?.dataset.version === img.dataset.version) img.replaceWith(old);
        }
        container.replaceChildren(template.content);
      }
      return true;
    }

    function cardVersion(item) {
      return JSON.stringify([item.contentHash ?? item.modifiedMs, item.availability, item.previewType, item.contentPreview]);
    }

    function pinActionLabel(item) {
      return item.alwaysOffline ? '取消始终保存在此设备' : '始终保存在此设备';
    }

    function listName(item) {
      const suffix = item.type === 'file' && item.name.match(/^.+(\.[^.]{1,10})$/u)?.[1];
      if (!suffix) return `<span class="truncate">${escapeText(item.name)}</span>`;
      return `<span class="truncate">${escapeText(item.name.slice(0, -suffix.length))}</span><span class="entry-extension">${escapeText(suffix)}</span>`;
    }

    function rowActions(item, repo, busy) {
      const folder = item.type === 'folder';
      if ((folder && !item.filesCount) || (item.receiving && !repo.received)) return '';
      if (busy) {
        const action = folder ? 'stopFolderDownloads' : 'cancelDownload';
        const label = folder ? '停止文件夹下载' : '停止下载';
        return `<button type="button" data-action="${action}" data-id="${item.id}" class="col-span-3 inline-flex items-center justify-center gap-1 rounded-md text-[11px] font-medium bg-rose-500/10 text-rose-600 dark:text-rose-400 hover:bg-rose-500 hover:text-white transition-colors" title="${label}" aria-label="${label}">
          <i data-lucide="square" class="w-3 h-3 fill-current"></i><span>停止下载</span>
        </button>`;
      }
      const buttons = [];
      if (!fullyLocal(item)) {
        const label = folder ? '下载文件夹' : copyStatus(item, repo) === 'waiting' ? '持有设备上线后自动下载' : '下载到本地';
        buttons.push(`<button type="button" data-action="startDownload" data-id="${item.id}" class="col-start-1 rounded-md text-sky-500 hover:bg-sky-500/10" title="${label}" aria-label="${label}">
          <i data-lucide="download" class="w-3.5 h-3.5"></i>
        </button>`);
      }
      buttons.push(`<button type="button" data-action="toggleAlwaysOffline" data-id="${item.id}" class="pin-action" aria-pressed="${Boolean(item.alwaysOffline)}" aria-label="始终保存在此设备" title="${pinActionLabel(item)}">
        <i data-lucide="pin" class="w-3.5 h-3.5" aria-hidden="true"></i>
      </button>`);
      if (repo.syncMode !== 'full' && !item.alwaysOffline && (folder ? item.localCount > 0 : fullyLocal(item))) {
        const label = '节省本机空间';
        buttons.push(`<button type="button" data-action="freeLocalSpace" data-id="${item.id}" class="col-start-3 rounded-md text-slate-400 hover:text-sky-500 hover:bg-slate-100 dark:hover:bg-slate-800" title="${label}" aria-label="${label}">
          <i data-lucide="cloud-off" class="w-3.5 h-3.5"></i>
        </button>`);
      }
      return buttons.join('');
    }

    function renderFileTable() {
      if (state.home) return;
      renderRepoHeader();
      const tbody = document.getElementById('fileTableBody');
      const emptyState = document.getElementById('emptyState');
      const cards = document.getElementById('fileCardView');
      if (!tbody || !emptyState || !cards) return;
      const list = state.fileView === 'list';
      document.getElementById('fileListView').hidden = !list;
      cards.hidden = list;
      document.querySelectorAll('[data-view]').forEach(button => {
        button.setAttribute('aria-pressed', String(button.dataset.view === state.fileView));
      });

      const repo = getActiveRepo();
      renderDirectoryTrail(repo);
      const rows = getVisibleFiles();

      if (rows.length === 0) {
        tbody.innerHTML = '';
        cards.replaceChildren();
        observeCardThumbnails(cards);
        document.getElementById('emptyStateMessage').textContent = repo.pending
          ? (repo.paused ? '已暂停连接，恢复后将继续等待设备上线。' : repo.joinError || '正在等待仓库设备上线，连接后将自动同步文件列表。')
          : repo.id ? '未找到匹配的文件或目录' : '尚未添加同步文件夹';
        emptyState.classList.remove('hidden');
        emptyState.classList.add('flex');
        lucide.createIcons();
        return;
      }

      emptyState.classList.add('hidden');
      emptyState.classList.remove('flex');

      if (!list) {
        tbody.replaceChildren();
        if (renderFileCards(cards, rows, repo)) observeCardThumbnails(cards);
        lucide.createIcons();
        return;
      }
      if (cards.childElementCount) {
        cards.replaceChildren();
        observeCardThumbnails(cards);
      }

      const busyFolders = new Set();
      function markDownloads(items) {
        let busy = false;
        for (const item of items) {
          if (item.children && markDownloads(item.children)) busyFolders.add(item.id);
          if (state.activeDownloads[item.id] || busyFolders.has(item.id)) busy = true;
        }
        return busy;
      }
      if (Object.keys(state.activeDownloads).length) {
        for (const home of state.searchQuery.trim() ? state.repos : [repo]) markDownloads(home.files);
      }
      tbody.innerHTML = rows.map(item => {
        const targetRepo = item._repo || repo;
        const dl = state.activeDownloads[item.id];
        const unavailable = isFileUnavailable(item, targetRepo);
        const isCloud = item.availability === 'cloud' && !dl;
        const indentPx = (item._depth || 0) * 18;

        const folder = item.type === 'folder';
        let statusBadge = '';
        if (dl && downloadPhaseLabel(dl)) {
          statusBadge = `<span class="entry-phase text-[11px] text-sky-600 dark:text-sky-400" title="${dl.phase === 'waiting' ? '持有设备上线后将自动开始下载' : downloadPhaseLabel(dl)}">${downloadPhaseLabel(dl)}</span>`;
        } else if (!folder && dl) {
          const dlTotalSpeed = dl.speed ?? 0;
          const dlEtaSec = dl.eta == null ? '估算中' : formatEta(dl.eta);
          statusBadge = `
            <span class="entry-download inline-flex items-center gap-1 text-[10px] font-mono text-sky-600 dark:text-sky-400 shrink-0" title="正在下载 ${formatBytes(dlTotalSpeed)}/s · 剩余 ${dlEtaSec}">
              <span class="entry-speed">正在下载 ${formatBytes(dlTotalSpeed)}/s</span>
              <span class="entry-eta">· 剩余 ${dlEtaSec}</span>
              <span class="font-semibold">${Math.round(dl.progress)}%</span>
            </span>
          `;
        } else if (unavailable) {
          statusBadge = `<span class="entry-phase inline-flex items-center gap-1 px-1 rounded bg-amber-500/10 text-[10px] font-medium text-amber-600 dark:text-amber-400" title="${copyStatus(item, targetRepo) === 'waiting' ? '点击下载后，持有设备上线时将自动开始下载' : copyLabels[copyStatus(item, targetRepo)]}"><i data-lucide="alert-circle" class="w-3 h-3 shrink-0"></i><span class="truncate">${copyLabels[copyStatus(item, targetRepo)]}</span></span>`;
        } else if (fullyLocal(item)) {
          statusBadge = `<span class="inline-flex items-center text-emerald-600 dark:text-emerald-400 shrink-0" title="${item.alwaysOffline ? '始终保存在此设备' : '本地可用'}"><i data-lucide="check-circle-2" class="w-3.5 h-3.5 ${item.alwaysOffline ? 'fill-emerald-500/15' : ''}"></i></span>`;
        } else if (!folder) {
          statusBadge = `<span class="inline-flex items-center gap-0.5 text-[10px] text-sky-500 shrink-0" title="持有设备在线，可下载"><i data-lucide="cloud" class="w-3.5 h-3.5"></i></span>`;
        }

        const replicaCount = (item.devices || []).length;

        const quickBtns = state.android ? '' : rowActions(item, targetRepo, dl || busyFolders.has(item.id));

        const rowBg = rowColor(item.id);

        const iconName = item.type === 'folder' ? (item.expanded ? 'folder-open' : 'folder') : getFileIconName(item);
        const iconColor = item.type === 'folder'
          ? 'text-amber-500'
          : isCloud
            ? 'text-slate-400 dark:text-slate-500'
            : 'text-rust-500';

        return `
          <tr
            data-entry-id="${item.id}"
            data-action="handleRowClick" data-repo-id="${targetRepo.id}"
            data-dblclick-action="handleRowDblClick"
            data-contextmenu-action="openContextMenu"
            class="group cursor-pointer transition-colors ${rowBg} ${isCloud && !unavailable ? 'opacity-80 hover:opacity-100' : ''}"
          >
            <td class="relative pl-3 pr-1.5">
              ${indentPx ? `<span class="tree-guides" aria-hidden="true" style="width: ${indentPx}px"></span>` : ''}
              <div class="entry-line" style="--indent: ${indentPx}px">
                ${item.type === 'folder' ? `
                  <button data-action="toggleFolderExpand" data-id="${item.id}" data-repo-id="${targetRepo.id}" class="p-0.5 rounded hover:bg-slate-200/70 dark:hover:bg-slate-800 text-slate-400 shrink-0">
                    <i data-lucide="${item.expanded ? 'chevron-down' : 'chevron-right'}" class="w-3.5 h-3.5"></i>
                  </button>
                ` : '<span class="w-[18px] shrink-0"></span>'}
                <i data-lucide="${iconName}" class="w-4 h-4 ${iconColor} shrink-0"></i>
                <span title="${escapeText(item.path)}" class="entry-name text-xs font-medium ${isCloud ? 'text-slate-500 dark:text-slate-400' : 'text-slate-800 dark:text-slate-200'}">${listName(item)}</span>
                ${state.searchQuery.trim() && item._repo ? `<span title="${escapeText(item._repo.name)}" class="entry-origin truncate text-[10px] px-1 rounded bg-slate-100 dark:bg-slate-800 text-slate-400">${escapeText(item._repo.name)}</span>` : ''}
                ${statusBadge}
              </div>
              ${dl ? `
                <div class="absolute bottom-0 left-3 right-1.5 h-0.5 rounded-full bg-slate-200 dark:bg-slate-800 overflow-hidden">
                  <div class="h-full bg-sky-500 transition-all duration-300" style="width: ${dl.progress}%"></div>
                </div>
              ` : ''}
            </td>
            <td class="text-right font-mono text-[11px] text-slate-500 dark:text-slate-400">
              ${formatBytes(item.totalSize ?? item.size)}
            </td>
            <td class="text-right text-[11px] font-mono ${replicaCount < 2 ? 'text-amber-600 dark:text-amber-400' : 'text-slate-500 dark:text-slate-400'}"
                title="${folder ? '持有全部子文件的设备数量' : '持有此文件的设备数量'}">${folder && !item.filesCount ? '—' : replicaCount}</td>
            <td class="pl-2 pr-2" data-stop-click>
              <div class="entry-actions">
                ${quickBtns}
              </div>
              ${touchMenu(item, targetRepo)}
            </td>
          </tr>
        `;
      }).join('');

      lucide.createIcons();
    }

    // ==========================================
    // 单击看索引、双击下载 / 展开、多选交互
    // ==========================================
    function handleRowClick(id, repoId, event) {
      closeContextMenu();
      if (state.android && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
        if (state.selectedIds.size) return toggleSelection(id);
        const item = findItemAcrossRepos(id)?.item;
        if (item?.type === 'file') return openLocalFile(id);
        if (item?.type === 'folder') return state.fileView === 'list'
          ? toggleFolderExpand(id, repoId, event) : openCardDirectory(id, event);
      }
      const rows = getVisibleFiles();

      if (event.shiftKey && state.lastClickedId) {
        const idxA = rows.findIndex(r => r.id === state.lastClickedId);
        const idxB = rows.findIndex(r => r.id === id);
        if (idxA !== -1 && idxB !== -1) {
          const [start, end] = idxA < idxB ? [idxA, idxB] : [idxB, idxA];
          if (!event.ctrlKey && !event.metaKey) state.selectedIds.clear();
          for (let i = start; i <= end; i++) {
            state.selectedIds.add(rows[i].id);
          }
        }
      } else if (event.ctrlKey || event.metaKey) {
        if (state.selectedIds.has(id)) {
          state.selectedIds.delete(id);
        } else {
          state.selectedIds.add(id);
        }
        state.lastClickedId = id;
      } else {
        state.selectedIds.clear();
        state.lastClickedId = id;
      }

      state.inspectedId = id;
      updateFloatingBar();
      updateRowColors();
      renderInspector();
    }

    function handleRowDblClick(id, repoId, event) {
      if (state.android) return;
      event.stopPropagation();
      const found = findItemAcrossRepos(id);
      if (!found) return;
      const { item } = found;

      if (item.type === 'folder') {
        if (state.fileView === 'list') toggleFolderExpand(id, repoId, event);
        else openCardDirectory(id, event);
        return;
      }

      // On the Web a server-side copy alone does not download to the browser.
      if (state.server) return openLocalFile(item.id);
      if (item.availability === 'cloud' && !state.activeDownloads[item.id]) {
        startDownload(item.id);
      } else {
        openLocalFile(item.id);
      }
    }

    function toggleFolderExpand(id, repoId, event) {
      if (event) event.stopPropagation();
      const found = findItemAcrossRepos(id);
      if (found && found.item.type === 'folder') {
        if (state.searchQuery.trim()) {
          if (!state.searchExpanded.delete(id)) state.searchExpanded.add(id);
        } else {
          found.item.expanded = !found.item.expanded;
        }
        renderFileTable();
      }
    }

    // Traverse each tree once, even when both a folder and its children are selected.
    function* selectedFiles() {
      function* visit(items, repo, parentSelected) {
        for (const item of items) {
          const selected = parentSelected || state.selectedIds.has(item.id);
          if (item.type === 'folder') yield* visit(item.children, repo, selected);
          else if (selected) yield { repo, item };
        }
      }
      for (const repo of state.repos) yield* visit(repo.files, repo, false);
    }

    function updateFloatingBar() {
      const bar = document.getElementById('floatingActionBar');
      const label = document.getElementById('selectedStatsText');
      if (!bar || !label) return;

      if (state.selectedIds.size === 0) {
        bar.classList.add('hidden');
        return;
      }

      let totalSize = 0, allowRelease = false, hasFull = false;
      for (const { item, repo } of selectedFiles()) {
        totalSize += item.size;
        if (repo.syncMode === 'full') hasFull = true;
        else allowRelease = true;
      }
      document.getElementById('batchFree').hidden = !allowRelease || hasFull;
      label.textContent = `已选 ${state.selectedIds.size} 项 · ${formatBytes(totalSize)}`;
      bar.classList.remove('hidden');
      lucide.createIcons();
    }

    function toggleSelection(id) {
      if (!state.selectedIds.delete(id)) state.selectedIds.add(id);
      state.lastClickedId = id;
      updateFloatingBar();
      updateRowColors();
    }

    function clearSelection() {
      state.selectedIds.clear();
      updateFloatingBar();
      renderFileTable();
    }

    function batchFreeSelected() {
      if (document.getElementById('batchFree').hidden) return;
      for (const id of state.selectedIds) {
        freeLocalSpace(id);
      }
      clearSelection();
    }

    // ==========================================
    // 下载与传输监控
    // ==========================================
    function toggleAlwaysOffline(fileId, event) {
      if (event) event.stopPropagation();
      const found = findItemAcrossRepos(fileId);
      if (found) return setAlwaysOffline(fileId, !found.item.alwaysOffline);
    }

    function toggleTransferDrawer() {
      state.transferDrawerOpen = !state.transferDrawerOpen;
      document.getElementById('transferBottomBar').classList.toggle('expanded', state.transferDrawerOpen);
      const body = document.getElementById('transferDrawerBody');
      const icon = document.getElementById('transferChevronIcon');
      body.classList.toggle('hidden', !state.transferDrawerOpen);
      icon.classList.toggle('rotate-180', state.transferDrawerOpen);
      renderTransferBar();
    }

    function setTransferTab(tab) {
      state.transferTab = tab;
      document.querySelectorAll('.ttab-btn').forEach(btn => {
        const active = btn.dataset.ttab === tab;
        btn.className = active
          ? 'ttab-btn px-2 py-0.5 rounded font-medium bg-white dark:bg-slate-900 text-slate-800 dark:text-white shadow-2xs'
          : 'ttab-btn px-2 py-0.5 rounded font-medium text-slate-500 dark:text-slate-400';
      });
      if (!state.transferDrawerOpen) {
        toggleTransferDrawer();
      } else {
        renderTransferBar();
      }
    }

    // ==========================================
    // 右侧属性与预览检视器 (Inspector)
    // ==========================================
    function availabilityControl(item) {
      if (findItemAcrossRepos(item.id)?.repo.syncMode === 'full') return '';
      const directory = item.type === 'folder';
      const local = fullyLocal(item) || (directory && item.filesCount === 0);
      const selected = item.alwaysOffline ? 'pinned' : local ? 'offline' :
        directory && item.localCount ? '' : 'online';
      const options = [
        ['online', '节省本机空间', '只移除本机副本，其他设备保留文件。再次下载需要持有文件的设备在线。'],
        ['offline', '下载到本机', '可按文件夹的闲置期限自动释放空间。'],
        ['pinned', '始终保存在此设备', '保留本机副本，不自动释放。'],
      ];
      const deadline = Number.isFinite(item.expiresMs)
        ? Math.max(0, Math.ceil((item.expiresMs - Date.now()) / 86400000)) : null;
      const retention = selected === 'offline' && deadline !== null
        ? '<p class="mt-2 text-[11px] text-slate-500">还有 ' + deadline + ' 天自动释放</p>' : '';
      return `<div class="rounded-xl border border-slate-200/80 dark:border-slate-800 p-3">
        <div>
          <span class="text-xs text-slate-500">本机存储</span>
          <div class="grid gap-1 mt-2 p-1 rounded-lg bg-slate-100 dark:bg-slate-800">
            ${options.map(([value, label, tooltip]) => `<button type="button" aria-pressed="${selected === value}"
              title="${tooltip}" data-action="setEntryAvailability" data-id="${item.id}" data-policy="${value}"
              class="px-2 py-1 rounded-md text-[11px] whitespace-nowrap ${selected === value ? 'bg-white dark:bg-slate-900 text-sky-600 dark:text-sky-400' : 'text-slate-500 dark:text-slate-400'}">${label}</button>`).join('')}
          </div>
          <p class="mt-2 text-[11px] text-slate-500">节省空间只移除本机副本，再次下载需要持有文件的设备在线。</p>
        </div>${retention}
      </div>`;
    }

    function drawInspector() {
      const container = document.getElementById('inspectorContent');
      if (!container) return;

      const found = state.inspectedId ? findItemAcrossRepos(state.inspectedId) : null;
      if (!found) {
        container.panelMarkup = null;
        container.innerHTML = `
          <div class="h-full flex flex-col items-center justify-center text-center text-slate-400 py-16">
            <i data-lucide="mouse-pointer-click" class="w-8 h-8 mb-2.5 opacity-30"></i>
            <span class="text-xs">选择文件或目录查看预览与属性</span>
          </div>
        `;
        lucide.createIcons();
        return;
      }

      const { item, repo } = found;
      const dl = state.activeDownloads[item.id];
      const unavailable = isFileUnavailable(item, repo);
      const isCloud = item.availability === 'cloud';

      let previewBox = '';
      if (item.type === 'folder') {
        container.panelMarkup = null;
        container.innerHTML = `<div class="rounded-xl bg-amber-500/8 border border-amber-500/20 p-5 flex flex-col items-center text-center">
          <i data-lucide="folder-open" class="w-10 h-10 text-amber-500 mb-2"></i>
          <span class="text-sm font-semibold break-all">${escapeText(item.name)}</span>
          <span class="mt-1 text-xs text-slate-500">${item.children.length} 个子项目</span>
        </div>
        <div class="mt-4 space-y-3">
          ${availabilityControl(item)}
          <div class="rounded-xl border border-slate-200 dark:border-slate-800 p-3 space-y-1 text-xs">
            <div class="break-all">${escapeText(item.path)}</div>
            <div class="text-slate-500">${item.filesCount} 个文件 · ${formatBytes(item.totalSize)}</div>
            <div class="text-slate-500">本地已保存 ${item.localCount} 个文件</div>
          </div>
        </div>`;
        lucide.createIcons();
        return;
      }
      if (item.previewImage) {
        previewBox = `<div class="rounded-xl overflow-hidden border border-slate-200/80 dark:border-slate-800 bg-slate-100 dark:bg-slate-900">
          <img src="${item.previewImage}" alt="${escapeText(item.name)}" class="w-full max-h-64 object-contain" />
        </div>`;
      } else if (item.previewAfterDownload) {
        previewBox = `<div class="rounded-xl bg-slate-100 dark:bg-slate-800 p-5 text-center text-xs text-slate-500">下载原图后可预览</div>`;
      } else if (item.previewError || (isCloud && item.contentPreview)) {
        previewBox = `<div class="rounded-xl bg-slate-100 dark:bg-slate-800 p-5 text-center text-xs text-slate-500">${escapeText(item.previewError || '下载文件后可预览')}</div>`;
      } else if (item.previewAudio) {
        previewBox = `
          <div class="rounded-xl border border-slate-200/80 dark:border-slate-800 bg-slate-50 dark:bg-slate-900 p-3.5 space-y-2">
            <div class="flex items-center justify-between text-[11px]">
              <span class="font-medium text-slate-700 dark:text-slate-200 flex items-center gap-1.5">
                <i data-lucide="audio-waveform" class="w-3.5 h-3.5 text-rust-500"></i> 本机试听 · 最长 15 秒
              </span>
              <span class="font-mono text-slate-400">${item.previewAudio.duration}</span>
            </div>
            <div class="flex items-center gap-px h-12 px-1" aria-label="试听片段波形">
              ${item.previewAudio.peaks.map(h => `
                <span class="flex-1 rounded-full bg-rust-500/70" style="height: ${h}%"></span>
              `).join('')}
            </div>
            <div class="text-[10px] text-slate-400 font-mono truncate">${item.previewAudio.codec} · ${item.previewAudio.sampleRate}</div>
          </div>
        `;
      } else if (item.previewCode) {
        previewBox = `
          <div class="rounded-xl border border-slate-200/80 dark:border-slate-800 bg-slate-950 p-3 overflow-hidden">
            <div class="flex items-center justify-between text-[10px] text-slate-400 mb-1.5">
              <span>${item.previewCode.truncated ? '前 32 KiB · 已截断' : '本机内容预览'}</span>
              <span class="font-mono uppercase">${escapeText(item.ext || 'TXT')}</span>
            </div>
            <pre class="text-[11px] font-mono text-slate-300 leading-relaxed max-h-64 overflow-auto whitespace-pre-wrap break-all">${escapeText(item.previewCode.content || '空文件')}</pre>
          </div>
        `;
      } else {
        previewBox = `
          <div class="rounded-xl bg-slate-100/70 dark:bg-slate-900 border border-slate-200/80 dark:border-slate-800 p-5 flex flex-col items-center justify-center text-center">
            <i data-lucide="${getFileIconName(item)}" class="w-9 h-9 text-slate-400 mb-2"></i>
            <span class="text-[11px] text-slate-400">${isCloud ? '本机仅保存文件索引' : '已缓存至本地'}</span>
          </div>
        `;
      }

      let activeDlSection = '';
      if (dl && downloadPhaseLabel(dl)) {
        activeDlSection = `<div class="rounded-xl bg-sky-500/5 border border-sky-500/20 p-3 text-xs space-y-2">
          <p>${dl.phase === 'waiting' ? '持有设备上线后将自动开始下载' : downloadPhaseLabel(dl)}</p>
          <button type="button" class="text-rose-500" data-action="cancelDownload" data-id="${item.id}">停止下载</button>
        </div>`;
      } else if (dl) {
        const dlSpeed = dl.speed ?? 0;
        const eta = dl.eta == null ? '估算中' : formatEta(dl.eta);
        activeDlSection = `
          <div class="rounded-xl bg-sky-500/5 border border-sky-500/20 p-3 space-y-2.5">
            <div class="flex items-center justify-between text-xs gap-2">
              <span class="font-medium text-sky-600 dark:text-sky-400 truncate">正在下载</span>
              <div class="flex items-center gap-1.5 font-mono text-[11px] text-sky-600 dark:text-sky-400 shrink-0">
                <span>${formatBytes(dlSpeed)}/s</span>
                <span class="opacity-50">·</span>
                <span>剩余 ${eta}</span>
                <span class="opacity-50">·</span>
                <span class="font-semibold">${Math.round(dl.progress)}%</span>
              </div>
            </div>
            <div class="h-1.5 rounded-full bg-slate-200 dark:bg-slate-800 overflow-hidden">
              <div class="h-full bg-sky-500 transition-all duration-300" style="width: ${dl.progress}%"></div>
            </div>
            <div class="space-y-1 pt-0.5">
              ${dl.sources.map(src => `
                <div class="flex items-center justify-between text-[11px]">
                  <div class="flex items-center gap-1.5">
                    <span class="w-2 h-2 rounded-full ${DEVICE_COLORS[src.name] || 'bg-sky-500'}"></span>
                    <span class="text-slate-600 dark:text-slate-300">${escapeText(src.name)}</span>
                  </div>
                  <span class="font-mono text-slate-500">${formatBytes(src.speed)}/s</span>
                </div>
              `).join('')}
            </div>
            <button
              data-action="cancelDownload" data-id="${item.id}"
              class="w-full py-1.5 px-3 rounded-lg text-xs font-medium flex items-center justify-center gap-1.5 bg-rose-500/10 hover:bg-rose-500 text-rose-600 dark:text-rose-400 hover:text-white transition-colors"
            >
              <i data-lucide="square" class="w-3 h-3 fill-current"></i>
              <span>停止下载</span>
            </button>
          </div>
        `;
      }

      const metaRows = Object.entries(item.meta || {}).map(([k, v]) => `
        <div class="flex items-center justify-between text-xs py-1">
          <span class="text-slate-400">${k}</span>
          <span class="font-mono text-slate-700 dark:text-slate-300">${v}</span>
        </div>
      `).join('');

      const devicesList = [...(item.devices || [])].sort().map(id => {
        const device = deviceInRepo(id, repo);
        const devName = deviceLabel(device, repo.devices);
        const online = device?.online;
        return `
          <div class="flex items-center justify-between text-xs py-1">
            <div class="flex items-center gap-2">
              <span class="w-2 h-2 rounded-full ${online ? (DEVICE_COLORS[devName] || 'bg-sky-500') : 'bg-slate-300 dark:bg-slate-700'}"></span>
              <span class="${online ? 'text-slate-700 dark:text-slate-200' : 'text-slate-400'}">${escapeText(devName)}</span>
            </div>
            <span class="text-[11px] ${device?.peerId && online ? 'text-emerald-500' : 'text-slate-400'}">${connectionLabel(device)}</span>
          </div>
        `;
      }).join('');

      const markup = `
        <div class="space-y-4">
          ${previewBox}

          <div>
            <div class="text-sm font-semibold text-slate-900 dark:text-white break-all">${escapeText(item.name)}</div>
            <div class="text-[11px] text-slate-400 mt-0.5">${escapeText(repo.name)} · 修改于 ${item.modified || '—'}</div>
          </div>

          ${item.type === 'file' ? `<div class="flex flex-wrap gap-2">
            <button class="settings-button" data-action="openFileHistory" data-id="${item.id}">版本历史</button>
            <button class="settings-button" data-action="openFileHistory" data-id="${item.id}" data-compare>与上一版比较</button>
          </div>` : ''}

          ${activeDlSection}

          ${availabilityControl(item)}

          <!-- 属性明细 -->
          <div class="rounded-xl border border-slate-200/80 dark:border-slate-800 p-3 divide-y divide-slate-100 dark:divide-slate-800/80">
            <div class="flex items-center justify-between text-xs py-1">
              <span class="text-slate-400">大小</span>
              <span class="font-mono text-slate-700 dark:text-slate-300">${formatBytes(item.size)}</span>
            </div>
            ${metaRows}
          </div>

          <!-- 持有节点 -->
          <div class="rounded-xl border border-slate-200/80 dark:border-slate-800 p-3 space-y-1">
            <div class="text-[11px] font-medium text-slate-400 mb-1">持有设备</div>
            ${unavailable ? `<span class="text-xs text-amber-600">${copyLabels[copyStatus(item, repo)]}</span>` : ''}
            ${devicesList}
          </div>
        </div>
      `;

      if (container.panelMarkup === markup) return;
      container.panelMarkup = markup;
      container.innerHTML = markup;
      lucide.createIcons();
    }

    // ==========================================
    // 右键上下文菜单
    // ==========================================
    function openContextMenu(fileId, repoId, event) {
      event.preventDefault();
      event.stopPropagation();
      const found = findItemAcrossRepos(fileId);
      if (!found) return;

      state.inspectedId = fileId;
      renderFileTable();
      renderInspector();

      const { item, repo } = found;
      const menu = document.getElementById('contextMenu');
      const folderBusy = state.android && item.children &&
        collectAllFiles(item.children).some(child => state.activeDownloads[child.id]);
      const multiple = state.selectedIds.has(item.id) && state.selectedIds.size > 1;
      const action = (label, icon, name, extra = '') => `<button type="button" data-action="${name}" data-close-menu
        data-id="${escapeText(fileId)}" ${extra} class="w-full px-3 py-1.5 text-left hover:bg-slate-100 dark:hover:bg-slate-800 flex items-center gap-2">
        <i data-lucide="${escapeText(icon)}" class="w-3.5 h-3.5"></i>${escapeText(label)}</button>`;
      menu.innerHTML = [
        [
          state.android ? `<div class="menu-filename">${escapeText(item.name)}</div>` : '',
          state.android ? action(state.selectedIds.has(fileId) ? '取消选中' : '多选', 'list-checks', 'toggleSelection') : '',
          ...(item.type === 'folder' ? host.plugins.folderActions(repo).map(({id, label, icon}) =>
            action(label, icon, 'openPluginFolder', `data-plugin="${escapeText(id)}"`)) : []),
          action('重命名', 'pencil', 'openRename'),
          state.android ? '' : action(state.server ? '查看服务器路径' : '在资源管理器中显示', 'folder-open', 'revealEntry'),
          action('属性', 'info', 'showEntryProperties'),
        ].join(''),
        item.type === 'file' ? action('本机历史版本', 'history', 'openFileHistory') : '',
        [
          folderBusy ? action('停止文件夹下载', 'square', 'stopFolderDownloads') : '',
          state.android && !folderBusy && !state.activeDownloads[fileId] && !fullyLocal(item) &&
            (item.type === 'file' || item.filesCount) && (!item.receiving || repo.received)
            ? action('下载到本机', 'download', 'startDownload') : '',
          state.activeDownloads[item.id] ? action('停止下载', 'square', 'cancelDownload') : '',
          item.alwaysOffline ? '' : action('保留本机副本', 'download', 'setEntryAvailability', 'data-policy="offline"'),
          action(pinActionLabel(item), 'pin', 'toggleAlwaysOffline'),
          repo.syncMode === 'full' ? '' : action('节省本机空间', 'cloud-off', 'setEntryAvailability', 'data-policy="online"'),
        ].join(''),
        !item.receiving ? action('在所有设备中删除', 'trash-2', 'openDelete', multiple ? 'data-selection' : '') : '',
      ].filter(Boolean).join('<hr class="my-1 border-slate-200 dark:border-slate-700">');
      menu.classList.remove('hidden');
      document.getElementById('menuShade').hidden = !state.android;
      menu.scrollTop = 0;
      menu.style.left = `${Math.min(event.clientX, window.innerWidth - 220)}px`;
      menu.style.top = `${Math.min(event.clientY, window.innerHeight - menu.offsetHeight - 8)}px`;
      lucide.createIcons();
    }

    function closeContextMenu() {
      document.getElementById('menuShade').hidden = true;
      document.getElementById('contextMenu')?.classList.add('hidden');
    }

    // ==========================================
    // 搜索与筛选
    // ==========================================
    function handleSearchInput(val) {
      if (val.trim() && state.home) {
        setHome(false);
        renderSidebar();
        renderInspector();
      }
      state.searchQuery = val;
      state.searchExpanded.clear();
      renderFilterControls();
      document.getElementById('clearSearchBtn').classList.toggle('hidden', !val.trim());
      if (state.settingsScope) closeSettings();
      renderFileTable();
    }

    function clearSearch() {
      document.getElementById('globalSearchInput').value = '';
      handleSearchInput('');
    }

    function setStatusFilter(filter) {
      state.statusFilter = filter;
      renderFilterControls();
      renderFileTable();
    }

    function setReplicaOp(op) {
      state.replicaOp = op;
      const input = document.getElementById('replicaCountInput');
      if (op === 'all') {
        state.replicaValue = '';
        if (input) input.value = '';
      } else if (state.replicaValue === '') {
        state.replicaValue = '1';
        if (input) input.value = '1';
        input?.focus();
      }
      renderFilterControls();
      renderFileTable();
    }

    function setReplicaValue(val) {
      const trimmed = String(val).trim();
      state.replicaValue = trimmed;
      if (trimmed !== '' && state.replicaOp === 'all') {
        state.replicaOp = 'eq';
      } else if (trimmed === '') {
        state.replicaOp = 'all';
      }
      renderFilterControls();
      renderFileTable();
    }

    function setDeviceFilter(index) {
      state.deviceFilter = filterDevices()[index - 1]?.id ?? 'all';
      renderFilterControls();
      renderFileTable();
    }

    function setSortBy(sortKey) {
      state.sortBy = sortKey;
      renderFilterControls();
      renderFileTable();
    }

    function setSortOrder(order) {
      state.sortOrder = order;
      renderFilterControls();
      renderFileTable();
    }

    function toggleFilterPopover() {
      state.filterPopoverOpen = !state.filterPopoverOpen;
      const popover = document.getElementById('filterPopover');
      if (popover) {
        popover.classList.toggle('hidden', !state.filterPopoverOpen);
        if (state.filterPopoverOpen) {
          renderFilterControls();
          lucide.createIcons();
        }
      }
    }

    function closeFilterPopover() {
      state.filterPopoverOpen = false;
      document.getElementById('filterPopover')?.classList.add('hidden');
    }

    function resetAllFilters() {
      state.statusFilter = 'all';
      state.replicaOp = 'all';
      state.replicaValue = '';
      state.deviceFilter = 'all';
      state.sortBy = 'default';
      state.sortOrder = 'asc';
      const input = document.getElementById('replicaCountInput');
      if (input) input.value = '';
      renderFilterControls();
      renderFileTable();
    }

    function renderFilterControls() {
      const devices = filterDevices();
      if (!devices.some(device => device.id === state.deviceFilter)) state.deviceFilter = 'all';
      const hasReplicaFilter = state.replicaOp !== 'all' && state.replicaValue !== '' && !Number.isNaN(Number(state.replicaValue));
      const activeCount = [
        state.statusFilter !== 'all',
        hasReplicaFilter,
        state.deviceFilter !== 'all',
        state.sortBy !== 'default' || state.sortOrder !== 'asc'
      ].filter(Boolean).length;

      const badge = document.getElementById('filterActiveBadge');
      const triggerBtn = document.getElementById('filterTriggerBtn');
      if (badge && triggerBtn) {
        if (activeCount > 0) {
          badge.textContent = String(activeCount);
          badge.classList.remove('hidden');
          triggerBtn.classList.add('border-rust-500/60', 'bg-rust-500/5');
        } else {
          badge.classList.add('hidden');
          triggerBtn.classList.remove('border-rust-500/60', 'bg-rust-500/5');
        }
      }

      document.querySelectorAll('th[data-column]').forEach(th => {
        th.setAttribute('aria-sort', th.dataset.column !== state.sortBy ? 'none' :
          state.sortOrder === 'asc' ? 'ascending' : 'descending');
      });
      document.querySelectorAll('#sortOptionGroup .sort-btn').forEach(btn => {
        const active = btn.dataset.sort === state.sortBy;
        btn.className = active
          ? 'sort-btn px-2 py-1.5 rounded-lg text-center text-[11px] font-medium bg-rust-500/10 text-rust-600 dark:text-rust-400 border border-rust-500/30'
          : 'sort-btn px-2 py-1.5 rounded-lg text-center text-[11px] font-medium bg-slate-100/80 dark:bg-slate-800/80 text-slate-600 dark:text-slate-300 hover:bg-slate-200/70 dark:hover:bg-slate-700/70';
      });

      document.querySelectorAll('#sortOrderGroup .order-btn').forEach(btn => {
        const active = btn.dataset.order === state.sortOrder;
        btn.className = active
          ? 'order-btn px-2 py-0.5 rounded-md text-[10px] font-medium bg-white dark:bg-slate-900 text-slate-800 dark:text-white shadow-2xs'
          : 'order-btn px-2 py-0.5 rounded-md text-[10px] font-medium text-slate-500 dark:text-slate-400';
      });

      document.querySelectorAll('#filterStatusGroup .filter-btn').forEach(btn => {
        const active = btn.dataset.filter === state.statusFilter;
        btn.className = active
          ? 'filter-btn px-2 py-1 rounded-md text-[11px] font-medium bg-slate-900 dark:bg-white text-white dark:text-slate-900'
          : 'filter-btn px-2 py-1 rounded-md text-[11px] font-medium bg-slate-100 dark:bg-slate-800 text-slate-600 dark:text-slate-300 hover:bg-slate-200/70 dark:hover:bg-slate-700';
      });

      document.querySelectorAll('#filterReplicaOpGroup .repop-btn').forEach(btn => {
        const active = btn.dataset.repop === state.replicaOp;
        const isSymbol = btn.dataset.repop !== 'all';
        btn.className = active
          ? `repop-btn ${isSymbol ? 'px-2.5 font-mono' : 'px-2'} py-1 rounded-md text-[11px] font-medium bg-white dark:bg-slate-900 text-slate-900 dark:text-white shadow-2xs`
          : `repop-btn ${isSymbol ? 'px-2.5 font-mono' : 'px-2'} py-1 rounded-md text-[11px] font-medium text-slate-500 dark:text-slate-400 hover:text-slate-800 dark:hover:text-slate-200`;
      });

      const deviceGroup = document.getElementById('filterDeviceGroup');
      if (deviceGroup) {
        const devOptions = [{ id: 'all', label: '全部设备' },
          ...devices.map(d => ({ id: d.id, label: deviceLabel(d, devices) }))];
        deviceGroup.innerHTML = devOptions.map((opt, index) => {
          const active = state.deviceFilter === opt.id;
          const cls = active
            ? 'px-2 py-1 rounded-md text-[11px] font-medium bg-slate-900 dark:bg-white text-white dark:text-slate-900'
            : 'px-2 py-1 rounded-md text-[11px] font-medium bg-slate-100 dark:bg-slate-800 text-slate-600 dark:text-slate-300 hover:bg-slate-200/70 dark:hover:bg-slate-700';
          return `<button type="button" title="${escapeText(opt.id)}" data-action="setDeviceFilter" data-index="${index}" class="${cls}">${escapeText(opt.label)}</button>`;
        }).join('');
      }
    }

    function toggleUnavailableFilter() {
      setStatusFilter(state.statusFilter === 'unavailable' ? 'all' : 'unavailable');
    }

    // ==========================================
    // 独立设置视图控制
    // ==========================================
    // Native clicks and Space toggle the switch. A horizontal drag chooses
    // the end state explicitly, including a drag back to the starting side.
    document.addEventListener('pointerdown', event => {
      const input = event.target;
      if (!event.isPrimary || event.button !== 0 || !input.matches('input.switch:enabled')) return;
      const start = event.clientX;
      const travel = input.offsetWidth - input.offsetHeight;
      if (travel <= 0) return;
      input.setPointerCapture(event.pointerId);
      const move = e => {
        const dx = e.clientX - start;
        if (!input.hasAttribute('data-drag') && Math.abs(dx) < 5) return;
        const offset = Math.max(0, Math.min(travel, (input.checked ? travel : 0) + dx));
        input.dataset.drag = String(offset >= travel / 2);
        input.style.setProperty('--offset', offset + 'px');
      };
      const finish = e => {
        input.removeEventListener('pointermove', move);
        input.removeEventListener('pointerup', finish);
        input.removeEventListener('lostpointercapture', finish);
        const drag = input.dataset.drag;
        delete input.dataset.drag;
        input.style.removeProperty('--offset');
        if (e.type !== 'pointerup' || drag == null) return;
        const cancel = click => click.preventDefault();
        if (input.checked !== (drag === 'true')) input.click();
        input.addEventListener('click', cancel, {once:true});
        setTimeout(() => input.removeEventListener('click', cancel), 0);
      };
      input.addEventListener('pointermove', move);
      input.addEventListener('pointerup', finish);
      input.addEventListener('lostpointercapture', finish);
    });

    function highlightSettings() {
      if (!state.settingsScope) return;
      const pane = document.getElementById('settingsScrollContainer');
      for (const nav of document.querySelectorAll('#settingsView nav')) {
        if (!nav.clientWidth) continue;
        const visible = [...nav.querySelectorAll('[data-section], a')].filter(tab => tab.offsetWidth);
        const top = pane.getBoundingClientRect().top + 36;
        const end = pane.scrollTop > 0 && pane.scrollTop + pane.clientHeight >= pane.scrollHeight - 1;
        const active = visible.filter(tab => {
          const target = document.getElementById(tab.dataset.section || tab.hash.slice(1));
          return target?.offsetHeight && (end || target.getBoundingClientRect().top <= top);
        }).pop() || visible[0];
        if (!active || active.hasAttribute('aria-current')) continue;
        for (const tab of visible) tab.removeAttribute('aria-current');
        active.setAttribute('aria-current', 'location');
        if (nav.scrollWidth > nav.clientWidth) {
          const rect = active.getBoundingClientRect();
          const edge = nav.getBoundingClientRect();
          nav.scrollLeft += Math.min(0, rect.left - edge.left) + Math.max(0, rect.right - edge.right);
        }
      }
    }

    function jumpSettings(id) {
      document.getElementById(id).scrollIntoView({ block: 'start' });
    }

    function showSettings(scope) {
      if (scope !== 'repo') clearServiceSettings();
      closeDrawers();
      state.settingsScope = scope;
      document.body.classList.add('in-settings');
      document.getElementById('browserView').classList.add('hidden');
      document.getElementById('rightSidebar').classList.add('hidden');
      document.getElementById('settingsView').classList.remove('hidden');
      document.getElementById('settingsTitle').textContent = scope === 'app' ? '软件设置' : '文件夹设置';
      document.querySelectorAll('[data-settings-scope]').forEach(panel => {
        panel.hidden = panel.dataset.settingsScope !== scope;
      });
      const pane = document.getElementById('settingsScrollContainer');
      pane.scrollTop = 0;
      pane.onscroll = highlightSettings;
      highlightSettings();
    }

    function closeSettings() {
      clearServiceSettings();
      releaseComparison();
      state.settingsScope = null;
      document.body.classList.remove('in-settings');
      document.getElementById('browserView').classList.remove('hidden');
      document.getElementById('rightSidebar').classList.remove('hidden');
      document.getElementById('settingsView').classList.add('hidden');
      renderFileTable();
      renderInspector();
    }

    function closeRepoMenus(except) {
      document.querySelectorAll('.repo-menu[open]').forEach(menu => {
        if (menu !== except) menu.open = false;
      });
    }

    function openIpConnectModal() {
      closeRepoMenus();
      document.getElementById('ipConnectModal').showModal();
      document.getElementById(state.android ? 'scanInvitation' : 'ipAddressInput').focus();
    }

    function closeIpConnectModal() {
      document.getElementById('ipConnectModal').close();
    }

    document.addEventListener('toggle', ({ target }) => {
      if (!target.open || !target.matches('.android.compact #repoListContainer .repo-menu')) return;
      const list = target.closest('#repoListContainer').getBoundingClientRect();
      const trigger = target.getBoundingClientRect();
      const panel = target.querySelector('div');
      const above = trigger.top - list.top;
      const below = list.bottom - trigger.bottom;
      panel.style.maxHeight = '';
      const upwards = below < panel.offsetHeight + 8 && above > below;
      panel.classList.toggle('opens-up', upwards);
      panel.style.maxHeight = Math.max(0, (upwards ? above : below) - 8) + 'px';
    }, true);

    // 文件行的自定义菜单在 body 处理并停止冒泡。
    document.addEventListener('contextmenu', event => {
      if (event.defaultPrevented) return;
      closeContextMenu();
      closeRepoMenus();
      if (!event.target.isContentEditable && !event.target.closest('input, textarea')) event.preventDefault();
    });

    byId('fileCardView').addEventListener('keydown', event => {
      if (event.key !== 'Enter' || !event.target.matches('.file-card')) return;
      handleRowDblClick(event.target.dataset.entryId, event.target.dataset.repoId, event);
    });

    // 全局键盘快捷键与点击空白关闭菜单
    document.addEventListener('click', (event) => {
      closeRepoMenus(event.target.closest('.repo-menu'));
      closeContextMenu();
      closeFilterPopover();
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !document.querySelector('dialog[open]')) {
        closeDrawers();
        const menu = document.querySelector('.repo-menu[open]');
        menu?.querySelector('summary').focus();
        closeRepoMenus();
        closeContextMenu();
        closeFilterPopover();
        clearSelection();
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a' && !state.home && !state.settingsScope && !document.querySelector('dialog[open]') && !document.activeElement.matches('input, textarea, select, [contenteditable]')) {
        e.preventDefault();
        getVisibleFiles().forEach(r => state.selectedIds.add(r.id));
        updateFloatingBar();
        renderFileTable();
      }
    });

    return {
      state, coverage, getActiveRepo, findItemAcrossRepos, collectAllFiles, selectedFiles, deviceInRepo, deviceLabel,
      escapeText, formatBytes, downloadPhaseLabel, getVisibleFiles, filterDevices, flattenFiles,
      renderSidebar, renderFileTable, renderFileCards, renderFilterControls, renderInspector,
      clearPreviews, cardBlob, updateDrawerShade, updateFloatingBar, androidBack,
      initTheme, cycleTheme, toggleTheme, setHome, showSyncHome, selectRepo, browseRepo,
      toggleRepoDevices, toggleLeftSidebar, toggleRightSidebar, closeDrawers, openCardDirectory,
      handleRowClick, handleRowDblClick, openContextMenu, closeContextMenu, toggleFolderExpand,
      setFileView, sortColumn, setSortBy, setSortOrder, setStatusFilter, setReplicaOp, setReplicaValue,
      setDeviceFilter, handleSearchInput, clearSearch, resetAllFilters, toggleUnavailableFilter,
      toggleFilterPopover, closeFilterPopover, toggleSelection, clearSelection, batchFreeSelected,
      toggleAlwaysOffline, toggleTransferDrawer, setTransferTab, jumpSettings, showSettings,
      closeSettings, closeRepoMenus, openIpConnectModal, closeIpConnectModal,
    };
}
