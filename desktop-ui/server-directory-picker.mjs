// All paths sent to the server are relative to the selected disk or default location.
const join = (parent, name) => parent ? parent + '/' + name : name;
const parentOf = path => path.split('/').slice(0, -1).join('/');

export function directoryPicker(invoke, source, input, purpose, initial = '') {
  const moving = purpose === 'migrate';
  const dialog = document.createElement('dialog');
  dialog.className = 'disk-dialog directory-picker';
  dialog.setAttribute('aria-label', '选择服务器目录');
  dialog.innerHTML = `
    <div class="flex items-center justify-between gap-2">
      <strong class="text-base">${moving ? '选择迁移目标的父目录' : '选择服务器目录'}</strong>
      <button type="button" class="settings-button" data-cancel>取消</button>
    </div>
    <select class="field-input" aria-label="服务器存储位置"></select>
    <nav aria-label="目录导航"></nav>
    <div class="directory-list" aria-label="子目录"></div>
    <div class="flex gap-2">
      <button type="button" class="settings-button" data-new>＋ 新建文件夹</button>
      <button type="button" class="settings-button" data-refresh>刷新</button>
    </div>
    <form hidden>
      <input required class="field-input" aria-label="新文件夹名称" placeholder="新文件夹名称">
      <button class="settings-button">创建并进入</button>
    </form>
    <label ${moving ? '' : 'hidden'}>迁移目标名称<input class="field-input" placeholder="填写尚不存在的目录名" data-target></label>
    <small data-path></small>
    <p role="status"></p>
    <button type="button" class="settings-button settings-apply" data-use>${moving ? '使用此目标' : '选择此目录'}</button>`;
  const get = key => dialog.querySelector(key);
  const disk = get('select'), list = get('.directory-list'), nav = get('nav');
  const use = get('[data-use]'), create = get('[data-new]'), form = get('form');
  const name = get('form input'), target = get('[data-target]'), status = get('[role=status]');
  for (const option of source.options) disk.add(option.cloneNode(true));
  disk.value = source.value;
  if (moving) target.value = input.value.trim().split('/').pop();
  let directory = initial, result, busy = false, chosen = null;
  const args = () => ({disk: disk.value || undefined, directory, purpose});
  function update() {
    const value = target.value.trim();
    const invalid = moving && (!value || value.startsWith('.') || /[\\/:]/.test(value)
      || result?.entries.some(entry => entry.name === value));
    get('[data-path]').textContent = result ? (moving && value ? join(result.path, value) : result.path) : '';
    status.textContent = result?.reason || (invalid ? '请输入尚不存在的单个目录名。' : '');
    use.disabled = !result || !!result.reason || invalid || busy || !form.hidden;
    create.disabled = !result?.writable || busy;
  }
  function link(parent, label, path, disabled = false) {
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = label;
    button.disabled = disabled;
    button.onclick = () => load(path);
    parent.append(button);
  }
  function render() {
    list.replaceChildren();
    nav.replaceChildren();
    link(nav, '根目录', '');
    let path = '';
    for (const part of directory.split('/').filter(Boolean)) {
      path = join(path, part);
      link(nav, '› ' + part, path);
    }
    if (directory) link(list, '↑  返回上级', parentOf(directory));
    for (const entry of result?.entries ?? []) {
      link(list, entry.name + (entry.reason ? ' · ' + entry.reason : '  ›'), join(directory, entry.name), !entry.enter);
    }
    if (result && !result.entries.length) list.append('没有可浏览的子目录');
    list.scrollTop = 0;
    update();
  }
  async function load(path, newName) {
    if (busy) return;
    busy = disk.disabled = true;
    form.hidden = true;
    status.textContent = newName ? '正在创建…' : '正在读取目录…';
    use.disabled = create.disabled = true;
    let error;
    try {
      if (newName) await invoke('create_directory', {...args(), name: newName});
      directory = path;
      result = null;
      result = await invoke('list_directories', args());
    } catch (e) { error = e.message || String(e); }
    finally {
      busy = disk.disabled = false;
      render();
      if (error) status.textContent = error;
    }
  }
  disk.onchange = () => load('');
  get('[data-refresh]').onclick = () => load(directory);
  get('[data-cancel]').onclick = () => dialog.close();
  create.onclick = () => {
    form.hidden = !form.hidden;
    name.value = '';
    update();
    if (!form.hidden) name.focus();
  };
  form.onsubmit = event => {
    event.preventDefault();
    const value = name.value.trim();
    if (!value || value.startsWith('.') || /[\\/:]/.test(value)) {
      status.textContent = '请输入单个文件夹名称。';
      return;
    }
    return load(join(directory, value), value);
  };
  target.oninput = update;
  use.onclick = () => {
    if (use.disabled) return;
    source.value = disk.value;
    chosen = moving ? join(directory, target.value.trim()) : directory;
    input.value = chosen;
    input.dispatchEvent(new Event('input'));
    dialog.close();
  };
  return new Promise(resolve => {
    dialog.onclose = () => { dialog.remove(); resolve(chosen); };
    document.body.append(dialog);
    dialog.showModal();
    void load(directory);
  });
}
