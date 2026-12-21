import { directoryPicker } from './server-directory-picker.mjs';

const gib = n => (n / 2 ** 30).toFixed(1) + ' GiB';
const join = (...parts) => parts.filter(Boolean).join('/');
const diskName = disk => disk.source + ' · ' + disk.root + ' · 剩余 ' + gib(disk.free);

function populate(select, storage, useDefault) {
  select.replaceChildren();
  if (useDefault) {
    select.add(new Option('默认 · ' + join(storage.disk, storage.directory) + (storage.online ? '' : '（离线）'), ''));
  }
  for (const disk of storage.disks) {
    const option = new Option(diskName(disk), disk.root);
    option.disabled = !disk.writable;
    select.add(option);
  }
  if (!useDefault) select.value = storage.disk;
}

export function serverStorage(initial, invoke, reload) {
  const pickers = new Map();
  const last = new Map();
  async function browse(select, input, purpose) {
    const previous = last.get(purpose);
    const value = input.value.trim();
    const path = purpose === 'migrate' ? value.split('/').slice(0, -1).join('/') : value;
    const result = await directoryPicker(invoke, select, input, purpose,
      path || (previous?.disk === select.value ? previous.path : ''));
    if (result !== null) last.set(purpose, {disk: select.value,
      path: purpose === 'migrate' ? result.split('/').slice(0, -1).join('/') : result});
    return result;
  }
  for (const [command, field] of [['start_share', 'newRepoPathInput'], ['join_share', 'receivePath']]) {
    const input = document.getElementById(field);
    const select = document.createElement('select');
    select.setAttribute('aria-label', '服务器存储盘');
    select.className = 'field-input';
    const preview = document.createElement('small');
    preview.className = 'block break-all text-xs text-slate-500 dark:text-slate-400';
    input.parentElement.before(select);
    input.parentElement.after(preview);
    input.placeholder = '相对目录，例如 photos/2026';
    if (input.labels?.length) input.labels[0].textContent = '服务器存放位置';
    let storage;
    const update = () => {
      const base = select.value || join(storage.disk, storage.directory);
      preview.textContent = join(base, input.value.trim());
    };
    input.addEventListener('input', update);
    // A different disk changes the destination even when the relative path is identical.
    select.onchange = () => input.dispatchEvent(new Event('input'));
    input.form?.addEventListener('reset', () => queueMicrotask(update));
    pickers.set(command, {
      select,
      browse: () => browse(select, input, command === 'join_share' ? 'join' : 'start'),
      reset(value) {
        storage = value;
        populate(select, value, true);
        update();
      }
    });
  }
  function reset(value) {
    for (const picker of pickers.values()) picker.reset(value);
  }
  reset(initial);

  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'settings-button';
  button.textContent = '存储管理';
  document.querySelector('header > div').append(button);
  button.onclick = async () => {
    const dialog = document.createElement('dialog');
    dialog.className = 'disk-dialog';
    dialog.innerHTML = `<div class="flex items-center justify-between"><strong class="text-base">存储管理</strong>
      <button type="button" class="settings-button">关闭</button></div>
      <div class="disk-list"></div>
      <form hidden>
        <h3>默认存储位置</h3>
        <label>存储盘<select required class="field-input"></select></label>
        <label>盘内目录<input class="field-input" placeholder="留空使用存储根目录"></label>
        <label>每盘预留空间（GiB）<input class="field-input" type="number" min="0" required></label>
        <small>仅影响新共享的位置。低于预留空间的盘会暂停同步，其他盘继续运行。</small>
        <button type="button" class="settings-button" data-browse>浏览目录…</button>
        <button class="settings-button">保存设置</button>
      </form>
      <div class="disk-shares"></div>
      <p role="status">正在读取磁盘…</p>`;
    const find = key => dialog.querySelector(key);
    const notice = find('[role=status]');
    const form = find('form');
    const report = (text, error = false) => {
      notice.textContent = text;
      notice.style.color = error ? '#ef4444' : '';
      if (error) notice.scrollIntoView({ block: 'nearest' });
    };
    find('button').onclick = () => dialog.close();
    dialog.onclose = () => dialog.remove();
    document.body.append(dialog);
    dialog.showModal();
    const line = (parent, text, tag = 'p') => {
      const node = document.createElement(tag);
      node.textContent = text;
      parent.append(node);
      return node;
    };

    async function render() {
      const { storage, repositories } = await invoke('status');
      reset(storage);
      const list = find('.disk-list');
      list.replaceChildren();
      for (const disk of storage.disks) {
        const card = line(list, '', 'section');
        const label = storage.disk === disk.root && storage.online ? ' · 默认' : '';
        line(card, disk.source + ' · ' + disk.mount + label, 'strong');
        line(card, disk.root);
        const meter = line(card, '', 'progress');
        meter.max = disk.total;
        meter.value = disk.total - disk.free;
        line(card, '可用 ' + gib(disk.free) + ' / ' + gib(disk.total) +
          (!disk.writable ? ' · 请检查目录和写入权限' : disk.free < storage.reserve * 2 ** 30 ? ' · 空间不足' : ''));
      }
      line(list, '添加硬盘时，将其挂载到 ' + storage.base + '/盘名，并在盘内创建服务可写的 rustsync 目录。', 'small');
      if (!storage.online) line(list, '默认盘不可用，请检查 ' + storage.disk + ' 或重新选择。', 'strong');
      form.hidden = false;
      const [select, path, reserve] = form.elements;
      populate(select, storage, false);
      path.value = storage.directory;
      reserve.value = storage.reserve;
      form.querySelector('[data-browse]').onclick = () => browse(select, path, 'default');
      form.onsubmit = event => {
        event.preventDefault();
        void submit('set_location', { disk: select.value, directory: path.value.trim(), reserve: reserve.valueAsNumber });
      };
      const shares = find('.disk-shares');
      shares.replaceChildren();
      if (repositories.length) line(shares, '共享位置与迁移', 'h3');
      for (const repo of repositories) {
        const row = line(shares, '', 'section');
        line(row, repo.directory, 'strong');
        if (repo.offline || repo.pending || !repo.paused) {
          line(row, repo.offline ? '存储离线，重新挂载后重启服务' : repo.pending ? '等待加入' : repo.storage_error || '请先暂停共享再迁移');
          continue;
        }
        const move = document.createElement('form');
        move.innerHTML = `<select class="field-input" required aria-label="目标盘"></select>
          <input class="field-input" required aria-label="目标目录" placeholder="新的盘内相对目录">
          <small>迁移时请停止写入。校验后切换目录，保留原文件，需手动恢复同步。</small>
          <button type="button" class="settings-button" data-browse>选择迁移位置…</button>
          <button class="settings-button">迁移共享</button>`;
        row.append(move);
        const [target, dir] = move.elements;
        populate(target, storage, false);
        move.querySelector('[data-browse]').onclick = () => browse(target, dir, 'migrate');
        move.onsubmit = event => {
          event.preventDefault();
          void submit('migrate_share', { id: repo.id, disk: target.value, directory: dir.value.trim() });
        };
      }
    }
    async function submit(command, args) {
      dialog.querySelectorAll('button').forEach(b => { b.disabled = true; });
      dialog.oncancel = e => e.preventDefault();
      const moving = command === 'migrate_share';
      report(moving ? '正在复制并校验文件…' : '正在保存…');
      try {
        await invoke(command, args);
        await render();
        if (moving) await reload();
        report(moving ? '已迁移，请确认文件后恢复同步。' : '默认位置和预留空间已保存。');
      } catch (error) { report(error.message, true); }
      finally {
        dialog.oncancel = null;
        dialog.querySelectorAll('button').forEach(b => { b.disabled = false; });
      }
    }
    try { await render(); report(''); } catch (error) { report(error.message, true); }
  };
  const selectedDisk = command => pickers.get(command)?.select.value || undefined;
  selectedDisk.browse = receiving => pickers.get(receiving ? 'join_share' : 'start_share').browse();
  return selectedDisk;
}
