export function createCoverage({state, getActiveRepo, deviceInRepo, deviceLabel, connectionLabel,
  formatBytes, escapeText, findItemAcrossRepos, collectAllFiles, setHome, selectRepo, resetAllFilters,
  renderFileTable, renderInspector}) {
  // Files are counted once per indexed path. Remote holders have already been
  // matched to the current path and hash in Rust. Never infer a copy from a route.
  const copyLabels = {
    local: '本机已有', online: '可下载',
    stale: '清单待更新', waiting: '持有设备未上线', unknown: '清单待补全', missing: '无已知副本',
  };

  function copyStatus(file, repo, now = Date.now()) {
    if (file.availability === 'local') return 'local';
    if (!file.devices.length) {
      return repo.devices.some(d => !d.local && !d.reported) ? 'unknown' : 'missing';
    }
    let status = 'waiting';
    for (const id of file.devices) {
      const d = deviceInRepo(id, repo);
      if (!d?.online || d.local) continue;
      if (d.reported && Math.abs(now - d.reported) < 60000) return 'online';
      status = 'stale';
    }
    return status;
  }

  function summarizeCopies(repos, details = false, now = Date.now()) {
    const stats = { count: 0, bytes: 0, local: 0, online: 0, known: 0,
      unique: 0, missing: 0, unknown: 0, waiting: 0, stale: 0,
      devices: new Map(), rows: [] };
    for (const repo of repos) {
      if (details) for (const device of repo.devices) {
        const previous = stats.devices.get(device.id);
        if (previous) {
          previous.online ||= device.online;
          previous.direct ||= device.direct;
          previous.reported = Math.max(previous.reported || 0, device.reported || 0);
        } else {
          stats.devices.set(device.id, { ...device, count: 0, bytes: 0, unique: 0, atRisk: 0 });
        }
      }
      function visit(items) {
        for (const file of items) {
          if (file.type === 'folder') { visit(file.children); continue; }
          const status = copyStatus(file, repo, now);
          const size = file.size || 0;
          stats.count++;
          stats.bytes += size;
          stats[status]++;
          if (file.devices.length) stats.known++;
          if (file.devices.length === 1) stats.unique++;
          if (!details) continue;
          stats.rows.push({ file, repo, status });
          for (const id of file.devices) {
            const device = stats.devices.get(id);
            device.count++;
            device.bytes += size;
            if (file.devices.length === 1) {
              device.unique++;
              device.atRisk += size;
            }
          }
        }
      }
      visit(repo.files);
    }
    stats.online += stats.local;
    return stats;
  }

  // Suggest the device covering the most remaining files at each step.
  // Shared files are removed before scoring the next candidate.
  function suggestedDevices(stats) {
    const pending = new Map();
    for (const row of stats.rows) {
      if (row.status !== 'waiting') continue;
      for (const id of row.file.devices) {
        if (!pending.has(id)) pending.set(id, new Set());
        pending.get(id).add(row);
      }
    }
    const steps = [];
    while (pending.size) {
      let best;
      for (const entry of pending) if (!best || entry[1].size > best[1].size) best = entry;
      const [id, rows] = best;
      if (!rows.size) break;
      steps.push({ id, gain: rows.size });
      pending.delete(id);
      for (const row of rows) for (const peer of row.file.devices) pending.get(peer)?.delete(row);
    }
    return steps;
  }

  function coveragePercent(value, total) {
    if (!total) return '—';
    if (value === total) return '100%';
    return (Math.floor(value * 1000 / total) / 10) + '%';
  }

  function coverageMessage(stats) {
    if (!stats.count) return '暂无文件';
    if (stats.local === stats.count) return '文件全部在本地';
    if (stats.online === stats.count) return '可获取全部文件';
    const remaining = stats.count - stats.online;
    if (remaining === stats.waiting) return remaining + ' 个文件的持有设备未上线';
    if (remaining === stats.stale) return remaining + ' 个文件的清单待更新';
    if (remaining === stats.unknown + stats.missing) return remaining + ' 个文件暂无已知副本';
    return remaining + ' 个文件暂未确认可获取';
  }

  function coverageStrip(stats) {
    return `<span><b>${stats.count.toLocaleString()} 个文件</b> · ${formatBytes(stats.bytes)}</span>
      <span>在线预计 <b>${coveragePercent(stats.online, stats.count)}</b></span>
      <span>含离线 <b>${coveragePercent(stats.known, stats.count)}</b></span>
      <strong>文件分布 ›</strong>`;
  }

  let coverage = null;
  document.getElementById('coverageDialog').addEventListener('close', () => {
    coverage = null;
    document.getElementById('coverageBody').replaceChildren();
  });

  function openCoverage(all) {
    const dialog = document.getElementById('coverageDialog');
    const repos = all ? state.repos : [getActiveRepo()];
    const now = Date.now();
    const goal = Number(localStorage.getItem?.('rustsync-copy-goal')) || 2;
    coverage = { all, stats: summarizeCopies(repos, true, now), goal };
    document.getElementById('coverageScope').textContent =
      (all ? repos.length + ' 个仓库' : repos[0].name) + ' · ' + new Date(now).toLocaleTimeString() + ' 快照';
    document.getElementById('scopeAll').dataset.active = String(all);
    document.getElementById('scopeRepo').dataset.active = String(!all);
    renderCoverage();
    if (!dialog.open) dialog.showModal();
  }

  function refreshCoverage() {
    openCoverage(coverage.all);
  }

  function changeCopyGoal(value) {
    const goal = Number(value);
    if (![1, 2, 3, 4, 5].includes(goal)) return;
    localStorage.setItem('rustsync-copy-goal', String(goal));
    coverage.goal = goal;
    renderCoverage();
    inspectCoverage('below');
  }

  function renderCoverage() {
    const { stats: s, goal, all } = coverage;
    const devices = [...s.devices.values()];
    const name = d => escapeText(deviceLabel(d, devices));
    const steps = suggestedDevices(s).map(({ id, gain }) =>
      `${name(s.devices.get(id))}（+${gain}）`);
    const metrics = [['local', '本机已有'], ['online', '在线设备合计'], ['known', '含离线记录']];
    const below = s.rows.filter(row => row.file.devices.length < goal).length;
    const chips = [['waiting', '持有设备未上线'], ['stale', '清单待更新'],
      ['unknown', '清单待补全'], ['missing', '无已知副本'], ['unique', '唯一副本'], ['below', '低于目标']];
    document.getElementById('coverageBody').innerHTML = `
      <div class="coverage-total"><button data-action="inspectCoverage" data-filter="all">${s.count.toLocaleString()} 个文件</button>
        · ${formatBytes(s.bytes)} · ${devices.length} 台设备</div>
      <div class="coverage-metrics">${metrics.map(([key, title]) => `
        <button data-action="inspectCoverage" data-filter="${key}">
          ${title}<b>${coveragePercent(s[key], s.count)}</b>
          <i><i style="width:${s.count ? 100 * s[key] / s.count : 0}%"></i></i>
          ${s[key]} / ${s.count} 个
        </button>`).join('')}</div>
      <p class="coverage-note">按当前索引路径计数，所有比例均含本机。在线覆盖率按在线设备近 60 秒内上报的副本估算，不区分连接方式。离线记录仅供参考，下载时校验内容。</p>
      <h3>${coverageMessage(s)}</h3>
      ${steps.length ? `<p>建议依次让以下设备上线： ${steps.join(' → ')}</p>` : ''}
      ${s.count > s.known ? `<p>根据现有清单，仍有 ${s.count - s.known} 个文件没有已知来源。</p>` : ''}
      <div class="coverage-risks">${chips.map(([key, label]) =>
        `<button data-action="inspectCoverage" data-filter="${key}">${label} <b>${key === 'below' ? below : s[key]}</b></button>`).join('')}
        <label>提醒目标 <select data-change-action="changeCopyGoal">${[1,2,3,4,5].map(n =>
          `<option value="${n}" ${n === goal ? 'selected' : ''}>${n} 份</option>`).join('')}</select></label>
      </div>
      <h3>设备分布</h3>
      <p class="coverage-note">点击设备名查看文件，点击独占文件数量查看该设备丢失后可能受影响的文件。${all ? '连接与上报时间显示各仓库中的最佳状态和最近时间。' : ''}副本目标仅用于提醒。</p>
      <table class="device-table"><thead><tr><th>设备</th><th>连接</th><th>持有</th><th>文件大小</th><th>独占文件/大小</th><th>最近上报</th></tr></thead>
      <tbody>${devices.map((d, index) => `<tr>
        <td><button title="${escapeText(d.id)}" data-action="inspectCoverage" data-filter="device" data-index="${index}">${name(d)}</button></td>
        <td>${connectionLabel(d)}</td><td data-label="持有文件">${d.count}</td><td data-label="文件大小">${formatBytes(d.bytes)}</td>
        <td data-label="独占文件 / 大小"><button data-action="inspectCoverage" data-filter="risk" data-index="${index}">${d.unique} / ${formatBytes(d.atRisk)}</button></td>
        <td data-label="最近上报">${d.local ? '本机索引' : d.reported ? new Date(d.reported).toLocaleString() : '暂无时间'}</td>
      </tr>`).join('')}</tbody></table>
      <div id="coverageFiles"></div>`;
  }

  function inspectCoverage(key, index) {
    const { stats, goal } = coverage;
    const devices = [...stats.devices.values()];
    const device = devices[index];
    const names = { ...copyLabels, all: '全部文件', local: '本机已有', online: '在线设备合计',
      known: '含离线记录', unique: '唯一副本', below: '低于目标' };
    coverage.origin = document.getElementById('coverageDialog').scrollTop;
    coverage.title = device ? deviceLabel(device, devices) + (key === 'risk' ? ' · 独占文件' : ' · 持有文件') : names[key];
    coverage.matches = stats.rows.filter(({ file, status }) => {
      switch (key) {
        case 'all': return true;
        case 'online': return status === 'local' || status === 'online';
        case 'known': return file.devices.length > 0;
        case 'unique': return file.devices.length === 1;
        case 'below': return file.devices.length < goal;
        case 'device': return file.devices.includes(device.id);
        case 'risk': return file.devices.length === 1 && file.devices[0] === device.id;
        default: return status === key;
      }
    });
    coveragePage(0);
  }

  function coveragePage(page) {
    const { matches, title } = coverage;
    const start = page * 30;
    const pane = document.getElementById('coverageFiles');
    pane.innerHTML = `<h3>${escapeText(title)} · ${matches.length} 个文件</h3>
      ${matches.length > 30 ? `<div class="coverage-tools">
        <button ${page ? '' : 'disabled'} data-action="coveragePage" data-index="${Math.max(0, page-1)}">上一页</button>
        ${page + 1} / ${Math.ceil(matches.length / 30)}
        <button ${start + 30 >= matches.length ? 'disabled' : ''} data-action="coveragePage" data-index="${page+1}">下一页</button></div>` : ''}
      <table><thead><tr><th>仓库 / 路径</th><th>文件大小</th><th>持有设备</th><th>状态</th></tr></thead>
      <tbody>${matches.slice(start, start + 30).map(({ repo, file, status }, i) => `<tr>
        <td><button data-action="locateCopy" data-index="${start + i}">${escapeText(repo.name + ' / ' + file.path)}</button></td>
        <td>${formatBytes(file.size)}</td><td data-label="持有设备">${file.devices.map(id =>
          escapeText(deviceLabel(deviceInRepo(id, repo), repo.devices))).join('、') || '—'}</td>
        <td>${copyLabels[status]}</td></tr>`).join('')}</tbody></table>`;
    pane.scrollIntoView?.({ block: 'start' });
  }

  function closeCoverageFiles(dialog) {
    const pane = dialog.querySelector('#coverageFiles');
    if (!pane?.childElementCount) return false;
    pane.replaceChildren();
    dialog.scrollTop = coverage.origin;
    return true;
  }

  function locateCopy(index) {
    const found = findItemAcrossRepos(coverage.matches[index].file.id);
    if (!found) { refreshCoverage(); return; }
    const { item, repo, parent } = found;
    document.getElementById('coverageDialog').close();
    setHome(false);
    selectRepo(repo.id);
    resetAllFilters();
    state.cardDirectory = parent?.path || '';
    for (const folder of collectAllFiles(repo.files)) {
      if (folder.type === 'folder' && item.path.startsWith(folder.path + '/')) folder.expanded = true;
    }
    state.inspectedId = item.id;
    renderFileTable();
    renderInspector();
    document.querySelector(`[data-entry-id="${item.id}"]`)?.scrollIntoView({ block: 'center' });
  }

  return {copyLabels, copyStatus, summarizeCopies, suggestedDevices, coveragePercent, coverageMessage,
    coverageStrip, closeCoverageFiles, openCoverage, refreshCoverage, changeCopyGoal, inspectCoverage,
    coveragePage, locateCopy};
}
