// A current folder index and offline access to every file are different promises.
export function folderStatus(repo, run, active, jobs, checking, networkRestricted = false) {
  const peers = repo.devices.filter(d => !d.local);
  const offline = peers.filter(d => !d.online);
  const { count, local, needed, unavailable } = repo.summary;
  const result = (tone, title, hint = '', action = '', progress = null) =>
    ({ tone, title, hint, action, progress, offline });
  if (repo.paused) return result('paused', '已暂停', '本机的更改将在恢复后同步。', 'resume');
  if (repo.joinError) {
    if (repo.rejected) return result('issue', '未能加入',
      repo.joinError + ' 移除等待项会保留本机文件。', 'remove');
    return result('issue', '暂时无法加入',
      repo.joinError + ' 请检查接收目录和权限，恢复后将自动重试。', 'settings');
  }
  if (repo.pending && networkRestricted) return result('issue', '本地网络受限',
    '请在应用权限中允许“附近的设备”或“本地网络”。返回后将自动重试有效的加入请求。', 'permission');
  if (repo.pending) return result('waiting', '等待其他设备授权',
    '请让共享设备联网并打开 RustSync。连接后会自动同步，临时码需在有效期内完成授权。', 'network');
  const moving = active.filter(t => t.folder_id === repo.backendId);
  const queued = jobs.filter(job => job.repo.id === repo.id);
  if (moving.length) {
    const size = moving.reduce((sum,t) => sum + t.size, 0);
    const done = moving.reduce((sum,t) => sum + t.processed, 0);
    const percent = size ? Math.min(100, Math.floor(done * 100 / size)) : null;
    return result('working', '正在传输' + (percent == null ? '' : ' · ' + percent + '%'),
      (moving[0].upload ? '正在发送 ' : '正在接收 ') + moving[0].path +
      (moving.length > 1 ? ' 等 ' + moving.length + ' 个文件' : ''), 'transfers', percent);
  }
  if (checking) return result('working', '正在检查更改');
  if (run?.error) return result('issue', '同步未完成',
    run.error + '。请检查目录权限、可用空间和设备连接后重试。', 'retry');
  if (queued.length) {
    const waiting = queued.every(job => job.phase === 'waiting');
    return result(waiting ? 'waiting' : 'working', waiting ? '等待文件来源上线' : '正在下载',
      queued[0].item.path + ' 等 ' + queued.length + ' 个文件' + (waiting ? '，连接后自动下载。' : ''), 'transfers');
  }
  if (needed) return result(unavailable ? 'waiting' : 'working', needed + ' 个文件待下载',
    unavailable ? '请让持有文件的设备上线，连接后将自动重试。' : '正在等待下载到本机。', 'retry',
    repo.syncMode === 'full' && count ? Math.floor(local * 100 / count) : null);
  if (!peers.length) return result('waiting', '等待另一台设备加入',
    '用共享码连接另一台设备，开始同步。', 'share');
  if (offline.length === peers.length)
    return result('waiting', '等待设备上线', '设备重新连接后会自动同步。', 'network');
  if (run?.peers && run.peers.succeeded < run.peers.attempted)
    return result('waiting', '部分设备未同步',
      '上次有 ' + (run.peers.attempted - run.peers.succeeded) + ' 台设备未响应，将自动重试。', 'retry');
  if (offline.length) return result('waiting', '等待设备上线', '设备重新连接后会自动同步。', 'network');
  if (!run?.peers?.succeeded || !run.last_exchange_ms)
    return result('waiting', '等待同步', '尚未与其他设备核对文件列表。', 'retry');
  return result('ok', repo.syncMode === 'selective' ? '文件列表已同步' : '本机同步完成');
}

export function summarizeFolder(files, mode, devices) {
  const online = new Set(devices.filter(d => d.online).map(d => d.id));
  let count = 0, local = 0, needed = 0, unavailable = 0;
  function visit(items) {
    for (const file of items) {
      if (file.children) { visit(file.children); continue; }
      count++;
      if (file.availability === 'local') local++;
      else if (mode === 'full' || file.alwaysOffline) {
        needed++;
        if (!file.devices.some(id => online.has(id))) unavailable++;
      }
    }
  }
  visit(files);
  return {count, local, needed, unavailable};
}

const actions = {
  retry: ['forceSync', '立即重试'], resume: ['toggleSyncPause', '恢复同步'],
  remove: ['removePending', '移除等待项'], share: ['openShareDialog', '分享'],
  permission: ['manageNetwork', '应用权限'],
  settings: ['openAppSettings','软件设置'], network: ['connectionSettings', '连接设置'], transfers: ['showTransfers', '传输详情'],
};

export function syncRow(repo, status, run, escape, deviceLabel) {
  const {tone, title, hint, action, offline, progress} = status;
  const {count, local} = repo.summary;
  const time = run?.last_exchange_ms;
  const last = time ? '最近同步文件列表 · ' + new Date(time).toLocaleString('zh-CN',
    {year:'numeric', month:'numeric', day:'numeric', hour:'2-digit', minute:'2-digit', hour12:false}) : '本次启动后尚未同步';
  const names = offline.map(d => deviceLabel(d,repo.devices));
  const button = (handler, label) =>
    `<button type="button" class="settings-button" data-action="${handler}" data-id="${escape(repo.id)}">${label}</button>`;
  return `<article data-tone="${tone}" data-folder="${repo.id}">
    <div class="sync-heading">
      <h2>${escape(repo.name)}</h2>
      <span>${escape(title)}</span>
    </div>
    ${hint ? `<p class="sync-hint">${escape(hint)}</p>` : ''}
    ${progress == null ? '' : `<progress max="100" value="${progress}" aria-label="同步进度"></progress>`}
    ${names.length && !repo.pending ? `<p>离线设备 · ${escape(names.join('、'))}</p>` : ''}
    <div class="sync-foot">
      <p>${repo.pending ? '尚未加入共享' : `${repo.syncMode === 'selective' ? '按需下载' : '全量同步'} · 本机已有 ${local} / ${count} 个文件<br>${escape(last)}`}</p>
      <div>${action ? button(...actions[action]) : ''}
      ${repo.pending ? '' : button('browseRepo', '浏览文件')}</div>
    </div>
    <details><summary>查看详情</summary>
      <p class="select-text">${escape(repo.localPath)}</p>
      <p>${repo.devices.map(d => escape(deviceLabel(d,repo.devices)) + (d.local ? '（本机）' : d.online ? '（在线）' : '（离线）')).join(' · ')}</p>
      ${repo.pending ? (action === 'remove' ? '' : button('removePending','移除等待项')) :
        button('openRepoSettings','文件夹设置') + (action === 'share' ? '' : button('openShareDialog','分享'))}
    </details>
  </article>`;
}
