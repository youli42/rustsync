import { compareText, displayRows, highlight } from './review-diff.mjs';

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

function cell(number, value, kind = '', peer) {
  const el = node('div', 'cell ' + (value == null ? 'blank' : kind));
  if (value == null) return el;
  const sign = kind === 'add' ? '+' : kind === 'del' ? '−' : '';
  el.append(node('span','num', number + ' ' + sign));
  const [before, change, after] = highlight(value, peer);
  const src = node('span','source',before);
  if (change) src.append(node('mark','',change));
  if (after) src.append(after);
  el.append(src);
  return el;
}

function showLines(ui, model, split, preview) {
  const expanded = new Set(preview ? model.groups : []);
  let { rows, jumps } = displayRows(model, split, expanded);
  let page = 0, jump = -1;
  ui.body.classList.toggle('split', split);
  function move(index) {
    jump = (index + jumps.length) % jumps.length;
    paint(Math.floor(jumps[jump] / pageSize));
    const line = ui.body.children[jumps[jump] % pageSize];
    line.classList.add('jump');
    line.scrollIntoView({block:'center'});
    counter.textContent = (jump + 1) + ' / ' + jumps.length;
  }
  const counter = node('span', '', jumps.length + ' 处变化');
  if (jumps.length) {
    ui.info.append(counter, button('↑ 上一处', () => move(jump < 0 ? -1 : jump - 1)),
      button('↓ 下一处', () => move(jump + 1)));
  }
  function paint(index) {
    page = index;
    ui.body.scrollTop = 0;
    ui.body.replaceChildren(...rows.slice(page * pageSize, (page+1)*pageSize).map(row => {
      if (row.fold) return button('展开 ' + (row.fold.old - 6) + ' 行相同内容', () => {
        const top = ui.body.scrollTop;
        expanded.add(row.fold);
        ({ rows, jumps } = displayRows(model, split, expanded));
        paint(page);
        ui.body.scrollTop = top;
      }, 'fold');
      const el = node('div','line');
      const { i,j } = row;
      if (split || i !== null) {
        const number = !preview && !split && !row.edit ? (i+1) + '·' + (j+1) : i+1;
        el.append(cell(number,model.a[i],row.edit ? 'del':'',row.edit ? model.b[row.peerB] : null));
      }
      if (split || i === null) el.append(cell(j+1,model.b[j],row.edit ? 'add':'',row.edit ? model.a[row.peerA] : null));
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

export async function openReview({ id, path, anchor, compare, invoke, formatBytes, canExport, onChange }) {
  const dialog = document.getElementById('review');
  if (dialog.open) return;
  const ui = {};
  for (const name of 'Path Close Refresh Rail Tools Preview Compare Split Unified Ignore IgnoreLabel Choices A B Swap Info Body Pages Footer Status Export ExportB Copy Restore Confirm Question Cancel Apply'.split(' ')) {
    ui[name[0].toLowerCase()+name.slice(1)] = document.getElementById('review'+name);
  }
  const narrow = window.matchMedia('(max-width: 920px)');
  let split = !narrow.matches;
  let versions = [], a, b, head, serial = 0, busy = false, changed = false;
  const cache = new Map();
  const active = n => dialog.open && n === serial;
  ui.path.textContent = ui.path.title = path;
  ui.ignore.checked = false;
  ui.confirm.hidden = true;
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
    if (busy || !ui.confirm.hidden) return;
    if (v === b) b = a;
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
      el.ondblclick = () => {
        if (versions.length < 2) return;
        compare = true;
        b = v === head ? versions[1] : head ?? versions.find(other => other !== v);
        void pick(v);
      };
      ui.rail.append(el);
    }
    for (const select of [ui.a,ui.b]) {
      select.replaceChildren(...versions.map(v => {
        const option = node('option','',title(v));
        option.value = v.id;
        return option;
      }));
    }
  }

  function updateControls() {
    ui.choices.hidden = ui.ignoreLabel.hidden = ui.split.hidden = ui.unified.hidden = !compare;
    pressed(ui.preview,!compare);
    pressed(ui.compare,compare);
    ui.compare.disabled = !b;
    ui.split.disabled = narrow.matches;
    pressed(ui.split,split && !narrow.matches);
    pressed(ui.unified,!split || narrow.matches);
    ui.a.value = a.id;
    if (b) ui.b.value = b.id;
    versions.forEach((v,i) => {
      const el = ui.rail.children[i+1];
      pressed(el, v === a);
      el.lastChild.textContent = !compare ? '' : v === a ? 'A' : v === b ? 'B' : '';
    });
    ui.copy.hidden = a.current;
    ui.restore.hidden = a.current || !head;
    ui.restore.textContent = compare ? '恢复 A 版本' : '恢复此版本';
    ui.copy.textContent = compare ? '恢复 A 副本' : '恢复副本';
    ui.export.hidden = !canExport || a.current;
    ui.export.textContent = compare ? '导出 A' : '导出到仓库外';
    ui.exportB.hidden = !canExport || !compare || b?.current;
    ui.status.textContent = !head ? '该记录没有关联的当前版本，可恢复副本。' :
      !b ? '暂无旧版本，可在仓库设置中查看保留策略。' : '仅查看本机内容，不会自动下载。';
  }
  function describe(v, doc) {
    if (!v.current) return title(v);
    if (!doc.working) return '当前版本 · 本机记录';
    if (!doc.hash) return '本机工作文件';
    return doc.hash === v.hash ? '当前版本 · 工作文件' : '本机工作文件 · 尚未同步';
  }

  async function render() {
    if (!a || busy || !ui.confirm.hidden) return;
    const n = ++serial;
    updateControls();
    ui.info.replaceChildren();
    ui.restore.disabled = ui.copy.disabled = true;
    message('正在读取版本…');
    const selected = compare ? [a,b] : [a];
    try {
      const docs = await Promise.all(selected.map(read));
      if (!active(n)) return;
      ui.restore.disabled = ui.copy.disabled = false;
      const [left,right] = docs;
      const description = docs.map((doc,i) => describe(selected[i],doc)+' · '+formatBytes(doc.size));
      const summary = node('span','grow',description.join(' → '));
      ui.info.append(summary);
      if (docs.some(doc => doc.reason)) {
        message(docs.map((d,i) => description[i] + '  ' + (d.reason || '文本') + '  ' + (d.hash || '')).join('\n\n'));
        return;
      }
      if (!compare) {
        if (!left.text) return message('空文件');
        const lines = left.text.split('\n', 100002);
        if (lines.at(-1) === '') lines.pop();
        if (lines.length > 100000) return message(canExport ? '超过 10 万行，请导出后查看。' : '超过 10 万行，无法预览。');
        showLines(ui, { a:lines, b:[], groups:[{ i:0,j:0,old:lines.length,next:0,edit:false }] }, false, true);
        return;
      }
      const model = compareText(window.Diff.diffArrays,left.text,right.text,ui.ignore.checked);
      if (!model.plus && !model.minus) {
        return message(ui.ignore.checked && left.text !== right.text ? '忽略空白后内容相同' : '两个版本内容相同');
      }
      summary.textContent += '  ·  +' + model.plus + '  −' + model.minus;
      showLines(ui,model,split && !narrow.matches,false);
    } catch (error) {
      if (active(n)) message('无法查看版本，' + String(error));
    }
  }

  async function refresh() {
    const n = ++serial;
    versions = [];
    cache.clear();
    a = b = head = null;
    ui.tools.hidden = ui.choices.hidden = ui.footer.hidden = true;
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
      compare = Boolean(compare && b);
      ui.tools.hidden = ui.footer.hidden = false;
      timeline();
      await render();
      if (active(n+1)) ui.rail.children[versions.indexOf(a)+1].scrollIntoView({block:'nearest',inline:'nearest'});
    } catch (error) {
      if (active(n)) message('无法读取版本，'+String(error));
    }
  }

  function lock(value) {
    busy = value;
    ui.close.disabled = ui.refresh.disabled = value;
    ui.rail.inert = ui.tools.inert = ui.choices.inert = ui.footer.inert = ui.confirm.inert = value;
  }
  async function save(v) {
    lock(true);
    ui.status.textContent = '请选择仓库外的目录…';
    try {
      ui.status.textContent = await invoke('export_version',{ id,path,version:v.id }) ?? '已取消导出。';
    } catch (error) { ui.status.textContent = String(error); }
    finally { lock(false); }
  }
  function cancel() {
    ui.confirm.hidden = true;
    ui.footer.hidden = false;
    ui.rail.inert = ui.tools.inert = ui.choices.inert = ui.refresh.disabled = false;
  }
  function ask(copy) {
    const v = a;
    ui.confirm.hidden = false;
    ui.footer.hidden = true;
    ui.rail.inert = ui.tools.inert = ui.choices.inert = ui.refresh.disabled = true;
    ui.question.textContent = path + ' · ' + title(v) + ' · ' + formatBytes(v.size) + '\n' +
      (copy ? '将在仓库内新建副本并同步给其他设备，原文件保持不变。' :
      '将覆盖当前文件（记录于 ' + date(head) + '），随后同步给其他设备。');
    ui.apply.textContent = copy ? '确认新建同步副本' : '确认覆盖并同步';
    ui.cancel.focus();
    ui.apply.onclick = async () => {
      lock(true);
      ui.question.textContent = '正在校验并恢复…';
      try {
        const result = await invoke('local_versions',{ id,path,version:v.id, action:copy?'copy':'restore',
          ...(!copy ? {expected:path,head:head.id} : {}) });
        changed = true;
        cancel();
        ui.status.textContent = copy ? '已恢复到 '+result+'，将参与同步。' : '已恢复，下一轮同步将提交变更。';
        if (!copy) {
          cache.clear();
          ui.tools.hidden = ui.choices.hidden = true;
          ui.rail.replaceChildren();
          ui.info.replaceChildren();
          a = b = null;
          message('已恢复此版本。请在同步后刷新版本列表。');
          for (const el of [ui.copy,ui.restore,ui.export,ui.exportB]) el.hidden = true;
        }
      } catch (error) {
        cancel();
        ui.status.textContent = '恢复失败，'+String(error);
      } finally { lock(false); }
    };
  }

  ui.close.onclick = () => dialog.close();
  ui.refresh.onclick = refresh;
  ui.preview.onclick = () => { compare = false; return render(); };
  ui.compare.onclick = () => { compare = true; return render(); };
  ui.split.onclick = () => { split = true; return render(); };
  ui.unified.onclick = () => { split = false; return render(); };
  ui.ignore.onchange = render;
  ui.a.onchange = () => pick(versions.find(v => v.id === Number(ui.a.value)));
  ui.b.onchange = () => {
    const v = versions.find(v => v.id === Number(ui.b.value));
    if (v === a) a = b;
    b = v;
    return render();
  };
  ui.swap.onclick = () => pick(b);
  ui.export.onclick = () => save(a);
  ui.exportB.onclick = () => save(b);
  ui.copy.onclick = () => ask(true);
  ui.restore.onclick = () => ask(false);
  ui.cancel.onclick = cancel;
  dialog.oncancel = event => {
    if (busy || !ui.confirm.hidden) event.preventDefault();
    if (!busy && !ui.confirm.hidden) cancel();
  };
  dialog.onkeydown = event => {
    if (busy || !a || !ui.confirm.hidden || event.target.tagName === 'SELECT') return;
    const step = {ArrowDown:1, ArrowUp:-1}[event.key];
    if (!step) return;
    event.preventDefault();
    const i = versions.indexOf(a)+step;
    if (versions[i]) {
      void pick(versions[i]);
      ui.rail.children[i+1].scrollIntoView({block:'nearest',inline:'nearest'});
    }
  };
  narrow.onchange = () => { if (compare) void render(); };
  dialog.onclose = () => {
    ++serial;
    versions = [];
    a = b = head = null;
    ui.apply.onclick = null;
    narrow.onchange = null;
    cache.clear();
    cancel();
    ui.rail.replaceChildren();
    ui.body.replaceChildren();
    ui.info.replaceChildren();
    ui.pages.replaceChildren();
    if (changed) onChange();
  };
  await refresh();
}
