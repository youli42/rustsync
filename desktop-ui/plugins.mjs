import { accessLabels, parseScript, checkScript, launchScript, forgetScript } from './js-plugin.mjs';
import readerSource from './assets/reader-source.mjs';
export const featured = [
  {id:'local.photo-shelf', api_version:1, version:'1.0', name:'图片画廊', description:'按最近修改时间浏览图片，或按文件名顺序翻页。',
   views:[{name:'最近图片', layout:'gallery', sort:'recent', extensions:['jpg','jpeg','png','webp','gif','bmp']},
          {name:'顺序阅读', layout:'reader', sort:'path', extensions:['jpg','jpeg','png','webp','gif','bmp']}]},
  {id:'local.notes', api_version:1, version:'1.0', name:'文档速览', description:'集中浏览文本文档、笔记和日志，预览本机文件的前 32 KiB。',
   views:[{name:'最近编辑', layout:'list', sort:'recent', extensions:['txt','md','log','csv','json']}]},
  parseScript(readerSource),
];

export function matchFiles(files, view) {
  const types = new Set(view.extensions);
  const natural = new Intl.Collator('zh-CN', {numeric:true});
  return files.filter(f => f.type === 'file' && types.has(f.ext)).sort((a,b) =>
    (view.sort === 'recent' ? (b.modifiedMs||0)-(a.modifiedMs||0) : view.sort === 'size' ? b.size-a.size : 0)
      || natural.compare(a.path,b.path));
}

export function pluginManager({cardBlob,byId, document, invoke, state, panels, configure, files, formatBytes, closeDrawers}) {
  const dialog = byId('pluginDialog'), body = byId('pluginBody'), notice = byId('pluginNotice');
  const search = byId('pluginSearch'), picker = byId('pluginFile');
  let data, tab = 'installed', busy = false, revision = 0, urls = [], page = 'manager', serial = 0;
  function el(tag, text, cls) {
    const node = document.createElement(tag);
    if (text != null) node.textContent = text;
    if (cls) node.className = cls;
    return node;
  }
  function button(label, action, cls) {
    const node = el('button', label, cls);
    node.type = 'button';
    node.addEventListener('click', action);
    return node;
  }
  function message(text = '', error = false) {
    notice.textContent = text;
    notice.hidden = !text;
    notice.className = error ? 'plugin-error' : '';
  }
  let stopScript;
  function release() {
    stopScript?.();
    stopScript = null;
    revision++;
    for (const url of urls) URL.revokeObjectURL(url);
    urls = [];
    body.replaceChildren();
    body.scrollTop = 0;
  }
  function screen(mode, title) {
    page = mode;
    release();
    message();
    byId('pluginTitle').textContent = title;
    byId('pluginTabs').hidden = byId('pluginInstall').hidden = mode !== 'manager';
    byId('pluginBack').hidden = mode === 'manager';
    dialog.dataset.page = mode;
  }
  const repos = () => state.repos.filter(r => !r.pending);
  function repoSelect(onChange) {
    const select = el('select');
    select.setAttribute('aria-label','选择仓库');
    for (const repo of repos()) {
      const opt = el('option', repo.name);
      opt.value = repo.id;
      opt.selected = repo.id === state.activeRepoId;
      select.append(opt);
    }
    if (onChange) select.addEventListener('change', onChange);
    return select;
  }
  function installed() {
    return [...data.services.map(service => ({...service.descriptor,service,enabled:service.enabled})),
      ...Object.values(data.registry.installed).map(p => ({...p,enabled:!data.registry.disabled.includes(p.id)}))];
  }
  function shortcuts() {
    const list = installed(), enabled = list.filter(p => p.enabled);
    byId('pluginSummary').textContent = '已安装 ' + list.length + ' 个 · 已启用 ' + enabled.length + ' 个';
    byId('pluginCount').textContent = enabled.length || '';
    const side = byId('pluginShortcuts');
    const apps = enabled.filter(p => !p.service);
    side.hidden = !apps.length;
    side.replaceChildren(...apps.map(p => button(p.name, () => open(p.id), 'plugin-nav')));
  }
  async function load(request = {action:'list'}, launch) {
    if (busy) return;
    const changing = request.action !== 'list', ticket = ++serial;
    if (changing) busy = true;
    body.inert = changing;
    try {
      const result = await invoke('plugin_manager',{request});
      if (ticket !== serial) return;
      if (request.action === 'remove') forgetScript(request.plugin);
      data = result;
      shortcuts();
      if (!dialog.open) return;
      const app = launch && installed().find(p => p.id === launch && p.enabled && !p.service);
      if (app) return run(app);
      if (changing) {tab = 'installed'; search.value = '';}
      render();
      if (data.warnings.length) message(data.warnings.join(' · '), true);
      else if (changing) message({install:'已安装并启用，可从侧栏打开。',remove:'已卸载插件。',toggle:request.enabled?'已启用插件。':'已停用插件。'}[request.action]);
    } catch (e) {
      if (ticket === serial && dialog.open) message(String(e), true);
    } finally {
      if (ticket === serial) { busy = false; body.inert = false; }
    }
  }
  function open(id) {
    closeDrawers();
    if (!dialog.open) dialog.showModal();
    search.value = '';
    tab = 'installed';
    screen('manager','插件管理');
    message('正在读取插件…');
    return load({action:'list'},id);
  }
  function confirm(title, text, label, request, danger = false) {
    screen('confirm',title);
    const section = el('section',null,'plugin-card');
    section.append(el('p',text));
    const row = el('div',null,'plugin-actions');
    async function submit() {
      if (request.manifest?.javascript) {
        const ticket=revision;
        message('正在检查 JavaScript 插件…');
        try { await checkScript(request.manifest.javascript); }
        catch (e) { if (revision===ticket) message(String(e),true); return; }
        if (revision!==ticket) return;
      }
      await load(request);
    }
    row.append(button('取消',render), button(label, submit,danger?'plugin-danger':'plugin-primary'));
    section.append(row);
    body.append(section);
  }
  function install(manifest) {
    if ([2,3].includes(manifest?.api_version) && typeof manifest.javascript === 'string') {
      const upgrade=manifest.api_version===3 && Object.hasOwn(data.registry.installed,manifest.id);
      return confirm((upgrade?'覆盖更新 ':'安装 ')+manifest.name, manifest.id+' · v'+manifest.version+' · JavaScript\n'+manifest.description+
        '\n\n权限 · '+(accessLabels[manifest.access]||'图片目录预览')+' '+(manifest.extensions||[]).join(', ')+'\n可访问对应文件元数据和本机进度。脚本在 QuickJS 中执行，不提供网络、文件写入或原生命令。'+
        (state.server?'\n将安装到当前服务器，供其他管理端使用。':''),upgrade?'覆盖并保留开关状态':'安装并启用',{action:upgrade?'upgrade':'install',manifest});
    }
    if (manifest?.api_version !== 1 || typeof manifest.name !== 'string' || !Array.isArray(manifest.views)
        || !manifest.views.length || manifest.views.some(v => !v || !Array.isArray(v.extensions))) {
      return message('无法安装。请选择 API 版本 1 的 .rsplugin 视图插件。',true);
    }
    confirm('安装 ' + manifest.name, manifest.id + ' · v' + manifest.version + '\n' + manifest.description +
      '\n\n' + manifest.views.map(v => v.name + ' · ' + v.extensions.join(' / ')).join('\n') +
      '\n\n仅由宿主显示所选仓库的文件信息和预览，无法写入或删除文件。' +
      (state.server?'将安装到当前服务器。':'将安装到当前设备。'), '安装并启用', {action:'install',manifest});
  }
  function serviceOptions(card, plugin) {
    const service = plugin.service, panel = panels.find(p => p.id === plugin.id && p.apiVersion === plugin.api_version);
    const details = el('div',null,'plugin-config');
    details.append(el('small','运行中 ' + service.running.length + ' / 已配置 ' + service.configured.length + ' 个仓库'));
    if (panel && plugin.enabled && repos().length) {
      const pick = repoSelect();
      const status = el('small');
      function update() {
        const repo = repos().find(r => r.id === pick.value);
        if (repo) status.textContent = service.running.includes(repo.backendId) ? '运行中' : repo.paused ? '已暂停' :
          service.configured.includes(repo.backendId) ? '未运行' : '共享关闭';
      }
      pick.addEventListener('change',update);
      update();
      details.append(pick,status,button('配置仓库',async () => {
        dialog.close();
        await configure(pick.value,panel);
      }));
    } else if (!repos().length) details.append(el('small','请先创建或加入仓库。'));
    card.append(details);
  }
  function cardFor(p, available) {
    const card = el('section',null,'plugin-card');
    const head = el('div',null,'plugin-head');
    const icon = el('span',p.service?'服':p.javascript?'JS':'览','plugin-icon');
    const text = el('div',null,'plugin-info');
    text.append(el('h3',p.name),el('small',p.service?'内置服务 · API '+p.api_version:(p.javascript?'JavaScript · v':'视图插件 · v')+p.version));
    head.append(icon,text);
    if (available) head.append(button('安装',() => install(p),'plugin-primary'));
    else {
      const toggle = button(p.enabled?'已启用':'已停用',() => {
        const req = {action:'toggle',plugin:p.id,enabled:!p.enabled};
        if (p.service && p.service.configured.length) {
          confirm((p.enabled?'停用 ':'启用 ')+p.name,p.enabled?'关闭所有仓库的服务监听。保留账号、证书和仓库配置。':
            '按已保存的配置重新启动服务，暂停中的仓库除外。',p.enabled?'全部停用':'恢复服务',req);
        } else load(req);
      },'plugin-switch');
      toggle.setAttribute('role','switch');
      toggle.setAttribute('aria-checked',String(p.enabled));
      toggle.setAttribute('aria-label',p.name+' 全局启用');
      head.append(toggle);
      const update=featured.find(f=>f.id===p.id && f.api_version>p.api_version);
      if(update) head.append(button('更新',()=>install(update)));
    }
    card.append(head);
    const panel = panels.find(panel => panel.id === p.id);
    card.append(el('p',p.description || panel?.description || '按仓库配置的内置服务。'));
    if (p.service) serviceOptions(card,p);
    else {
      const row = el('div',null,'plugin-actions');
      row.append(el('small',p.javascript?(accessLabels[p.access]||'图片目录')+' · 本机进度':p.views.map(v => v.name).join(' · ')));
      if (!available) {
        row.append(button('卸载',() => confirm('卸载 '+p.name,'移除插件和侧栏入口，仓库文件保持不变。','确认卸载',{action:'remove',plugin:p.id},true)));
        if (p.enabled) row.append(button('打开',() => run(p),'plugin-primary'));
      }
      card.append(row);
    }
    body.append(card);
  }
  function render() {
    screen('manager','插件管理');
    if (!data) return;
    const list = installed();
    const options = featured.filter(p => !list.some(item => item.id === p.id));
    for (const [id,key,label,count] of [['pluginInstalled','installed','已安装',list.length],['pluginDiscover','discover','可安装',options.length]]) {
      byId(id).textContent = label+' '+count;
      byId(id).setAttribute('aria-pressed',String(key === tab));
    }
    const available = tab === 'discover';
    const rows = (available?options:list).filter(p => (p.name+' '+p.id).toLowerCase().includes(search.value.trim().toLowerCase()));
    if (!rows.length) {
      body.append(el('p',search.value?'没有匹配的插件。':available?'推荐插件均已安装，可从文件添加其他视图。':'还没有插件，点击「可安装」选择应用。','plugin-empty'));
    }
    for (const plugin of rows) cardFor(plugin,available);
    body.append(el('small',(state.server?'管理当前服务器的插件。':'管理本机插件。')+'支持 .js 脚本与 .rsplugin、.json 视图文件，最大 64 KiB。'));
  }
  function run(app) {
    screen('app',app.name);
    if (!repos().length) {body.append(el('p','请先创建或加入仓库。')); return;}
    if (app.javascript) {
      stopScript = launchScript({cardBlob,app,body,repos,pick:repoSelect(),files,invoke,message});
      return;
    }
    const bar = el('div',null,'plugin-config'), pick = repoSelect(() => draw(0)), views = el('select');
    views.setAttribute('aria-label','视图');
    app.views.forEach((v,i) => {const opt = el('option',v.name); opt.value = String(i); views.append(opt);});
    views.addEventListener('change',() => draw(0));
    bar.append(pick,views);
    function draw(index, detail = false) {
      release();
      const ticket = revision, repo = repos().find(r => r.id === pick.value), view = app.views[Number(views.value)];
      body.append(bar);
      if (!repo || !view) return;
      const items = matchFiles(files(repo.files),view);
      if (!items.length) {body.append(el('p','当前仓库没有符合此视图的文件。','plugin-empty')); return;}
      const single = detail || view.layout === 'reader';
      const step = single?1:24;
      index = Math.max(0, Math.min(index,items.length-1));
      const nav = el('div',null,'plugin-config');
      const prev = button('上一页',() => draw(index-step,detail)), next = button('下一页',() => draw(index+step,detail));
      prev.disabled = index === 0; next.disabled = index+step >= items.length;
      if (detail) nav.append(button('返回列表',() => draw(index-index%24)));
      nav.append(prev,el('small',(index+1)+(single?'':'–'+Math.min(index+step,items.length))+' / '+items.length),next);
      body.append(nav);
      const grid = el('div',null,single?'plugin-reader':view.layout==='gallery'?'plugin-grid':'plugin-list');
      body.append(grid);
      async function preview(f, target, full) {
        const args = {id:repo.backendId,path:f.path};
        try {
          if (full && f.contentPreview === 'text') {
            const text = await invoke('preview_text',args);
            if (revision === ticket) target.append(el('pre',text.content+(text.truncated?'\n… 已截断，仅预览前 32 KiB':'')));
          } else if (f.previewType || f.contentPreview === 'thumbnail') {
            const original = full && f.previewType;
            const bytes = await invoke(original?'preview_file':'card_thumbnail',args);
            if (revision !== ticket) return;
            const img = el('img');
            img.alt = f.name;
            img.src = URL.createObjectURL(new Blob([bytes],{type:original?f.previewType:'image/jpeg'}));
            urls.push(img.src);
            target.append(img);
          } else target.append(el('small',formatBytes(f.size)+' · '+(f.modified||'暂无预览')));
        } catch { if (revision === ticket) target.append(el('small','预览不可用，请先下载原件。')); }
      }
      if (single) {
        const f = items[index];
        grid.append(el('p',f.path));
        void preview(f,grid,true);
      } else {
        const queue = [];
        items.slice(index,index+step).forEach((f,i) => {
          const tile = button('',() => draw(index+i,true));
          tile.title = f.path;
          if (view.layout === 'gallery') {
            const frame = el('div');
            tile.append(frame);
            queue.push(() => preview(f,frame,false));
          }
          tile.append(el('span',view.layout === 'gallery'?f.name:f.path));
          grid.append(tile);
        });
        async function worker() { while (queue.length && revision === ticket) await queue.shift()(); }
        for (let n=0;n<3;n++) void worker();
      }
    }
    draw(0);
  }
  byId('pluginNav').addEventListener('click',() => open());
  byId('pluginSettings').addEventListener('click',() => open());
  byId('pluginBack').addEventListener('click',render);
  byId('pluginClose').addEventListener('click',() => dialog.close());
  dialog.addEventListener('close',() => {release(); if (!busy) serial++;});
  dialog.addEventListener('cancel',e => {if (page !== 'manager') {e.preventDefault(); render();}});
  byId('pluginInstall').addEventListener('click',() => picker.click());
  picker.addEventListener('change',async () => {
    const file = picker.files?.[0];
    picker.value = '';
    if (!file) return;
    if (file.size > 65536) return message('插件文件超过 64 KiB。',true);
    const ticket = revision;
    try {
      const text=(await file.text()).replace(/^\uFEFF/,'');
      if (ticket !== revision) return;
      install(/\.js$/i.test(file.name||'') || text.startsWith('// @rustsync') ? parseScript(text) : JSON.parse(text));
    } catch (err) {message('无法读取插件。请检查 UTF-8 编码和文件格式。'+String(err.message || err),true);}
  });
  byId('pluginInstalled').addEventListener('click',() => {tab='installed';search.value='';render();});
  byId('pluginDiscover').addEventListener('click',() => {tab='discover';search.value='';render();});
  search.addEventListener('input',render);
  return {refresh:() => load(),open};
}
