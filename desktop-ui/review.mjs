const node = (tag, cls, text) => {
  const el = document.createElement(tag);
  el.className = cls;
  if (text != null) el.textContent = text;
  return el;
};
const button = (text, action, cls = '') => {
  const el = node('button', cls, text);
  el.onclick = action;
  return el;
};
const date = v => new Date(v.recorded_ms).toLocaleString('zh-CN', { hour12:false });
const title = v => v.current ? '当前版本' : date(v) + ' · #' + v.id;
const pressed = (el, yes) => el.setAttribute('aria-pressed', String(yes));
const pageSize = 400;

function showLines(ui, rows) {
  function paint(page) {
    ui.body.scrollTop = 0;
    ui.body.replaceChildren(...rows.slice(page * pageSize, (page+1)*pageSize).map((text, i) => {
      const el = node('div','line');
      const cell = node('div','cell');
      cell.append(node('span','num',page * pageSize + i + 1), node('span','source',text));
      el.append(cell);
      return el;
    }));
    ui.pages.hidden = rows.length <= pageSize;
    if (!ui.pages.hidden) {
      const prev = button('上一页', () => paint(page-1));
      const next = button('下一页', () => paint(page+1));
      prev.disabled = page === 0;
      next.disabled = (page+1)*pageSize >= rows.length;
      ui.pages.replaceChildren(prev, node('span','meta',(page+1)+' / '+Math.ceil(rows.length/pageSize)), next);
    }
  }
  paint(0);
}

export async function openReview({ id, path, anchor, invoke, formatBytes }) {
  const dialog = document.getElementById('review');
  if (dialog.open) return;
  const ui = {};
  for (const name of 'Path Close Refresh Rail Info Body Pages Footer Status'.split(' ')) {
    ui[name[0].toLowerCase()+name.slice(1)] = document.getElementById('review'+name);
  }
  let versions = [], a, b, head, serial = 0;
  const cache = new Map();
  const active = n => dialog.open && n === serial;
  ui.path.textContent = ui.path.title = path;
  ui.status.textContent = '';
  dialog.showModal();

  function message(text) {
    ui.body.replaceChildren(node('p','empty', text));
    ui.pages.hidden = true;
  }
  function read(v) {
    if (!cache.has(v.id)) {
      if (cache.size >= 3) cache.delete(cache.keys().next().value);
      cache.set(v.id, invoke('version_document',{ id, path, version:v.id, working:v.current }));
    }
    return cache.get(v.id);
  }
  function pick(v) {
    a = v;
    return render();
  }
  function timeline() {
    const count = versions.filter(v => !v.current).length;
    ui.rail.replaceChildren(node('h3','', '本机历史 · ' + count + ' 个旧版本'));
    for (const v of versions) {
      const el = button('', () => pick(v), 'revision'+(v.current?' live':''));
      el.title = date(v) + ' · #' + v.id + '\n' + v.hash;
      const text = node('span','',v.current ? '当前版本' : date(v));
      text.append(node('small','',formatBytes(v.size)+' · #'+v.id));
      el.append(text,node('b',''));
      ui.rail.append(el);
    }
  }

  function updateControls() {
    versions.forEach((v,i) => {
      const el = ui.rail.children[i+1];
      pressed(el, v === a);
    });
    ui.status.textContent = !head ? '该记录没有关联的当前版本。' :
      !b ? '暂无旧版本，可在仓库设置中查看保留策略。' : '仅查看本机内容，不会自动下载。';
  }
  function describe(v, doc) {
    if (!v.current) return title(v);
    if (!doc.working) return '当前版本 · 本机记录';
    if (!doc.hash) return '本机工作文件';
    return doc.hash === v.hash ? '当前版本 · 工作文件' : '本机工作文件 · 尚未同步';
  }

  async function render() {
    if (!a) return;
    const n = ++serial;
    updateControls();
    ui.info.replaceChildren();
    message('正在读取版本…');
    const selected = [a];
    try {
      const docs = await Promise.all(selected.map(read));
      if (!active(n)) return;
      const [left] = docs;
      const description = docs.map((doc,i) => describe(selected[i],doc)+' · '+formatBytes(doc.size));
      const summary = node('span','grow',description.join(' → '));
      ui.info.append(summary);
      if (docs.some(doc => doc.reason)) {
        message(docs.map((d,i) => description[i] + '  ' + (d.reason || '文本') + '  ' + (d.hash || '')).join('\n\n'));
        return;
      }
      if (!left.text) return message('空文件');
      const lines = left.text.split('\n', 100002);
      if (lines.at(-1) === '') lines.pop();
      if (lines.length > 100000) return message('超过 10 万行，无法完整预览。');
      showLines(ui, lines);
    } catch (error) {
      if (active(n)) message('无法查看版本，' + String(error));
    }
  }

  async function refresh() {
    const n = ++serial;
    versions = [];
    cache.clear();
    a = b = head = null;
    ui.footer.hidden = true;
    ui.rail.replaceChildren();
    ui.info.replaceChildren();
    message('正在读取本机版本…');
    try {
      versions = await invoke('version_timeline',{ id,path,anchor });
      if (!active(n)) return;
      if (!versions.length) return message('本机暂无该文件的版本。请检查仓库的历史保留设置，或在全部版本中查找已删除的记录。');
      head = versions.find(v => v.current);
      a = versions.find(v => v.id === anchor) ?? versions.find(v => !v.current) ?? head;
      b = versions.find(v => v !== a);
      ui.footer.hidden = false;
      timeline();
      await render();
      if (active(n+1)) ui.rail.children[versions.indexOf(a)+1].scrollIntoView({block:'nearest',inline:'nearest'});
    } catch (error) {
      if (active(n)) message('无法读取版本，'+String(error));
    }
  }

  ui.close.onclick = () => dialog.close();
  ui.refresh.onclick = refresh;
  dialog.onkeydown = event => {
    if (!a || event.target.tagName === 'SELECT') return;
    const step = {ArrowDown:1, ArrowUp:-1}[event.key];
    if (!step) return;
    event.preventDefault();
    const i = versions.indexOf(a)+step;
    if (versions[i]) {
      void pick(versions[i]);
      ui.rail.children[i+1].scrollIntoView({block:'nearest',inline:'nearest'});
    }
  };
  dialog.onclose = () => {
    ++serial;
    versions = [];
    a = b = head = null;
    cache.clear();
    ui.rail.replaceChildren();
    ui.body.replaceChildren();
    ui.info.replaceChildren();
    ui.pages.replaceChildren();
  };
  await refresh();
}
