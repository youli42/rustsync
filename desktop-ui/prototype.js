// ==========================================
    // 原版 Web 界面的交互和渲染
    // ==========================================
    const DEVICE_COLORS = {
      '本机': 'bg-rust-500',
      'NAS-Linux': 'bg-emerald-500',
      'Workstation-B': 'bg-sky-500',
      'MacBook-Pro': 'bg-indigo-500',
      'Pixel-8': 'bg-amber-500'
    };

    const state = {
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
      filterPopoverOpen: false,
      searchQuery: '',
      settingsOpen: false,
      leftCollapsed: false,
      rightCollapsed: false,
      transferDrawerOpen: false,
      transferTab: 'overview',
      totalSyncedBytes: 0,
      speedHistory: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
      activeDownloads: {},
      pendingStorageFormat: null,
      newRepoDraft: { backend: 'local', blockStorage: false },
      indexStats: {
        offlineThumb: true,
        extMeta: false,
        metaMb: 0,
        thumbMb: 0
      },
      repos: []
    };

    // ==========================================
    // 基础工具函数
    // ==========================================
    const emptyRepo = {
      id: '', name: '同步文件夹', backend: 'local', blockStorage: false, localPath: '',
      encrypted: true, repoPassword: '', devices: [], files: []
    };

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

    function flattenFiles(items, depth = 0, parentExpanded = true) {
      let res = [];
      for (const item of items) {
        if (parentExpanded) {
          res.push({ ...item, _depth: depth });
        }
        if (item.type === 'folder' && item.children) {
          res = res.concat(flattenFiles(item.children, depth + 1, parentExpanded && !!item.expanded));
        }
      }
      return res;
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

    function deviceInRepo(name, repo) {
      return (repo.devices || []).find(device => device.name === name);
    }

    function connectionLabel(device) {
      if (device?.name === '本机') return '本机';
      return device?.online ? 'P2P 直连' : '未连接';
    }

    function isFileUnavailable(item, repo) {
      if (item.availability !== 'cloud' || !item.devices?.length) return false;
      return item.devices.every(name => repo.devices.find(device => device.name === name)?.online === false);
    }

    function getFileIconName(ext) {
      const map = {
        rs: 'file-code-2',
        toml: 'file-cog',
        md: 'file-text',
        pdf: 'file-text',
        xlsx: 'file-spreadsheet',
        png: 'image',
        exr: 'image',
        m4a: 'file-audio',
        mp4: 'file-video',
        fbx: 'box'
      };
      return map[ext] || 'file';
    }

    function getVisibleFiles() {
      const repo = getActiveRepo();
      const q = state.searchQuery.trim().toLowerCase();
      const hasReplicaFilter = state.replicaOp !== 'all' && state.replicaValue !== '' && !Number.isNaN(Number(state.replicaValue));
      const isFlatMode = Boolean(q) || state.sortBy !== 'default' || state.statusFilter !== 'all' || hasReplicaFilter || state.deviceFilter !== 'all';

      let rows = [];
      if (q) {
        for (const r of state.repos) {
          for (const item of collectAllFiles(r.files)) {
            if (item.name.toLowerCase().includes(q)) {
              rows.push({ ...item, _depth: 0, _repo: r });
            }
          }
        }
      } else if (isFlatMode) {
        rows = collectAllFiles(repo.files)
          .filter(item => item.type === 'file')
          .map(item => ({ ...item, _depth: 0 }));
      } else {
        rows = flattenFiles(repo.files);
      }

      if (state.statusFilter !== 'all') {
        rows = rows.filter(item => {
          const targetRepo = item._repo || repo;
          const unavailable = isFileUnavailable(item, targetRepo);
          if (state.statusFilter === 'unavailable') return unavailable;
          if (state.statusFilter === 'offline') return !!item.alwaysOffline;
          if (state.statusFilter === 'local') return item.availability === 'local';
          if (state.statusFilter === 'cloud') return item.availability === 'cloud' && !unavailable;
          return true;
        });
      }

      if (hasReplicaFilter) {
        const targetN = Number(state.replicaValue);
        rows = rows.filter(item => {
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

      if (state.sortBy !== 'default') {
        const dir = state.sortOrder === 'desc' ? -1 : 1;
        rows = [...rows].sort((a, b) => {
          if (state.sortBy === 'replicas') {
            const diff = (a.devices || []).length - (b.devices || []).length;
            return diff !== 0 ? diff * dir : ((a.size || 0) - (b.size || 0)) * dir;
          }
          if (state.sortBy === 'size') {
            return ((a.size || 0) - (b.size || 0)) * dir;
          }
          if (state.sortBy === 'name') {
            return a.name.localeCompare(b.name, 'zh-CN') * dir;
          }
          return 0;
        });
      }

      return rows;
    }

    // ==========================================
    // 主题与侧边栏折叠
    // ==========================================
    function initTheme() {
      const saved = localStorage.getItem('rustsync-theme');
      const prefersDark = window.matchMedia('(prefers-color-scheme: dark)').matches;
      const isDark = saved ? saved === 'dark' : prefersDark;
      document.documentElement.classList.toggle('dark', isDark);
      updateThemeIcon();
    }

    function toggleTheme() {
      const isDark = document.documentElement.classList.toggle('dark');
      localStorage.setItem('rustsync-theme', isDark ? 'dark' : 'light');
      updateThemeIcon();
    }

    function updateThemeIcon() {
      const isDark = document.documentElement.classList.contains('dark');
      const icon = document.getElementById('themeIcon');
      if (icon) {
        icon.setAttribute('data-lucide', isDark ? 'sun' : 'moon');
        lucide.createIcons();
      }
    }

    function toggleLeftSidebar() {
      state.leftCollapsed = !state.leftCollapsed;
      const el = document.getElementById('leftSidebar');
      el.classList.toggle('w-60', !state.leftCollapsed);
      el.classList.toggle('w-0', state.leftCollapsed);
      el.classList.toggle('border-r', !state.leftCollapsed);
    }

    function toggleRightSidebar() {
      state.rightCollapsed = !state.rightCollapsed;
      const el = document.getElementById('rightSidebar');
      el.classList.toggle('w-72', !state.rightCollapsed);
      el.classList.toggle('w-0', state.rightCollapsed);
      el.classList.toggle('p-4', !state.rightCollapsed);
      el.classList.toggle('p-0', state.rightCollapsed);
      el.classList.toggle('border-l', !state.rightCollapsed);
    }

    // ==========================================
    // 左侧边栏渲染
    // ==========================================
    function renderSidebar() {
      const container = document.getElementById('repoListContainer');
      if (!container) return;

      container.innerHTML = state.repos.map(repo => {
        const isActive = repo.id === state.activeRepoId;
        const remoteDevices = repo.devices.filter(device => device.peerId);
        const directCount = remoteDevices.filter(device => device.online).length;

        const devicesHtml = repo.expandedInSidebar ? `
          <div class="pl-6 pr-2 py-1 space-y-1">
            ${repo.devices.map(dev => `
              <div class="flex items-center justify-between gap-1 text-[11px] py-0.5 text-slate-500 dark:text-slate-400" ${dev.peerId ? `data-peer-id="${escapeText(dev.peerId)}"` : ''}>
                <div class="flex items-center gap-1.5 min-w-0">
                  <span class="w-1.5 h-1.5 rounded-full ${dev.online ? (DEVICE_COLORS[dev.name] || 'bg-emerald-500') : 'bg-slate-300 dark:bg-slate-700'} shrink-0"></span>
                  <span class="truncate ${dev.online ? 'text-slate-700 dark:text-slate-300' : 'opacity-60'}" title="${escapeText(dev.peerId ?? dev.name)}">${escapeText(dev.name)}</span>
                </div>
                ${dev.peerId ? `<span class="shrink-0 text-[10px] ${dev.online ? 'text-emerald-600 dark:text-emerald-400' : 'text-slate-400'}">${connectionLabel(dev)}</span>` : ''}
              </div>
            `).join('')}
          </div>
        ` : '';

        return `
          <div class="rounded-xl ${isActive ? 'bg-white dark:bg-slate-800/90 shadow-2xs' : 'hover:bg-white/60 dark:hover:bg-slate-800/40'} transition-colors">
            <div data-on-click="selectRepo('${repo.id}')" class="px-2.5 py-2 flex items-center justify-between cursor-pointer">
              <div class="flex items-center gap-1.5 min-w-0">
                <button data-on-click="toggleRepoDevices('${repo.id}', event)" class="p-0.5 rounded hover:bg-slate-200/70 dark:hover:bg-slate-700 text-slate-400">
                  <i data-lucide="${repo.expandedInSidebar ? 'chevron-down' : 'chevron-right'}" class="w-3 h-3"></i>
                </button>
                <i data-lucide="folder-sync" class="w-3.5 h-3.5 ${isActive ? 'text-rust-500' : 'text-slate-400'} shrink-0"></i>
                <span class="text-xs font-medium truncate">${escapeText(repo.name)}</span>
              </div>
              <div class="flex items-center gap-1.5 shrink-0">
                ${repo.blockStorage && repo.repoPassword ? '<i data-lucide="key-round" class="w-3 h-3 text-amber-500/80" title="已设仓库密码"></i>' : ''}
                ${remoteDevices.length ? `<span class="text-[10px] font-mono px-1.5 py-0.5 rounded bg-slate-200/60 dark:bg-slate-900 text-slate-500 dark:text-slate-400" title="已直连 / 已知远端设备">
                  ${directCount}/${remoteDevices.length}
                </span>` : ''}
              </div>
            </div>
            ${devicesHtml}
          </div>
        `;
      }).join('');

      lucide.createIcons();
    }

    function selectRepo(repoId) {
      state.activeRepoId = repoId;
      state.selectedIds.clear();
      state.deviceFilter = 'all';
      updateFloatingBar();
      const repo = getActiveRepo();
      state.inspectedId = repo.files[0]?.id ?? null;
      renderSidebar();
      if (state.settingsOpen) {
        loadRepoSettingsForm(repoId);
      } else {
        renderFilterControls();
        renderFileTable();
        renderInspector();
      }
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
      const pillEl = document.getElementById('currentRepoBackendPill');
      const lockEl = document.getElementById('currentRepoLockIcon');
      const healthEl = document.getElementById('repoHealthPill');

      if (titleEl) {
        titleEl.textContent = state.searchQuery.trim() ? `跨设备搜索: "${state.searchQuery.trim()}"` : repo.name;
      }
      if (pillEl) {
        pillEl.textContent = `${repo.backend.toUpperCase()} · ${repo.blockStorage ? '去重' : '文件'}`;
      }
      if (lockEl) {
        lockEl.classList.remove('hidden');
        lockEl.title = repo.blockStorage && repo.repoPassword
          ? '端到端加密已开启 · 已配置仓库访问密码'
          : '端到端传输加密已默认开启';
      }

      if (healthEl) {
        const unavailableCount = collectAllFiles(repo.files).filter(f => f.type === 'file' && isFileUnavailable(f, repo)).length;
        if (unavailableCount > 0) {
          healthEl.className = 'inline-flex items-center gap-1.5 text-[11px] font-medium px-2 py-0.5 rounded-full bg-amber-500/10 text-amber-600 dark:text-amber-400 hover:bg-amber-500/20 transition-colors';
          healthEl.innerHTML = `<span class="w-1.5 h-1.5 rounded-full bg-amber-500"></span><span>${unavailableCount} 项无法使用</span>`;
        } else if (repo.id === 'incoming') {
          healthEl.className = 'inline-flex items-center gap-1.5 text-[11px] font-medium px-2 py-0.5 rounded-full bg-slate-100 dark:bg-slate-800 text-slate-500 dark:text-slate-400';
          healthEl.innerHTML = '<span class="w-1.5 h-1.5 rounded-full bg-slate-400"></span><span>已同步索引</span>';
        } else {
          healthEl.className = 'inline-flex items-center gap-1.5 text-[11px] font-medium px-2 py-0.5 rounded-full bg-emerald-500/10 text-emerald-600 dark:text-emerald-400 hover:bg-emerald-500/20 transition-colors';
          healthEl.innerHTML = `<span class="w-1.5 h-1.5 rounded-full bg-emerald-500"></span><span>可完整还原</span>`;
        }
      }
    }

    function renderFileTable() {
      renderRepoHeader();
      const tbody = document.getElementById('fileTableBody');
      const emptyState = document.getElementById('emptyState');
      if (!tbody || !emptyState) return;

      const repo = getActiveRepo();
      const rows = getVisibleFiles();

      if (rows.length === 0) {
        tbody.innerHTML = '';
        emptyState.classList.remove('hidden');
        emptyState.classList.add('flex');
        lucide.createIcons();
        return;
      }

      emptyState.classList.add('hidden');
      emptyState.classList.remove('flex');

      tbody.innerHTML = rows.map(item => {
        const targetRepo = item._repo || repo;
        const dl = state.activeDownloads[item.id];
        const unavailable = isFileUnavailable(item, targetRepo);
        const isCloud = item.availability === 'cloud' && !dl;
        const isSelected = state.selectedIds.has(item.id);
        const isInspected = state.inspectedId === item.id;
        const indentPx = (item._depth || 0) * 18;

        let statusBadge = '';
        if (dl) {
          const dlTotalSpeed = dl.sources.reduce((sum, s) => sum + s.speed, 0);
          const remBytes = Math.max(0, (item.size || 0) * (1 - dl.progress / 100));
          const dlEtaSec = dlTotalSpeed > 0 ? Math.ceil(remBytes / dlTotalSpeed) : 0;
          statusBadge = `
            <span class="inline-flex items-center gap-1.5 px-1.5 py-0.5 rounded bg-sky-500/10 text-[10px] font-mono text-sky-600 dark:text-sky-400 shrink-0">
              <span>${formatBytes(dlTotalSpeed)}/s</span>
              <span class="opacity-50">·</span>
              <span>剩余 ${formatEta(dlEtaSec)}</span>
              <span class="opacity-50">·</span>
              <span class="font-semibold">${Math.round(dl.progress)}%</span>
            </span>
          `;
        } else if (unavailable) {
          statusBadge = `<span class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-amber-500/10 text-[10px] font-medium text-amber-600 dark:text-amber-400 shrink-0" title="持有设备均离线，暂无法使用"><i data-lucide="alert-circle" class="w-3 h-3"></i>无法使用</span>`;
        } else if (item.alwaysOffline) {
          statusBadge = `<span class="inline-flex items-center gap-0.5 text-[10px] font-medium text-emerald-600 dark:text-emerald-400 shrink-0" title="始终可用"><i data-lucide="check-circle-2" class="w-3.5 h-3.5 fill-emerald-500/15"></i></span>`;
        } else if (item.availability === 'local') {
          statusBadge = `<span class="inline-flex items-center gap-0.5 text-[10px] text-emerald-500 shrink-0" title="本地可用"><i data-lucide="check-circle-2" class="w-3.5 h-3.5"></i></span>`;
        } else {
          statusBadge = `<span class="inline-flex items-center gap-0.5 text-[10px] text-sky-500 shrink-0" title="在线可用"><i data-lucide="cloud" class="w-3.5 h-3.5"></i></span>`;
        }

        const dotsHtml = (item.devices || []).map(devName => {
          const device = deviceInRepo(devName, targetRepo);
          const online = device?.online;
          const colorCls = online ? (DEVICE_COLORS[devName] || 'bg-sky-500') : 'bg-slate-300 dark:bg-slate-700 opacity-50';
          return `<span class="w-2 h-2 rounded-full ${colorCls}" title="${escapeText(devName)} (${connectionLabel(device)})"></span>`;
        }).join('');
        const replicaCount = (item.devices || []).length;

        const quickBtns = dl ? `
          <button data-on-click="cancelDownload('${item.id}', event)" class="inline-flex items-center gap-1 px-2 py-1 rounded-md text-[11px] font-medium bg-rose-500/10 text-rose-600 dark:text-rose-400 hover:bg-rose-500 hover:text-white transition-colors" title="停止下载">
            <i data-lucide="square" class="w-3 h-3 fill-current"></i>
            <span>停止</span>
          </button>
        ` : unavailable ? `
          <span class="p-1 text-amber-500/70 cursor-not-allowed" title="持有设备均离线">
            <i data-lucide="wifi-off" class="w-3.5 h-3.5"></i>
          </span>
        ` : isCloud ? `
          <button data-on-click="startDownload('${item.id}', event)" class="p-1 rounded-md text-sky-500 hover:bg-sky-500/10" title="下载到本地">
            <i data-lucide="download" class="w-3.5 h-3.5"></i>
          </button>
        ` : `
          <button data-on-click="toggleAlwaysOffline('${item.id}', event)" class="p-1 rounded-md ${item.alwaysOffline ? 'text-indigo-500 bg-indigo-500/10' : 'text-slate-400 hover:text-indigo-500 hover:bg-slate-100 dark:hover:bg-slate-800'}" title="${item.alwaysOffline ? '取消始终可用' : '设为始终可用'}">
            <i data-lucide="pin" class="w-3.5 h-3.5"></i>
          </button>
          ${!item.alwaysOffline ? `
            <button data-on-click="freeLocalSpace('${item.id}', event)" class="p-1 rounded-md text-slate-400 hover:text-sky-500 hover:bg-slate-100 dark:hover:bg-slate-800" title="释放空间">
              <i data-lucide="cloud-off" class="w-3.5 h-3.5"></i>
            </button>
          ` : ''}
        `;

        const rowBg = isSelected
          ? 'bg-rust-500/8 dark:bg-rust-500/15'
          : isInspected
            ? 'bg-slate-100/80 dark:bg-slate-800/60'
            : 'hover:bg-slate-50 dark:hover:bg-slate-900/50';

        const iconName = item.type === 'folder' ? (item.expanded ? 'folder-open' : 'folder') : getFileIconName(item.ext);
        const iconColor = item.type === 'folder'
          ? 'text-amber-500'
          : isCloud
            ? 'text-slate-400 dark:text-slate-500'
            : 'text-rust-500';

        return `
          <tr
            data-on-click="handleRowClick('${item.id}', '${targetRepo.id}', event)"
            data-on-dblclick="handleRowDblClick('${item.id}', '${targetRepo.id}', event)"
            data-on-contextmenu="openContextMenu('${item.id}', '${targetRepo.id}', event)"
            class="group cursor-pointer transition-colors ${rowBg} ${isCloud && !unavailable ? 'opacity-80 hover:opacity-100' : ''}"
          >
            <td class="py-2.5 pl-6 pr-3">
              <div class="flex items-center gap-2 min-w-0" style="padding-left: ${indentPx}px">
                ${item.type === 'folder' ? `
                  <button data-on-click="toggleFolderExpand('${item.id}', '${targetRepo.id}', event)" class="p-0.5 rounded hover:bg-slate-200/70 dark:hover:bg-slate-800 text-slate-400 shrink-0">
                    <i data-lucide="${item.expanded ? 'chevron-down' : 'chevron-right'}" class="w-3.5 h-3.5"></i>
                  </button>
                ` : '<span class="w-4.5 shrink-0"></span>'}
                <i data-lucide="${iconName}" class="w-4 h-4 ${iconColor} shrink-0"></i>
                <span class="text-xs font-medium truncate ${isCloud ? 'text-slate-500 dark:text-slate-400' : 'text-slate-800 dark:text-slate-200'}">${escapeText(item.name)}</span>
                ${state.searchQuery.trim() && item._repo ? `<span class="text-[10px] px-1.5 py-0.2 rounded bg-slate-100 dark:bg-slate-800 text-slate-400 shrink-0">${escapeText(item._repo.name)}</span>` : ''}
                ${statusBadge}
              </div>
              ${dl ? `
                <div class="mt-1.5 h-0.5 rounded-full bg-slate-200 dark:bg-slate-800 overflow-hidden" style="margin-left: ${indentPx + 24}px">
                  <div class="h-full bg-sky-500 transition-all duration-300" style="width: ${dl.progress}%"></div>
                </div>
              ` : ''}
            </td>
            <td class="py-2.5 px-3 w-24 text-right font-mono text-[11px] text-slate-500 dark:text-slate-400">
              ${formatBytes(item.size)}
            </td>
            <td class="py-2.5 px-3 w-36">
              <div class="flex items-center gap-2">
                <span class="text-[10px] font-mono px-1.5 py-0.2 rounded ${replicaCount <= 1 ? 'bg-amber-500/10 text-amber-600 dark:text-amber-400' : 'bg-slate-100 dark:bg-slate-800 text-slate-500 dark:text-slate-400'}">${replicaCount} 副本</span>
                <div class="flex items-center gap-1">${dotsHtml}</div>
              </div>
            </td>
            <td class="py-2.5 pl-3 pr-6 w-28 text-right" data-on-click="event.stopPropagation()">
              <div class="inline-flex items-center gap-0.5 ${dl ? 'opacity-100' : 'opacity-0 group-hover:opacity-100'} transition-opacity">
                ${quickBtns}
              </div>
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
      renderFileTable();
      renderInspector();
    }

    function handleRowDblClick(id, repoId, event) {
      event.stopPropagation();
      const found = findItemAcrossRepos(id);
      if (!found) return;
      const { item, repo } = found;

      if (item.type === 'folder') {
        item.expanded = !item.expanded;
        renderFileTable();
        return;
      }

      if (isFileUnavailable(item, repo)) {
        showToast('持有该文件的设备均处于离线状态，暂无法下载');
        return;
      }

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
        found.item.expanded = !found.item.expanded;
        renderFileTable();
      }
    }

    function updateFloatingBar() {
      const bar = document.getElementById('floatingActionBar');
      const label = document.getElementById('selectedStatsText');
      if (!bar || !label) return;

      if (state.selectedIds.size === 0) {
        bar.classList.add('hidden');
        return;
      }

      let totalSize = 0;
      for (const id of state.selectedIds) {
        const found = findItemAcrossRepos(id);
        if (found) totalSize += found.item.size || 0;
      }
      label.textContent = `已选 ${state.selectedIds.size} 项 · ${formatBytes(totalSize)}`;
      bar.classList.remove('hidden');
      lucide.createIcons();
    }

    function clearSelection() {
      state.selectedIds.clear();
      updateFloatingBar();
      renderFileTable();
    }

    function batchDownloadSelected() {
      for (const id of state.selectedIds) {
        const found = findItemAcrossRepos(id);
        if (found && found.item.availability === 'cloud' && !isFileUnavailable(found.item, found.repo)) {
          startDownload(id);
        }
      }
      clearSelection();
    }

    function batchPinSelected() {
      for (const id of state.selectedIds) {
        setAlwaysOffline(id, true);
      }
      clearSelection();
    }

    function batchFreeSelected() {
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
      if (found) setAlwaysOffline(fileId, !found.item.alwaysOffline);
    }

    function toggleTransferDrawer() {
      state.transferDrawerOpen = !state.transferDrawerOpen;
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
    function renderInspector() {
      const container = document.getElementById('inspectorContent');
      if (!container) return;

      const found = state.inspectedId ? findItemAcrossRepos(state.inspectedId) : null;
      if (!found) {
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
      const isCloud = item.availability === 'cloud' && !dl;

      let previewBox = '';
      if (item.type === 'folder') {
        const count = (item.children || []).length;
        previewBox = `
          <div class="rounded-xl bg-amber-500/8 border border-amber-500/20 p-5 flex flex-col items-center justify-center text-center">
            <i data-lucide="folder-open" class="w-10 h-10 text-amber-500 mb-2"></i>
            <span class="text-xs font-medium text-slate-700 dark:text-slate-200">${count} 个子项目</span>
          </div>
        `;
      } else if (item.previewImage) {
        previewBox = `
          <div class="relative rounded-xl overflow-hidden border border-slate-200/80 dark:border-slate-800 bg-slate-100 dark:bg-slate-900">
            <img src="${item.previewImage}" alt="${escapeText(item.name)}" class="w-full h-36 object-cover ${isCloud ? 'opacity-75' : ''}" />
            ${isCloud ? `
              <div class="absolute bottom-2 left-2 right-2 flex items-center justify-between px-2.5 py-1 rounded-lg bg-slate-950/75 backdrop-blur-xs text-[10px] text-slate-200">
                <span>离线低清索引缩略图</span>
                <span class="font-mono text-sky-400">JPEG</span>
              </div>
            ` : ''}
          </div>
        `;
      } else if (item.previewAudio) {
        previewBox = `
          <div class="rounded-xl border border-slate-200/80 dark:border-slate-800 bg-slate-50 dark:bg-slate-900 p-3.5 space-y-2">
            <div class="flex items-center justify-between text-[11px]">
              <span class="font-medium text-slate-700 dark:text-slate-200 flex items-center gap-1.5">
                <i data-lucide="audio-waveform" class="w-3.5 h-3.5 text-rust-500"></i> 音频离线索引片段
              </span>
              <span class="font-mono text-slate-400">${item.previewAudio.duration}</span>
            </div>
            <div class="flex items-end gap-1 h-8 px-1">
              ${[35, 68, 92, 54, 80, 42, 95, 70, 48, 86, 62, 30, 76, 88, 50, 64, 40, 72].map(h => `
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
              <span>${isCloud ? '离线摘要索引' : '内容预览'}</span>
              <span class="font-mono uppercase">${item.ext || 'TXT'}</span>
            </div>
            <pre class="text-[11px] font-mono text-slate-300 leading-relaxed overflow-x-auto whitespace-pre-wrap">${escapeText(item.previewCode)}</pre>
          </div>
        `;
      } else {
        previewBox = `
          <div class="rounded-xl bg-slate-100/70 dark:bg-slate-900 border border-slate-200/80 dark:border-slate-800 p-5 flex flex-col items-center justify-center text-center">
            <i data-lucide="${getFileIconName(item.ext)}" class="w-9 h-9 text-slate-400 mb-2"></i>
            <span class="text-[11px] text-slate-400">${isCloud ? '云端文件 · 仅保存元数据索引' : '已缓存至本地'}</span>
          </div>
        `;
      }

      let activeDlSection = '';
      if (dl) {
        const dlSpeed = dl.sources.reduce((sum, s) => sum + s.speed, 0);
        const remBytes = Math.max(0, (item.size || 0) * (1 - dl.progress / 100));
        const etaSec = dlSpeed > 0 ? Math.ceil(remBytes / dlSpeed) : 0;
        activeDlSection = `
          <div class="rounded-xl bg-sky-500/5 border border-sky-500/20 p-3 space-y-2.5">
            <div class="flex items-center justify-between text-xs gap-2">
              <span class="font-medium text-sky-600 dark:text-sky-400 truncate">正在同步数据块</span>
              <div class="flex items-center gap-1.5 font-mono text-[11px] text-sky-600 dark:text-sky-400 shrink-0">
                <span>${formatBytes(dlSpeed)}/s</span>
                <span class="opacity-50">·</span>
                <span>剩余 ${formatEta(etaSec)}</span>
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
                    <span class="text-slate-600 dark:text-slate-300">${src.name}</span>
                  </div>
                  <span class="font-mono text-slate-500">${formatBytes(src.speed)}/s</span>
                </div>
              `).join('')}
            </div>
            <button
              data-on-click="cancelDownload('${item.id}', event)"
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

      const devicesList = (item.devices || []).map(devName => {
        const device = deviceInRepo(devName, repo);
        const online = device?.online;
        return `
          <div class="flex items-center justify-between text-xs py-1">
            <div class="flex items-center gap-2">
              <span class="w-2 h-2 rounded-full ${online ? (DEVICE_COLORS[devName] || 'bg-sky-500') : 'bg-slate-300 dark:bg-slate-700'}"></span>
              <span class="${online ? 'text-slate-700 dark:text-slate-200' : 'text-slate-400'}">${devName}</span>
            </div>
            <span class="text-[11px] ${device?.peerId && online ? 'text-emerald-500' : 'text-slate-400'}">${device?.peerId ? connectionLabel(device) : ''}</span>
          </div>
        `;
      }).join('');

      container.innerHTML = `
        <div class="space-y-4">
          ${previewBox}

          <div>
            <div class="text-sm font-semibold text-slate-900 dark:text-white break-all">${escapeText(item.name)}</div>
            <div class="text-[11px] text-slate-400 mt-0.5">${escapeText(repo.name)} · 修改于 ${item.modified || '—'}</div>
          </div>

          ${activeDlSection}

          <!-- 可用性与始终可用策略 -->
          <div class="rounded-xl border border-slate-200/80 dark:border-slate-800 p-3 space-y-3">
            <div class="flex items-center justify-between">
              <span class="text-xs text-slate-500 dark:text-slate-400">可用性</span>
              <div class="inline-flex p-0.5 rounded-lg bg-slate-100 dark:bg-slate-800">
                <button
                  type="button"
                  data-on-click="freeLocalSpace('${item.id}', event)"
                  ${item.alwaysOffline || isCloud ? 'disabled' : ''}
                  class="px-2.5 py-1 rounded-md text-[11px] font-medium transition-all ${isCloud ? 'bg-white dark:bg-slate-900 text-sky-600 dark:text-sky-400 shadow-2xs' : 'text-slate-500 dark:text-slate-400 disabled:opacity-40'}"
                >在线可用</button>
                <button
                  type="button"
                  data-on-click="startDownload('${item.id}', event)"
                  ${unavailable || !isCloud ? 'disabled' : ''}
                  class="px-2.5 py-1 rounded-md text-[11px] font-medium transition-all ${!isCloud ? 'bg-white dark:bg-slate-900 text-emerald-600 dark:text-emerald-400 shadow-2xs' : 'text-slate-500 dark:text-slate-400 disabled:opacity-40'}"
                >本地可用</button>
              </div>
            </div>

            ${isCloud && !unavailable ? `
              <button
                type="button"
                data-on-click="startDownload('${item.id}', event)"
                class="w-full py-2 px-3 rounded-lg bg-sky-500 hover:bg-sky-600 text-white text-xs font-medium flex items-center justify-center gap-1.5 transition-colors shadow-xs"
              >
                <i data-lucide="download" class="w-3.5 h-3.5"></i>
                <span>下载到本地 (${formatBytes(item.size)})</span>
              </button>
            ` : ''}

            ${unavailable ? `
              <div class="flex items-center gap-2 px-2.5 py-2 rounded-lg bg-amber-500/10 text-amber-600 dark:text-amber-400 text-[11px]">
                <i data-lucide="wifi-off" class="w-3.5 h-3.5 shrink-0"></i>
                <span>持有设备均离线，暂无法下载</span>
              </div>
            ` : ''}

            <div class="h-px bg-slate-100 dark:bg-slate-800"></div>

            <div class="flex items-center justify-between">
              <span class="text-xs text-slate-700 dark:text-slate-200 font-medium">始终可用</span>
              <label class="relative inline-flex items-center cursor-pointer">
                <input
                  type="checkbox"
                  ${item.alwaysOffline ? 'checked' : ''}
                  ${unavailable ? 'disabled' : ''}
                  data-on-change="setAlwaysOffline('${item.id}', this.checked)"
                  class="sr-only peer"
                />
                <div class="w-8 h-4.5 bg-slate-200 dark:bg-slate-700 rounded-full peer peer-checked:bg-indigo-500 peer-disabled:opacity-40 after:content-[''] after:absolute after:top-0.5 after:left-0.5 after:bg-white after:rounded-full after:h-3.5 after:w-3.5 after:transition-all peer-checked:after:translate-x-3.5"></div>
              </label>
            </div>
          </div>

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
            <div class="text-[11px] font-medium text-slate-400 mb-1">持有节点</div>
            ${devicesList}
          </div>
        </div>
      `;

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
      const unavailable = isFileUnavailable(item, repo);
      const isCloud = item.availability === 'cloud';

      menu.innerHTML = `
        ${repo.backend === 'local' ? `
          <button data-on-click="openLocalFile('${item.id}'); closeContextMenu()" class="w-full px-3 py-1.5 text-left hover:bg-slate-100 dark:hover:bg-slate-800 flex items-center gap-2 text-slate-700 dark:text-slate-200">
            <i data-lucide="external-link" class="w-3.5 h-3.5 text-slate-400"></i>在资源管理器中打开
          </button>
          <div class="my-1 h-px bg-slate-100 dark:bg-slate-800"></div>
        ` : ''}
        ${isCloud ? `
          <button ${unavailable ? 'disabled' : ''} data-on-click="startDownload('${item.id}'); closeContextMenu()" class="w-full px-3 py-1.5 text-left hover:bg-slate-100 dark:hover:bg-slate-800 flex items-center gap-2 text-sky-600 dark:text-sky-400 disabled:opacity-40">
            <i data-lucide="download" class="w-3.5 h-3.5"></i>下载到本地
          </button>
        ` : `
          <button ${item.alwaysOffline ? 'disabled' : ''} data-on-click="freeLocalSpace('${item.id}'); closeContextMenu()" class="w-full px-3 py-1.5 text-left hover:bg-slate-100 dark:hover:bg-slate-800 flex items-center gap-2 text-slate-700 dark:text-slate-200 disabled:opacity-40">
            <i data-lucide="cloud-off" class="w-3.5 h-3.5 text-slate-400"></i>释放本地空间
          </button>
        `}
        <button ${unavailable ? 'disabled' : ''} data-on-click="setAlwaysOffline('${item.id}', ${!item.alwaysOffline}); closeContextMenu()" class="w-full px-3 py-1.5 text-left hover:bg-slate-100 dark:hover:bg-slate-800 flex items-center justify-between text-slate-700 dark:text-slate-200 disabled:opacity-40">
          <span class="flex items-center gap-2"><i data-lucide="pin" class="w-3.5 h-3.5 text-indigo-500"></i>始终可用</span>
          ${item.alwaysOffline ? '<i data-lucide="check" class="w-3.5 h-3.5 text-indigo-500"></i>' : ''}
        </button>
      `;

      menu.style.left = `${Math.min(event.clientX, window.innerWidth - 220)}px`;
      menu.style.top = `${Math.min(event.clientY, window.innerHeight - 160)}px`;
      menu.classList.remove('hidden');
      lucide.createIcons();
    }

    function closeContextMenu() {
      document.getElementById('contextMenu')?.classList.add('hidden');
    }

    // ==========================================
    // 搜索与筛选
    // ==========================================
    function handleSearchInput(val) {
      state.searchQuery = val;
      document.getElementById('clearSearchBtn').classList.toggle('hidden', !val.trim());
      if (state.settingsOpen) toggleSettingsView();
      renderFileTable();
    }

    function clearSearch() {
      state.searchQuery = '';
      document.getElementById('globalSearchInput').value = '';
      document.getElementById('clearSearchBtn').classList.add('hidden');
      renderFileTable();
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

    function setDeviceFilter(devName) {
      state.deviceFilter = devName;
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
      if (state.sortBy === 'default') {
        state.sortBy = 'replicas';
      }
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
      const repo = getActiveRepo();
      const hasReplicaFilter = state.replicaOp !== 'all' && state.replicaValue !== '' && !Number.isNaN(Number(state.replicaValue));
      const activeCount = [
        state.statusFilter !== 'all',
        hasReplicaFilter,
        state.deviceFilter !== 'all',
        state.sortBy !== 'default'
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

      document.querySelectorAll('#sortOptionGroup .sort-btn').forEach(btn => {
        const active = btn.dataset.sort === state.sortBy;
        btn.className = active
          ? 'sort-btn px-2 py-1.5 rounded-lg text-center text-[11px] font-medium bg-rust-500/10 text-rust-600 dark:text-rust-400 border border-rust-500/30'
          : 'sort-btn px-2 py-1.5 rounded-lg text-center text-[11px] font-medium bg-slate-100/80 dark:bg-slate-800/80 text-slate-600 dark:text-slate-300 hover:bg-slate-200/70 dark:hover:bg-slate-700/70';
      });

      document.querySelectorAll('#sortOrderGroup .order-btn').forEach(btn => {
        const active = btn.dataset.order === state.sortOrder;
        const dimmed = state.sortBy === 'default' ? ' opacity-50' : '';
        btn.className = active
          ? `order-btn px-2 py-0.5 rounded-md text-[10px] font-medium bg-white dark:bg-slate-900 text-slate-800 dark:text-white shadow-2xs${dimmed}`
          : `order-btn px-2 py-0.5 rounded-md text-[10px] font-medium text-slate-500 dark:text-slate-400${dimmed}`;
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
        const devOptions = [{ name: 'all', label: '全部设备' }, ...(repo.devices || []).map(d => ({ name: d.name, label: d.name }))];
        deviceGroup.innerHTML = devOptions.map(opt => {
          const active = state.deviceFilter === opt.name;
          const cls = active
            ? 'px-2 py-1 rounded-md text-[11px] font-medium bg-slate-900 dark:bg-white text-white dark:text-slate-900'
            : 'px-2 py-1 rounded-md text-[11px] font-medium bg-slate-100 dark:bg-slate-800 text-slate-600 dark:text-slate-300 hover:bg-slate-200/70 dark:hover:bg-slate-700';
          return `<button type="button" data-on-click="setDeviceFilter('${opt.name}')" class="${cls}">${opt.label}</button>`;
        }).join('');
      }
    }

    function toggleUnavailableFilter() {
      setStatusFilter(state.statusFilter === 'unavailable' ? 'all' : 'unavailable');
    }

    // ==========================================
    // 独立设置视图控制
    // ==========================================
    function toggleSettingsView() {
      state.settingsOpen = !state.settingsOpen;
      document.getElementById('browserView').classList.toggle('hidden', state.settingsOpen);
      document.getElementById('settingsView').classList.toggle('hidden', !state.settingsOpen);
      if (state.settingsOpen) {
        loadRepoSettingsForm(state.activeRepoId);
      } else {
        renderFileTable();
        renderInspector();
      }
      lucide.createIcons();
    }

    function loadRepoSettingsForm(repoId) {
      state.activeRepoId = repoId;
      const repo = getActiveRepo();
      document.getElementById('settingsActiveRepoName').textContent = repo.name;
      document.getElementById('settingsActiveRepoTag').textContent = repo.backend.toUpperCase();
      document.getElementById('backendPathInput').value = repo.localPath;
      updateBackendSegmentedUI(repo.backend);
      updateStorageFormatUI(repo.blockStorage);
      updatePerfSegmentedUI('balanced');
      updateSecurityUI();
      renderLocalIndexUI();
    }

    function selectBackendType(backend) {
      const repo = getActiveRepo();
      repo.backend = backend;
      if (backend === 'smb' && !repo.localPath.startsWith('\\\\')) {
        repo.localPath = '\\\\192.168.1.50\\ShareFolder';
      } else if (backend === 'webdav' && !repo.localPath.startsWith('http')) {
        repo.localPath = 'https://nas.local:5244/dav/SyncRepo';
      } else if (backend === 'local' && (repo.localPath.startsWith('\\\\') || repo.localPath.startsWith('http'))) {
        repo.localPath = `C:\\Users\\youli\\RustSync\\${escapeText(repo.name)}`;
      }
      document.getElementById('backendPathInput').value = repo.localPath;
      document.getElementById('settingsActiveRepoTag').textContent = backend.toUpperCase();
      updateBackendSegmentedUI(backend);
      updateStorageFormatUI(repo.blockStorage);
      renderSidebar();
    }

    function updateBackendSegmentedUI(backend) {
      document.querySelectorAll('#backendSegmented .backend-btn').forEach(btn => {
        const active = btn.dataset.backend === backend;
        btn.className = active
          ? 'backend-btn px-3 py-1 rounded-md text-xs font-medium bg-white dark:bg-slate-900 text-slate-900 dark:text-white shadow-2xs transition-all'
          : 'backend-btn px-3 py-1 rounded-md text-xs font-medium text-slate-500 dark:text-slate-400 transition-all';
      });
    }

    function requestStorageFormatChange(targetIsBlock) {
      const repo = getActiveRepo();
      if (repo.blockStorage === targetIsBlock) return;
      state.pendingStorageFormat = targetIsBlock;

      const blockCard = document.getElementById('compareCardBlock');
      const plainCard = document.getElementById('compareCardPlain');
      blockCard.className = targetIsBlock
        ? 'rounded-xl border-2 border-indigo-500 bg-indigo-500/5 p-3.5 space-y-2'
        : 'rounded-xl border border-slate-200 dark:border-slate-800 p-3.5 space-y-2 opacity-60';
      plainCard.className = !targetIsBlock
        ? 'rounded-xl border-2 border-rust-500 bg-rust-500/5 p-3.5 space-y-2'
        : 'rounded-xl border border-slate-200 dark:border-slate-800 p-3.5 space-y-2 opacity-60';

      document.getElementById('storageFormatModal').classList.remove('hidden');
      lucide.createIcons();
    }

    function closeStorageFormatModal() {
      state.pendingStorageFormat = null;
      document.getElementById('storageFormatModal').classList.add('hidden');
    }

    function updateStorageFormatUI(isBlockStorage) {
      const repo = getActiveRepo();
      document.querySelectorAll('#storageFormatSegmented .format-btn').forEach(btn => {
        const active = (btn.dataset.format === 'block') === isBlockStorage;
        btn.className = active
          ? 'format-btn px-3 py-1 rounded-md text-xs font-medium bg-white dark:bg-slate-900 text-slate-900 dark:text-white shadow-2xs transition-all'
          : 'format-btn px-3 py-1 rounded-md text-xs font-medium text-slate-500 dark:text-slate-400 transition-all';
      });

      const hint = document.getElementById('storageFormatHint');
      if (hint) {
        hint.textContent = isBlockStorage
          ? '支持跨文件块级去重、秒传及仓库连接密码，通过云同步集成直接访问'
          : '保留原始文件结构，可直接通过系统目录访问';
      }

      const cfapiCard = document.getElementById('cfapiIntegrationCard');
      if (cfapiCard) {
        const hideCfapi = repo.backend === 'local' && !isBlockStorage;
        cfapiCard.classList.toggle('hidden', hideCfapi);
      }
      updateSecurityUI();
      lucide.createIcons();
    }

    function updatePerfSegmentedUI(preset) {
      document.querySelectorAll('#perfSegmented .perf-btn').forEach(btn => {
        const active = btn.dataset.perf === preset;
        btn.className = active
          ? 'perf-btn px-3 py-1 rounded-md text-xs font-medium bg-white dark:bg-slate-900 text-slate-900 dark:text-white shadow-2xs transition-all'
          : 'perf-btn px-3 py-1 rounded-md text-xs font-medium text-slate-500 dark:text-slate-400 transition-all';
      });
    }

    function toggleAutoEvict(enabled) {
      document.getElementById('autoEvictSubPanel')?.classList.toggle('hidden', !enabled);
    }

    function selectEvictDays(days) {
      document.querySelectorAll('.evict-day-btn').forEach(btn => {
        const active = Number(btn.dataset.days) === days;
        btn.className = active
          ? 'evict-day-btn px-2.5 py-1 rounded-md font-mono text-[11px] bg-white dark:bg-slate-900 shadow-2xs'
          : 'evict-day-btn px-2.5 py-1 rounded-md font-mono text-[11px] text-slate-500';
      });
    }

    function toggleCfapiSubPanel(enabled) {
      document.getElementById('cfapiSubPanel')?.classList.toggle('hidden', !enabled);
    }

    // 本地索引设置
    function toggleOfflineThumb(enabled) {
      state.indexStats.offlineThumb = enabled;
      document.getElementById('offlineThumbSubPanel')?.classList.toggle('hidden', !enabled);
    }

    function toggleExtMeta(enabled) {
      state.indexStats.extMeta = enabled;
    }

    function renderLocalIndexUI() {
      const { metaMb, thumbMb } = state.indexStats;
      const total = metaMb + thumbMb;
      const metaPct = total > 0 ? Math.round((metaMb / total) * 100) : 0;
      document.getElementById('indexTotalSizeLabel').textContent = `${total.toFixed(1)} MB`;
      document.getElementById('indexMetaSizeText').textContent = `${metaMb.toFixed(1)} MB`;
      document.getElementById('indexThumbSizeText').textContent = `${thumbMb.toFixed(1)} MB`;
      document.getElementById('indexMetaBar').style.width = `${metaPct}%`;
      document.getElementById('indexThumbBar').style.width = `${100 - metaPct}%`;
    }

    // 安全板块（默认端到端加密 + 块级仓库密码）
    function updateSecurityUI() {
      const repo = getActiveRepo();
      const pill = document.getElementById('repoPasswordStatusPill');
      const blockBox = document.getElementById('blockPasswordConfigBox');
      const plainBox = document.getElementById('plainPasswordNoticeBox');
      const pwdInput = document.getElementById('repoPasswordInput');
      const clearBtn = document.getElementById('clearRepoPasswordBtn');

      if (!pill || !blockBox || !plainBox) return;

      if (repo.blockStorage) {
        blockBox.classList.remove('hidden');
        plainBox.classList.add('hidden');
        if (pwdInput) pwdInput.value = repo.repoPassword || '';
        if (repo.repoPassword) {
          pill.className = 'inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded-md bg-amber-500/10 text-amber-600 dark:text-amber-400';
          pill.innerHTML = `<i data-lucide="lock" class="w-3 h-3"></i> 已设连接密码`;
          clearBtn?.classList.remove('hidden');
        } else {
          pill.className = 'inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded-md bg-slate-100 dark:bg-slate-800 text-slate-500 dark:text-slate-400';
          pill.textContent = '未设置密码';
          clearBtn?.classList.add('hidden');
        }
      } else {
        blockBox.classList.add('hidden');
        plainBox.classList.remove('hidden');
        pill.className = 'inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded-md bg-slate-100 dark:bg-slate-800 text-slate-400';
        pill.textContent = '仅块级仓库可用';
      }
      lucide.createIcons();
    }

    function scrollToSettingsSection(secId) {
      document.getElementById(`sec-${secId}`)?.scrollIntoView({ behavior: 'smooth', block: 'start' });
    }

    function handleSettingsScroll() {
      const container = document.getElementById('settingsScrollContainer');
      if (!container) return;
      const sections = container.querySelectorAll('.settings-section');
      let current = 'general';
      sections.forEach(sec => {
        if (sec.offsetTop - container.scrollTop <= 90) {
          current = sec.dataset.sec;
        }
      });
      document.querySelectorAll('.toc-btn').forEach(btn => {
        const active = btn.dataset.toc === current;
        btn.className = active
          ? 'toc-btn w-full text-left px-2.5 py-1.5 rounded-lg font-medium bg-rust-500/10 text-rust-600 dark:text-rust-400 transition-colors'
          : 'toc-btn w-full text-left px-2.5 py-1.5 rounded-lg text-slate-500 dark:text-slate-400 hover:bg-slate-100 dark:hover:bg-slate-800 transition-colors';
      });
    }

    // ==========================================
    // 添加同步文件夹向导 & IP 直连
    // ==========================================
    function openAddRepoModal() {
      state.newRepoDraft = { backend: 'local', blockStorage: false };
      document.getElementById('newRepoNameInput').value = '';
      document.getElementById('newRepoUserInput').value = '';
      document.getElementById('newRepoPassInput').value = '';
      const blockPwdInput = document.getElementById('newRepoBlockPwdInput');
      if (blockPwdInput) blockPwdInput.value = '';
      selectNewRepoBackend('local');
      selectNewRepoFormat(false);
      document.getElementById('addRepoModal').classList.remove('hidden');
      document.getElementById('newRepoNameInput').focus();
      lucide.createIcons();
    }

    function closeAddRepoModal() {
      document.getElementById('addRepoModal').classList.add('hidden');
    }

    function selectNewRepoBackend(backend) {
      state.newRepoDraft.backend = backend;
      document.querySelectorAll('#newRepoBackendTabs .nbackend-btn').forEach(btn => {
        const active = btn.dataset.nbackend === backend;
        btn.className = active
          ? 'nbackend-btn py-1.5 rounded-lg font-medium flex items-center justify-center gap-1.5 bg-white dark:bg-slate-900 text-slate-900 dark:text-white shadow-2xs'
          : 'nbackend-btn py-1.5 rounded-lg font-medium flex items-center justify-center gap-1.5 text-slate-500 hover:text-slate-800 dark:hover:text-slate-200';
      });

      const label = document.getElementById('newRepoPathLabel');
      const input = document.getElementById('newRepoPathInput');
      const authBox = document.getElementById('newRepoAuthFields');

      if (backend === 'local') {
        label.textContent = '本地文件夹路径';
        input.value = 'C:\\Users\\youli\\RustSync\\NewSyncFolder';
        authBox.classList.add('hidden');
        authBox.classList.remove('grid');
      } else if (backend === 'smb') {
        label.textContent = 'SMB 共享目录地址';
        input.value = '\\\\192.168.1.50\\SharedDocs';
        authBox.classList.remove('hidden');
        authBox.classList.add('grid');
      } else {
        label.textContent = 'WebDAV 服务地址';
        input.value = 'https://nas.local:5244/dav/Workspace';
        authBox.classList.remove('hidden');
        authBox.classList.add('grid');
      }
    }

    function selectNewRepoFormat(isBlock) {
      state.newRepoDraft.blockStorage = isBlock;
      document.querySelectorAll('#newRepoFormatSegmented .nformat-btn').forEach(btn => {
        const active = (btn.dataset.nformat === 'block') === isBlock;
        btn.className = active
          ? 'nformat-btn px-2.5 py-1 rounded-md text-[11px] font-medium bg-white dark:bg-slate-900 text-slate-900 dark:text-white shadow-2xs transition-all'
          : 'nformat-btn px-2.5 py-1 rounded-md text-[11px] font-medium text-slate-500 dark:text-slate-400 hover:text-slate-800 dark:hover:text-slate-200 transition-all';
      });
      document.getElementById('newRepoBlockPwdRow')?.classList.toggle('hidden', !isBlock);
      lucide.createIcons();
    }

    function openIpConnectModal() {
      document.getElementById('ipConnectModal').classList.remove('hidden');
      document.getElementById('ipAddressInput').focus();
    }

    function closeIpConnectModal() {
      document.getElementById('ipConnectModal').classList.add('hidden');
    }

    function showToast(msg) {
      const container = document.getElementById('toastContainer');
      if (!container) return;
      const el = document.createElement('div');
      el.className = 'px-3.5 py-2 rounded-xl bg-slate-900 dark:bg-slate-800 text-white text-xs shadow-lg border border-slate-700/80 transition-opacity duration-300';
      el.textContent = msg;
      container.appendChild(el);
      setTimeout(() => {
        el.style.opacity = '0';
        setTimeout(() => el.remove(), 300);
      }, 2600);
    }

    // 全局键盘快捷键与点击空白关闭菜单
    document.addEventListener('click', () => {
      closeContextMenu();
      closeFilterPopover();
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !document.querySelector('dialog[open]')) {
        closeContextMenu();
        closeFilterPopover();
        clearSelection();
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a' && !state.settingsOpen && !document.querySelector('dialog[open]') && !document.activeElement.matches('input, textarea, select, [contenteditable]')) {
        e.preventDefault();
        getVisibleFiles().forEach(r => state.selectedIds.add(r.id));
        updateFloatingBar();
        renderFileTable();
      }
    });
