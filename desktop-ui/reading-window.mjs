import { launchScript } from './js-plugin.mjs';

const params = new URLSearchParams(location.search);
const decodeContext = value => {
  if (!value) return null;
  try {
    const binary = atob(value.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - value.length % 4) % 4));
    const bytes = Uint8Array.from(binary, char => char.charCodeAt(0));
    return JSON.parse(new TextDecoder().decode(bytes));
  } catch { return null; }
};
const context = decodeContext(params.get('context'));
const doc = document;
const root = doc.querySelector('#readerRoot');
const title = doc.querySelector('#readerTitle');
const notice = doc.querySelector('#readerNotice');
const invoke = (command, args) => window.__TAURI__?.core?.invoke(command, args);
const el = (tag, text, className) => {
  const node = doc.createElement(tag);
  if (text != null) node.textContent = text;
  if (className) node.className = className;
  return node;
};
const button = (text, action) => {
  const node = el('button', text);
  node.type = 'button';
  node.addEventListener('click', action);
  return node;
};
const closeWindow = () => {
  const current = window.__TAURI__?.window?.getCurrentWindow?.();
  if (current?.close) void current.close();
  else window.close();
};
function message(text, error = false) {
  notice.textContent = text || '';
  notice.className = error ? 'reader-error' : '';
}
function fileArgs(file) { return {id: context.repo.backendId, path: file.path}; }

function saveMark(book, page, y, offset) {
  const file = book.pages[page]?.file;
  if (!file?.path || !context.storageKey) return;
  let previous = {};
  try { previous = JSON.parse(localStorage.getItem(context.storageKey) || '{}') || {}; } catch {}
  const mark = {...previous, path:file.path, hash:file.contentHash, page, y:Math.max(0, Math.round(y || 0)), time:Date.now(), done:false};
  if (offset != null) mark.offset = offset;
  try { localStorage.setItem(context.storageKey, JSON.stringify(mark)); } catch {}
}

async function mountBook() {
  const book = context.book, pages = book.pages || [];
  let index = Math.max(0, Math.min(context.start?.index || 0, pages.length - 1));
  let page = Math.max(0, context.start?.page || 0);
  let ticket = 0;
  let scrollY = context.start?.y || 0;
  const novel = book.kind === 'С˵';
  const stage = el('main', null, 'reader-stage');
  const bar = el('div', null, 'reader-toolbar');
  const selector = el('select');
  selector.setAttribute('aria-label', novel ? 'chapter' : 'page');
  pages.forEach((entry, i) => { const option = el('option', entry.file.name); option.value = String(i); selector.append(option); });
  const previous = button('Previous', () => show(index, page - 1));
  const next = button('Next', () => show(index, novel ? page + 1 : 0));
  bar.append(button('Back to shelf', closeWindow), selector, previous, next);
  root.append(bar, notice, stage);
  selector.addEventListener('change', () => show(Number(selector.value), 0));
  async function show(nextIndex, nextPage) {
    if (nextIndex < 0 || nextIndex >= pages.length || nextPage < 0) return;
    const entry = pages[nextIndex], file = entry.file;
    index = nextIndex; page = nextPage; selector.value = String(index);
    const current = ++ticket;
    previous.disabled = !index && !page;
    next.disabled = novel ? (file.size != null && (page + 1) * 4096 >= file.size) && index === pages.length - 1 : index === pages.length - 1;
    title.textContent = `${context.title} · ${file.name}`;
    stage.replaceChildren(); message('Loading…');
    try {
      if (novel) {
        const result = await invoke('reading_page', {...fileArgs(file), page});
        if (current !== ticket) return;
        stage.append(el('small', `${file.name} · page ${page + 1}`), el('p', result.content));
      } else {
        const bytes = await invoke(file.availability === 'local' ? 'preview_file' : 'card_thumbnail', fileArgs(file));
        if (current !== ticket) return;
        const image = el('img'); image.alt = file.name;
        image.src = URL.createObjectURL(new Blob([bytes], {type:file.previewType || 'image/jpeg'}));
        stage.append(image);
      }
      message('');
      stage.scrollTop = scrollY;
      saveMark(book, index, stage.scrollTop, context.start?.offset);
      stage.onscroll = () => { scrollY = stage.scrollTop; saveMark(book, index, scrollY); };
    } catch (error) { if (current === ticket) message(String(error), true); }
  }
  window.addEventListener('beforeunload', () => saveMark(book, index, stage.scrollTop));
  await show(index, page);
}

async function mountPlugin() {
  const plugin = context.plugin;
  if (!plugin?.javascript) throw Error('Reader plugin is unavailable');
  const pick = el('select');
  const repo = {id:context.repo.id, backendId:context.repo.backendId, name:context.repo.name, files:context.book.pages.map(p=>p.file)};
  const option = el('option', repo.name || repo.backendId);
  option.value = repo.id || repo.backendId;
  pick.append(option);
  pick.value = option.value;
  const app = {...plugin, builtin:true, resolveSettings:() => plugin.settings || {}, configured:() => plugin.configured || []};
  const stop = launchScript({app, body:root, repos:() => [repo], pick, files:() => repo.files,
    cardBlob:async (r, file) => new Blob([await invoke('card_thumbnail', {id:r.backendId, path:file.path})], {type:'image/jpeg'}),
    invoke, message});
  window.addEventListener('beforeunload', stop);
}

if (!context?.repo?.backendId || !context.book?.pages?.length) {
  title.textContent = 'Reader'; message('This reading window could not load its work.', true);
} else {
  title.textContent = context.title;
  void (context.mode === 'ink' ? mountPlugin() : mountBook()).catch(error => message(String(error), true));
}
