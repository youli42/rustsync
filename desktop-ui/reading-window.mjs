import { readerFor, bindComicTaps, putPosition, textAnchor } from './reading.mjs';
import { launchScript } from './js-plugin.mjs';

import { mountComicWall } from './comic-wall.mjs';
let context;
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

async function mountBook() {
  const {book, start = {}} = context;
  const {pages} = book;
  const novel = pages[0].file.ext ? readerFor(pages[0]) === 'text' : book.kind === '小说';
  const key = 'rustsync.reader.layout.1.' + (novel ? 'novel' : 'comic');
  let prefs = {};
  try { prefs = JSON.parse(localStorage.getItem(key)) || {}; } catch {}
  let wide = !!prefs.wide, rtl = !novel && !!prefs.rtl, dark = prefs.dark ?? !novel;
  let zoom = Math.max(50, Math.min(300, Number(prefs.zoom) || 100));
  let font = Math.max(14, Math.min(36, Number(prefs.font) || 20));
  let index = Math.max(0, Math.min(start.index || 0, pages.length - 1));
  let page = novel ? start.page || 0 : 0;
  let ticket = 0, more = false, anchor, ready = false;
  const stage = el('main', null, 'reader-stage');
  stage.tabIndex = 0;
  const header = el('nav', null, 'page-controls');
  const footer = el('footer', null, 'page-controls');
  const directory = el('dialog', null, 'page-directory');
  const counter = el('output');
  const slider = el('input');
  slider.type = 'range';
  slider.min = '1';
  slider.max = String(pages.length);
  slider.setAttribute('aria-label', novel ? '跳转章节' : '跳转页码');
  slider.onchange = () => show(Number(slider.value) - 1);
  const previous = button('上一页', () => page ? show(index, page - 1) :
    show(index - 1, novel ? Math.max(0, Math.ceil((pages[index - 1]?.file.size || 0) / 4096) - 1) : 0));
  const next = button('下一页', () => more ? show(index, page + 1) : show(index + 1));
  const fit = button('适宽', () => { wide = !wide; zoom = 100; layout(); });
  const direction = button('右起', () => { rtl = !rtl; layout(); });
  const scale = button('', () => { font = 20; zoom = 100; layout(); });
  scale.title = '重置大小';
  const adjust = delta => {
    if (novel) font = Math.max(14, Math.min(36, font + delta * 2));
    else zoom = Math.max(50, Math.min(300, zoom + delta * 25));
    layout();
  };
  const theme = button('', () => { dark = !dark; layout(); });
  const fullscreen = button('全屏', async () => {
    try {
      if (doc.fullscreenElement) await doc.exitFullscreen();
      else await doc.documentElement.requestFullscreen();
    } catch { message('当前窗口无法全屏', true); }
  });
  doc.onfullscreenchange = () => { fullscreen.textContent = doc.fullscreenElement ? '退出全屏' : '全屏'; };
  header.append(button('返回书架', closeWindow), button('目录', openDirectory), title);
  if (!novel) header.append(fit, direction);
  header.append(button('−', () => adjust(-1)), scale, button('+', () => adjust(1)), theme, fullscreen);
  footer.append(previous, slider, counter, next);
  root.classList.add('page-reader');
  if(!novel){
    root.classList.add('immersive');
    bindComicTaps(stage,zone=>{
      if(zone==='menu')root.classList.toggle('immersive');
      else if(ready)((zone==='right')!==rtl?next:previous).click();
    });
    document.addEventListener('keydown',event=>{
      if(event.key==='Escape'&&!directory.open)root.classList.remove('immersive');
    });
  }
  root.replaceChildren(header, notice, stage, footer, directory);
  layout();

  function layout() {
    const offset = anchor?.capture();
    root.classList.toggle('night', dark);
    theme.textContent = dark ? '浅色' : '深色';
    direction.setAttribute('aria-pressed', String(rtl));
    fit.setAttribute('aria-pressed', String(wide && zoom === 100));
    slider.dir = rtl ? 'rtl' : 'ltr';
    stage.classList.toggle('wide', wide);
    stage.style.setProperty('--page-width', zoom + '%');
    stage.style.fontSize = font + 'px';
    scale.textContent = novel ? font + 'px' : zoom === 100 && !wide ? '整页' : zoom + '%';
    if (offset != null) anchor.restore(offset);
    try { localStorage.setItem(key, JSON.stringify({wide, rtl, dark, font, zoom})); }
    catch { message('无法保存阅读设置', true); }
  }

  async function loadImage(file, thumb = false) {
    const full = !thumb && file.availability === 'local' && !(file.size > 64 * 1024 * 1024);
    const bytes = await invoke(full ? 'preview_file' : 'card_thumbnail', fileArgs(file));
    const image = el('img');
    image.alt = file.name;
    image.src = URL.createObjectURL(new Blob([new Uint8Array(bytes)], {type:full ? file.previewType : 'image/jpeg'}));
    try { await image.decode(); } finally { URL.revokeObjectURL(image.src); }
    return image;
  }

  function openDirectory() {
    const list = el('div', null, novel ? 'chapters' : 'thumbnails');
    const bar = el('nav', null, 'page-controls');
    bar.append(el('strong', novel ? '章节目录' : '页面缩略图'), button('关闭', () => directory.close()));
    directory.replaceChildren(bar, list);
    directory.showModal();
    const observer = new IntersectionObserver(entries => {
      for (const {target, isIntersecting} of entries) {
        if (!isIntersecting) continue;
        observer.unobserve(target);
        loadImage(pages[target.dataset.page].file, true).then(img => target.prepend(img)).catch(() => {});
      }
    }, {root:list});
    directory.onclose = () => { observer.disconnect(); directory.replaceChildren(); };
    pages.forEach(({file}, i) => {
      const entry = button((i + 1) + ' · ' + file.name, () => { directory.close(); show(i); });
      entry.dataset.page = String(i);
      entry.title = file.path;
      entry.setAttribute('aria-current', String(i === index));
      list.append(entry);
      if (!novel) observer.observe(entry);
    });
    list.children[index].scrollIntoView({block:'center'});
  }

  function record() {
    if (!ready || !context.storageKey) return;
    const {file} = pages[index];
    try {
      const previousMark = JSON.parse(localStorage.getItem(context.storageKey) || '{}');
      const mark = {...previousMark, path:file.path, hash:file.contentHash, page, y:stage.scrollTop,
        offset:anchor?.capture(), member:null, received:false, time:Date.now(),
        done:next.disabled && stage.scrollTop + stage.clientHeight >= stage.scrollHeight - 10};
      localStorage.setItem(context.storageKey, JSON.stringify(mark));
      putPosition(localStorage, context.repo.backendId, mark);
    } catch { message('无法保存阅读进度', true); }
  }
  stage.onscroll = record;
  window.addEventListener('pagehide', record);
  async function show(i, p = 0, y = 0, offset) {
    if (!pages[i] || p < 0) return;
    const current = ++ticket;
    const {file, arts = []} = pages[i];
    ready = more = false;
    anchor = null;
    index = i;
    page = p;
    slider.value = String(i + 1);
    previous.disabled = !i && !p;
    next.disabled = novel || i === pages.length - 1;
    title.textContent = context.title + ' · ' + file.name;
    counter.textContent = novel ? '第 ' + (i + 1) + ' 章 · ' + (p + 1) + ' 页' : (i + 1) + ' / ' + pages.length;
    stage.replaceChildren();
    message('正在读取…');
    try {
      if (novel) {
        const result = await invoke('reading_page', {...fileArgs(file), page:p});
        if (current !== ticket) return;
        more = result.truncated;
        next.disabled = !more && i === pages.length - 1;
        if (!p) for (const art of arts) {
          const image = await loadImage(art).catch(() => null);
          if (current !== ticket) return;
          if (image) stage.append(image);
        }
        const paragraph = el('p', result.content);
        stage.append(paragraph);
        anchor = textAnchor(stage, paragraph, result.start);
      } else {
        const image = await loadImage(file);
        if (current !== ticket) return;
        image.draggable=false;
        image.title = '点击两侧翻页，中间显示或隐藏菜单';
        stage.append(image);
      }
      message(!novel && (file.availability !== 'local' || file.size > 64 * 1024 * 1024) ? '仅显示预览图' : '');
      stage.scrollTop = y;
      if (offset != null) anchor?.restore(offset);
      ready = true;
      record();
    } catch (error) {
      if (current !== ticket) return;
      next.disabled = i === pages.length - 1;
      root.classList.remove('immersive');
      message('无法打开 ' + file.name + ' · ' + error, true);
    }
  }
  window.addEventListener('keydown', event => {
    if (directory.open || event.ctrlKey || event.metaKey || event.altKey || event.target === slider) return;
    if (event.key === '+' || event.key === '-') {
      event.preventDefault();
      adjust(event.key === '+' ? 1 : -1);
      return;
    }
    const keys = {ArrowRight:rtl ? previous : next, ArrowLeft:rtl ? next : previous,
      PageDown:next, PageUp:previous, f:fullscreen};
    if (Object.hasOwn(keys, event.key)) { event.preventDefault(); keys[event.key].click(); }
  });
  await show(index, page, start.y, start.offset);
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
  root.className='ink-reader';
  title.before(button('返回书架',closeWindow));
  const app = {...plugin, builtin:true,
    authorize:r=>invoke('plugin_manager',{request:{action:'resolve',plugin:plugin.id,repo:r.backendId,version:plugin.version}}), resolveSettings:() => plugin.settings || {}, configured:() => plugin.configured || []};
  const stop = launchScript({app, singleWork:true, body:root, repos:() => [repo], pick, files:() => repo.files,
    cardBlob:async (r, file) => new Blob([await invoke('card_thumbnail', {id:r.backendId, path:file.path})], {type:'image/jpeg'}),
    invoke, message});
  window.addEventListener('beforeunload', stop);
}

async function boot(){
  context=JSON.parse(await invoke('reader_context'));
  title.textContent=context.title;
  if(context.mode==='wall')return mountComicWall({context,root,invoke,el,button,message});
  if(!context.book?.pages?.length)throw Error('没有可阅读的内容');
  return context.mode==='ink'?mountPlugin():mountBook();
}
boot().catch(error=>message(String(error),true));
