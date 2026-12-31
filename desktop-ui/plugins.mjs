import { mountShelf } from './shelf.mjs';
import { cachedInkCover, accessLabels, parseScript, checkScript, launchScript, forgetScript } from './js-plugin.mjs';
import { openReadingWindow, minimalReadingContext } from './reading.mjs';
export function matchFiles(files, view) {
  const types = new Set(view.extensions);
  const natural = new Intl.Collator('zh-CN', {numeric:true});
  return files.filter(f => f.type === 'file' && types.has(f.ext)).sort((a,b) =>
    (view.sort === 'recent' ? (b.modifiedMs||0)-(a.modifiedMs||0) : view.sort === 'size' ? b.size-a.size : 0)
      || natural.compare(a.path,b.path));
}

export function pluginManager({native,createFolder,cardBlob,byId, document, invoke, state, panels, serviceChanged, configure, files, formatBytes, closeDrawers}) {
  const dialog = byId('pluginDialog'), body = byId('pluginBody'), notice = byId('pluginNotice');
  const search = byId('pluginSearch'), picker = byId('pluginFile');
  let data, tab = 'all', busy = false, revision = 0, urls = [], page = 'manager', serial = 0;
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
  let shelf, stopScript, activePicker, redraw, currentFiles, browsing;
  // Rebuilding a repository for a peer status update does not change its content.
  function sameFiles(a,b){
    return a===b || (a?.length===b?.length && a.every((f,i)=>{
      const next=b[i];
      return f.path===next.path && f.type===next.type && f.availability===next.availability &&
        f.contentHash===next.contentHash && f.modifiedMs===next.modifiedMs && f.size===next.size &&
        f.previewType===next.previewType && f.contentPreview===next.contentPreview &&
        sameFiles(f.children,next.children);
    }));
  }
  const drafts = new Map();
  const draftKey = (id,repo) => JSON.stringify([id,repo]);
  const available = app => repos().filter(r=>effective(app,r));
  const openWindow = context => native ? openReadingWindow(invoke, minimalReadingContext(context)) : Promise.resolve(false);
  function trackSelection(){
    currentFiles=repos().find(r=>r.id===activePicker.value)?.files;
    byId('pluginRefresh').textContent='刷新';
  }
  function refreshView() {
    if (!activePicker) return;
    const id = activePicker.value;
    if (page==='library' && !repos().some(r=>r.id===id)) {
      showLibrary();
      return;
    }
    if (!repos().some(r=>r.id===id)) {
      render();
      message('所选仓库已移除或暂不可用。',true);
      return;
    }
    trackSelection();
    message();
    redraw?.();
  }
  function release() {
    shelf?.stop();
    shelf=null;
    stopScript?.();
    stopScript = null;
    revision++;
    for (const url of urls) URL.revokeObjectURL(url);
    urls = [];
    body.replaceChildren();
    body.scrollTop = 0;
  }
  function screen(mode, title) {
    activePicker = redraw = currentFiles = null;
    browsing=false;
    byId('pluginRefresh').hidden = !['app','library'].includes(mode);
    byId('pluginClose').setAttribute('aria-label',mode==='library'?'退出媒体库':'关闭插件管理');
    page = mode;
    release();
    message();
    byId('pluginTitle').textContent = title;
    byId('pluginTabs').hidden = byId('pluginInstall').hidden = mode !== 'manager';
    byId('pluginBack').hidden = mode === 'manager'||mode==='library';
    dialog.dataset.page = mode;
  }
  const repos = () => state.repos.filter(r => !r.pending);
  function repoSelect(onChange, allowed=repos()) {
    const select = el('select');
    select.setAttribute('aria-label','选择仓库');
    for (const repo of allowed) {
      const opt = el('option', repo.name);
      opt.value = repo.id;
      opt.selected = repo.id === state.activeRepoId;
      select.append(opt);
    }
    if (onChange) select.addEventListener('change', onChange);
    return select;
  }
  // Keep the original registry ID for saved permissions and reader preferences.
  // A user-installed fork with the same ID remains an ordinary application.
  const readerId='example.ink-reader';
  function libraryReader(){
    if(!native||!data||Object.hasOwn(data.registry.installed,readerId))return;
    const reader=data.bundled?.find(p=>p.id===readerId);
    if(reader)return {...reader,builtin:true,enabled:data.registry.enabled_builtins.includes(readerId)&&!data.registry.disabled.includes(readerId)};
  }
  function installed() {
    const bundled=(data.bundled||[]).filter(p=>(!native||p.id!==readerId)&&!Object.hasOwn(data.registry.installed,p.id));
    return [...data.services.map(service => ({...service.descriptor,service,enabled:service.enabled})),
      ...bundled.map(p=>({...p,builtin:true,enabled:data.registry.enabled_builtins.includes(p.id) && !data.registry.disabled.includes(p.id)})),
      ...Object.values(data.registry.installed).map(p => ({...p,enabled:p.scope!=='repository' && !data.registry.disabled.includes(p.id)}))];
  }
  const active = () => repos().find(r=>r.id===state.activeRepoId);
  const override = (p,r) => data.registry.overrides?.[r?.backendId]?.[p.id];
  const effective = (p,r) => p.scope==='global' ? p.enabled :
    override(p,r)?.enabled ?? (p.scope!=='repository' && p.enabled);
  function values(p,r) {
    const result=Object.fromEntries(Object.entries(p.settings||{}).map(([k,f])=>[k,f.default]));
    return {...result,...data.registry.defaults?.[p.id],...override(p,r)?.values};
  }
  function options(p,r) {
    const key=draftKey(p.id,r?.backendId);
    if(drafts.has(key)) return drafts.get(key);
    const box=el('details',null,'plugin-options'), fields=[];
    const summary=el('summary',native&&p.id===readerId&&p.builtin?(r?'当前仓库的阅读选项':'默认阅读选项'):'设置');
    box.append(summary);
    function dirty(){
      drafts.set(key,box);
      summary.textContent='设置 · 未保存';
    }
    const own=(r?override(p,r)?.values:data.registry.defaults?.[p.id])||{};
    const inherited=r?values(p):Object.fromEntries(Object.entries(p.settings).map(([k,f])=>[k,f.default]));
    for(const [k,f] of Object.entries(p.settings)){
      const line=el('div',null,'setting-row');
      const path=['file','directory'].includes(f.kind);
      if(path && !r) continue;
      const input=el(path||f.choices?.length?'select':'input');
      const reset=el('input');
      input.setAttribute('aria-label',f.label);
      reset.setAttribute('aria-label',f.label+' 恢复继承');
      reset.type='checkbox';
      reset.className='switch';
      reset.setAttribute('role','switch');
      reset.checked=!Object.hasOwn(own,k);
      input.multiple=f.kind==='multi';
      for(const c of f.choices||[]) {
        const opt=el('option',c); opt.value=c; input.append(opt);
      }
      if(path){
        const initial=own[k]??inherited[k];
        const add=value=>{const opt=el('option',value||'自动选择');opt.value=value;input.append(opt);};
        add('');
        if(initial) add(initial);
        input.addEventListener('focus',()=>{
          const paths=new Set(['',initial]);
          for(const file of files(r.files)){
            const value=f.kind==='file'?file.path:file.path.split('/').slice(0,-1).join('/');
            if(!paths.has(value)){paths.add(value);add(value);}
          }
        },{once:true});
      }
      if(!path && !f.choices?.length) input.type=f.kind==='switch'?'checkbox':f.kind;
      if(input.type==='checkbox'){
        input.className='switch';
        input.setAttribute('role','switch');
      }
      if(['range','number'].includes(f.kind)){input.min=f.min??0;input.max=f.max??100;}
      const write=v=>{
        if(f.kind==='switch') input.checked=v;
        else if(f.kind==='multi') for(const o of input.children) o.selected=v.includes(o.value);
        else input.value=v;
      };
      write(own[k]??inherited[k]);
      input.addEventListener('input',()=>{reset.checked=false;dirty();});
      reset.addEventListener('change',()=>{if(reset.checked) write(inherited[k]);dirty();});
      const inherit=el('label',r?'继承':'默认','plugin-inherit');
      inherit.append(reset);
      line.append(el('span',f.label),input,inherit);
      box.append(line);
      fields.push([k,input,reset,f.kind]);
    }
    if(!fields.length) {box.hidden=true;return box;}
    const save=values=>load({action:'set',plugin:p.id,repo:r?.backendId,values});
    box.append(button(r?'恢复继承':'恢复默认',()=>save({}),'settings-button'),
      button('保存',()=>save(Object.fromEntries(fields.filter(([, ,reset])=>!reset.checked).map(([k,i,,kind])=>
        [k,kind==='multi'?Array.from(i.selectedOptions,o=>o.value):kind==='switch'?i.checked:['number','range'].includes(kind)?i.valueAsNumber:i.value]))),'settings-button'));
    return box;
  }
  const serviceLabels=new Map();
  function serviceLabel(p,r){
    return (effective(p,r)?'已启用':'已停用')+(p.service.running.includes(r.backendId)?' · 运行中':' · 未运行');
  }
  function repositoryPage(){
    const r=active(), list=byId('repoPluginList');
    if(!r || !list || state.settingsScope!=='repo') return;
    serviceLabels.clear();
    list.replaceChildren();
    for(const p of installed().filter(p=>p.scope!=='global')){
      const row=el('div',null,'setting-row'), info=el('span',p.name);
      const select=el('select',null,'field-input');
      select.setAttribute('aria-label',p.name+' 仓库状态');
      for(const [key,label] of [['inherit',p.scope==='repository'?'默认停用':'继承全局'],['true','独立启用'],['false','独立停用']]){
        const o=el('option',label);o.value=key;select.append(o);
      }
      select.value=String(override(p,r)?.enabled??'inherit');
      select.addEventListener('change',()=>load({action:'set',plugin:p.id,repo:r.backendId,
        enabled:select.value==='inherit'?null:select.value==='true'}));
      const label=el('small',p.service?serviceLabel(p,r):(effective(p,r)?'已启用':'已停用')+' · '+p.description);
      if(p.service) serviceLabels.set(p.id,{label,p,r});
      info.append(label);
      row.append(info,select);
      if(Object.keys(p.settings||{}).length) row.append(options(p,r));
      list.append(row);
    }
  }
  function shortcuts() {
    if(!data) return;
    repositoryPage();
    const list = installed(), enabled = list.filter(p => effective(p,active()));
    byId('pluginSummary').textContent = '共 ' + list.length + ' 个 · 已启用 ' + enabled.length + ' 个';
    const side = byId('pluginShortcuts');
    const apps = list.filter(p => !p.service && effective(p,active()));
    side.hidden = !apps.length;
    side.replaceChildren(...apps.map(p => button(p.name, () => open(p.id), 'plugin-nav')));
  }
  async function load(request = {action:'list'}, launch) {
    if (busy) return;
    const changing = request.action !== 'list', ticket = ++serial;
    if (changing) busy = true;
    const scroll=body.scrollTop;
    body.inert = changing;
    const repoList=byId('repoPluginList');
    if(repoList) repoList.inert=changing;
    try {
      const result = await invoke('plugin_manager',{request});
      if (ticket !== serial) return;
      if (request.action === 'remove' || request.action === 'upgrade') {
        for(const key of drafts.keys()) if(JSON.parse(key)[0]===request.plugin) drafts.delete(key);
        if(request.action==='remove') forgetScript(request.plugin);
      }
      if(request.action==='set' && request.values) drafts.delete(draftKey(request.plugin,request.repo));
      const firstLoad=!data;
      if(result.patch) {Object.assign(data.registry,result.patch);data.warnings=[];}
      else data = result;
      if(changing && data.services.some(s=>s.descriptor.id===request.plugin)) serviceChanged?.();
      if(request.action==='set') byId('repoPluginNotice').textContent=data.warnings.join(' · ')||'已保存';
      shortcuts();
      if (!dialog.open) return;
      if(page==='library'){
        if(request.action==='set'&&request.plugin===readerId){
          const repo=repos().find(r=>r.id===activePicker?.value);
          const panel=body.querySelector('.comic-settings');
          if(repo&&panel){
            panel.replaceWith(comicSettings(libraryReader(),repo));
            body.scrollTop=scroll;
            message('漫画阅读设置已保存');
          }else redraw?.();
        }else if(firstLoad&&libraryReader()&&body.querySelector('.library-shell'))redraw?.();
        return;
      }
      const app = launch && installed().find(p => p.id === launch && effective(p,active()) && !p.service);
      if (app) return run(app);
      if (changing && !['toggle','set'].includes(request.action)) {tab = 'all'; search.value = '';}
      render();
      if(request.action==='set') body.scrollTop=scroll;
      if (data.warnings.length) message(data.warnings.join(' · '), true);
      else if (changing) message({set:'已保存',install:request.manifest?.scope==='repository'?'已安装，请到仓库设置中启用。':'已安装并启用，可从侧栏打开。',upgrade:'已更新，开关状态已保留。',remove:'已卸载插件。',toggle:request.enabled?'已启用插件。':'已停用插件。'}[request.action]);
    } catch (e) {
      if (ticket === serial && dialog.open) message(String(e), true);
      else if(request.action==='set'){repositoryPage();byId('repoPluginNotice').textContent=String(e);}
    } finally {
      if (ticket === serial) { busy = false; body.inert = false; if(repoList) repoList.inert=false; }
    }
  }
  function open(id) {
    closeDrawers();
    if (!dialog.open) dialog.showModal();
    search.value = '';
    tab = 'all';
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
    if(manifest?.id===readerId&&libraryReader())return message('漫画阅读已并入媒体库，请在媒体库中打开漫画设置。',true);
    if ((data.bundled||[]).some(p=>p.id===manifest?.id) && !Object.hasOwn(data.registry.installed,manifest.id)) {
      return message('此插件已内置，请直接使用插件列表中的开关。',true);
    }
    if ([2,3].includes(manifest?.api_version) && typeof manifest.javascript === 'string') {
      const upgrade=manifest.api_version===3 && Object.hasOwn(data.registry.installed,manifest.id);
      return confirm((upgrade?'覆盖更新 ':'安装 ')+manifest.name, manifest.id+' · v'+manifest.version+' · JavaScript\n'+manifest.description+
        '\n\n权限 · '+(accessLabels[manifest.access]||'图片目录预览')+' '+(manifest.extensions||[]).join(', ')+'\n可访问对应文件元数据和本机进度。脚本在 QuickJS 中执行，不提供网络、文件写入或原生命令。'+
        (state.server?'\n将安装到当前服务器，供其他管理端使用。':''),upgrade?'覆盖并保留开关状态':manifest.scope==='repository'?'安装':'安装并启用',{action:upgrade?'upgrade':'install',manifest});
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
    const available=repos().filter(r=>effective(plugin,r));
    if (panel && available.length) {
      const pick = repoSelect(null,available);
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
  function cardFor(p) {
    const card = el('section',null,'plugin-card');
    const head = el('div',null,'plugin-head');
    const kind=p.service?'Server':({comic:'BookOpen',file:'BookText',gallery:'Images',media:'Music'})[p.access]
      || ({gallery:'Images',reader:'BookOpen',list:'Files'})[p.views?.[0]?.layout] || 'Puzzle';
    const icon=el('span',null,'plugin-icon');
    icon.dataset.kind=kind;
    const icons=globalThis.lucide;
    if(icons?.icons?.[kind]) icon.append(icons.createElement(icons.icons[kind]));
    const text = el('div',null,'plugin-info');
    const on=effective(p,active());
    const status=el('small',(on?'已启用':'已停用')+(override(p,active())?.enabled!=null?' · 仓库独立设置':''),'plugin-state');
    status.dataset.on=String(on);
    text.append(el('h3',p.name),status);
    head.append(icon,text);
    const toggle = button('全局',() => {
      const req = {action:data.registry.overrides?'set':'toggle',plugin:p.id,enabled:!p.enabled};
      if (p.service && p.service.configured.length) {
        confirm((p.enabled?'停用 ':'启用 ')+p.name,p.enabled?'关闭继承全局设置的仓库监听。保留账号、证书和仓库配置。':
          '按已保存的配置重新启动服务，暂停中的仓库除外。',p.enabled?'停用全局默认':'恢复服务',req);
      } else {
        toggle.textContent='保存中…';
        toggle.setAttribute('aria-checked',String(req.enabled));
        return load(req).finally(()=>{
          toggle.textContent='全局';
          toggle.setAttribute('aria-checked',String(p.enabled));
        });
      }
    },'plugin-switch');
    toggle.setAttribute('role','switch');
    toggle.setAttribute('aria-checked',String(p.enabled));
    toggle.setAttribute('aria-label',p.name+' 全局启用');
    if(p.scope!=='repository') head.append(toggle);
    const scope=p.scope==='global'?'仅全局':p.scope==='repository'?'仅仓库':'全局与仓库';
    const info=el('details',null,'plugin-meta');
    info.append(el('summary','插件信息'),el('small',[p.service?'内置服务':p.builtin?'内置应用':'本地安装',scope,p.version && 'v'+p.version,'API '+p.api_version,p.id].filter(Boolean).join(' · ')));
    const update=(data.bundled||[]).find(f=>f.id===p.id && f.api_version>p.api_version);
    if(update) head.append(button('更新',()=>install(update)));
    card.append(head);
    const panel = panels.find(panel => panel.id === p.id);
    card.append(el('p',p.description || panel?.description || '按仓库配置的内置服务。'));
    if (p.service) serviceOptions(card,p);
    else {
      const row = el('div',null,'plugin-actions');
      if(p.javascript) info.append(el('p',accessLabels[p.access]||'图片目录'));
      row.append(el('small',p.javascript?({media:'媒体播放',gallery:'媒体预览',comic:'图像阅读',file:'文件阅读',archive:'压缩包'})[p.access]||'图片目录':p.views.map(v => v.name).join(' · ')));
      if (!p.builtin) row.append(button('卸载',() => confirm('卸载 '+p.name,'移除插件和侧栏入口，仓库文件保持不变。','确认卸载',{action:'remove',plugin:p.id},true)));
      if (effective(p,active())) row.append(button('打开',() => run(p),'plugin-primary'));
      card.append(row);
    }
    if(p.scope!=='repository' && Object.keys(p.settings||{}).length) card.append(options(p));
    if(p.scope!=='global' && repos().length){
      const links=el('details'); links.append(el('summary','仓库状态'));
      links.addEventListener('toggle',()=>{
        if(!links.open) return;
        const summary=links.firstChild;
        links.replaceChildren(summary,...repos().map(r=>button(r.name+' · '+(effective(p,r)?'已启用':'已停用'),()=>{
          dialog.close();return configure(r.id);
        },'settings-button')));
      });
      card.append(links);
    }
    card.append(info);
    body.append(card);
  }
  function render() {
    screen('manager','插件管理');
    if (!data) return;
    const list = installed();
    const enabled = list.filter(p => effective(p,active()));
    for (const [id,key,label,count] of [['pluginAll','all','全部',list.length],['pluginEnabled','enabled','已启用',enabled.length],['pluginDisabled','disabled','已停用',list.length-enabled.length]]) {
      byId(id).textContent = label+' '+count;
      byId(id).setAttribute('aria-pressed',String(key === tab));
    }
    const rows = list.filter(p => (tab==='all' || effective(p,active())===(tab==='enabled')) &&
      (p.name+' '+p.id).toLowerCase().includes(search.value.trim().toLowerCase()));
    if (!rows.length) body.append(el('p',search.value?'没有匹配的插件。':tab==='enabled'?'暂无已启用的插件。':'暂无已停用的插件。','plugin-empty'));
    for(const service of [false,true]){
      const group=rows.filter(p=>Boolean(p.service)===service);
      if(!group.length) continue;
      const heading=el('h3',service?'共享服务':'应用','plugin-group');
      heading.append(el('small',active()?.name||'全局默认'));
      body.append(heading);
      for(const plugin of group) cardFor(plugin);
    }
    body.append(el('small',(state.server?'管理当前服务器的插件。':'管理本机插件。')+'内置插件直接开启即可。外部插件支持 .js 脚本与 .rsplugin、.json 视图文件，最大 64 KiB。','plugin-foot'));
  }
  // Direct Web opening uses the bundled gallery's reader and repository switch.
  // A downloaded script with the same ID must never take over double-clicks.
  async function openImage(repo, file) {
    if (!file.previewType || file.size > 64 * 1024 * 1024) return false;
    if (!data) await load();
    const app = data && installed().find(p => p.builtin && p.id === 'local.photo-shelf');
    const view = app?.views.find(v => v.layout === 'reader');
    if (!view?.extensions.includes(file.ext) || !effective(app,repo)) return false;
    const parent = path => path.slice(0,path.lastIndexOf('/')+1);
    const items = matchFiles(files(repo.files).filter(f => f.availability === 'local' &&
      f.previewType && f.size <= 64 * 1024 * 1024 && parent(f.path) === parent(file.path)),view);
    let index = items.findIndex(f => f.path === file.path);
    let imageUrl;
    if (index < 0) return false;
    closeDrawers();
    screen('image',app.name);
    byId('pluginBack').hidden = true;
    if (!dialog.open) dialog.showModal();
    const bar = el('div',null,'plugin-config');
    const stage = el('div',null,'photo-stage');
    const count = el('small');
    const previous = button('上一张',() => show(index-1));
    const next = button('下一张',() => show(index+1));
    const zoom = button('原始大小',() => {
      const actual = stage.dataset.actual !== 'true';
      stage.dataset.actual = String(actual);
      zoom.textContent = actual ? '适应窗口' : '原始大小';
    });
    const save = button('下载原图',() => {
      const link = el('a');
      link.href = imageUrl;
      link.download = items[index].name;
      link.click();
      message('已交给浏览器下载：' + link.download);
    },'plugin-primary');
    bar.append(previous,count,next,zoom,save);
    async function show(position) {
      if (position < 0 || position >= items.length) return;
      release();
      index = position;
      const ticket = revision, item = items[index];
      byId('pluginTitle').textContent = item.name;
      previous.disabled = index === 0;
      next.disabled = index === items.length-1;
      count.textContent = (index+1)+' / '+items.length;
      zoom.disabled = save.disabled = true;
      zoom.textContent = '原始大小';
      stage.dataset.actual = 'false';
      stage.replaceChildren();
      body.append(bar,stage);
      message('正在读取原图…');
      try {
        const blob = await invoke('image_blob',{id:repo.backendId,path:item.path});
        if (ticket !== revision) return;
        const img = el('img');
        img.alt = item.name;
        img.onload = () => {
          if (ticket !== revision) return;
          zoom.disabled = false;
          message(img.naturalWidth+' × '+img.naturalHeight+' · '+formatBytes(blob.size));
        };
        img.onerror = () => {
          if (ticket === revision) message('浏览器无法显示这张图片，可下载原图。',true);
        };
        imageUrl = URL.createObjectURL(blob.slice(0,blob.size,item.previewType));
        urls.push(imageUrl);
        img.src = imageUrl;
        save.disabled = false;
        stage.append(img);
      } catch (error) {
        if (ticket === revision) message('读取原图失败：'+error,true);
      }
    }
    dialog.onkeydown = event => {
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
        event.preventDefault();
        void show(index + (event.key === 'ArrowLeft' ? -1 : 1));
      }
    };
    void show(index);
    return true;
  }
  function run(app) {
    screen('app',app.name);
    const allowed=available(app);
    byId('pluginRefresh').hidden=!allowed.length;
    if (!allowed.length) {body.append(el('p','请先创建或加入仓库。')); return;}
    activePicker=repoSelect(null,allowed);
    const refresh=byId('pluginRefresh');
    refresh.title=app.javascript?'重新读取目录，文件可能需要重新授权':'重新读取仓库文件';
    trackSelection();
    activePicker.addEventListener('change',trackSelection);
    if (app.javascript) {
      redraw=()=>stopScript?.refresh();
      stopScript = launchScript({cardBlob,app:{...app,resolveSettings:r=>values(app,r),
        configured:r=>Object.keys({...data.registry.defaults?.[app.id],...override(app,r)?.values}),
        authorize:r=>invoke('plugin_manager',{request:{action:'resolve',plugin:app.id,repo:r.backendId,version:app.version}})},body,repos:()=>available(app),pick:activePicker,files,invoke,message});
      return;
    }
    const bar = el('div',null,'plugin-config'), pick = activePicker, views = el('select');
    views.setAttribute('aria-label','视图');
    app.views.forEach((v,i) => {const opt = el('option',v.name); opt.value = String(i); views.append(opt);});
    views.addEventListener('change',() => draw(0));
    pick.addEventListener('change',()=>draw(0));
    views.hidden=app.views.length<2;
    bar.append(pick,views);
    function draw(index, detail = false, anchor) {
      release();
      bar.replaceChildren(pick,views);
      trackSelection();
      const ticket = revision, repo = available(app).find(r => r.id === pick.value), view = app.views[Number(views.value)];
      body.append(bar);
      if (!repo || !view) {message('仓库不可用，请重新打开插件。',true);return;}
      const items = matchFiles(files(repo.files),view);
      browsing=!detail && view.layout!=='reader';
      redraw=()=>draw(0);
      if (!items.length) {body.append(el('p','当前仓库没有符合此视图的文件。','plugin-empty')); return;}
      const single = detail || view.layout === 'reader';
      const step = single?1:24;
      if(anchor) {
        const pos=items.findIndex(f=>f.path===anchor);
        if(pos>=0) index=pos;
      }
      index = Math.max(0, Math.min(index,items.length-1));
      index -= index%step;
      const currentPath=items[index].path;
      redraw=()=>draw(index,detail,currentPath);
      const nav = el('div',null,'plugin-config');
      const prev = button('上一页',() => draw(index-step,detail)), next = button('下一页',() => draw(index+step,detail));
      prev.disabled = index === 0; next.disabled = index+step >= items.length;
      if (detail) nav.append(button('返回列表',() => draw(index-index%24)));
      nav.append(prev,el('small',(index+1)+(single?'':'–'+Math.min(index+step,items.length))+' / '+items.length),next);
      bar.append(nav);
      const grid = el('div',null,single?'plugin-reader':view.layout==='gallery'?'plugin-grid':'plugin-list');
      body.append(grid);
      async function preview(f, target, full) {
        const args = {id:repo.backendId,path:f.path};
        try {
          if (full && f.contentPreview === 'text') {
            const text = await invoke('preview_text',args);
            if (revision === ticket) target.append(el('pre',text.content+(text.truncated?'\n… 已截断，仅预览前 32 KiB':'')));
          } else if (f.previewType || f.contentPreview === 'thumbnail') {
            const large = f.availability==='local' && f.size>64*1024*1024;
            const original = full && f.previewType && !large;
            if(full && large) target.append(el('small','原图超过 64 MiB，仅显示缩略图。'));
            const bytes = await invoke(original?'preview_file':'card_thumbnail',args);
            if (revision !== ticket) return;
            const img = el('img');
            img.alt = f.name;
            img.src = URL.createObjectURL(new Blob([bytes],{type:original?f.previewType:'image/jpeg'}));
            urls.push(img.src);
            target.append(img);
          } else target.append(el('small',f.availability==='local' && f.size>64*1024*1024
            ? '原图超过 64 MiB，暂无缩略图。':f.availability==='cloud'?'请先下载原件。':formatBytes(f.size)+' · 暂无预览'));
        } catch {
          if (revision === ticket) target.append(el('small',f.availability==='local'
            ? '无法生成预览，请检查文件格式或文件是否仍存在。':'预览不可用，请先下载原件。'));
        }
      }
      if (single) {
        const f = items[index];
        grid.append(el('p',f.path,'plugin-path'));
        void preview(f,grid,true);
      } else {
        const queue = [];
        items.slice(index,index+step).forEach((f,i) => {
          const tile = button('',async () => {
            if (state.server && app.builtin && app.id === 'local.photo-shelf' &&
                f.availability === 'local' && await openImage(repo,f)) return;
            draw(index+i,true,f.path);
          });
          tile.title = f.path;
          if (view.layout === 'gallery') {
            const frame = el('div');
            tile.append(frame);
            queue.push(() => preview(f,frame,false));
          }
          tile.append(el('span',f.name));
          if(view.layout!=='gallery'){
            tile.append(el('small',f.path.slice(0,-f.name.length)||'根目录'),
              el('small',[f.modified,formatBytes(f.size)].filter(Boolean).join(' · ')));
          }
          grid.append(tile);
        });
        async function worker() { while (queue.length && revision === ticket) await queue.shift()(); }
        for (let n=0;n<3;n++) void worker();
      }
    }
    draw(0);
  }
  if (native) {
    byId('shelfNav').hidden=false;
    byId('shelfNav').addEventListener('click',()=>showLibrary());
  }
  function comicSettings(reader,repo){
    const panel=el('section',null,'comic-settings');
    panel.append(el('h2','漫画阅读'),el('p','启用后可以在媒体库直接打开本机漫画包。普通 ZIP 和 RAR 仅在识别方式设为「漫画」的目录中显示。'));
    const set=(enabled,id)=>load({action:'set',plugin:reader.id,repo:id,enabled});
    const global=el('input');
    global.type='checkbox';
    global.className='switch';
    global.setAttribute('role','switch');
    global.checked=reader.enabled;
    global.onchange=()=>set(global.checked);
    const label=el('label','默认启用漫画包与双页阅读');
    label.append(global);
    const select=el('select');
    select.setAttribute('aria-label','当前仓库漫画阅读');
    for(const [value,title] of [['inherit','继承默认'],['true','启用'],['false','停用']]){
      const option=el('option',title);option.value=value;select.append(option);
    }
    select.value=String(override(reader,repo)?.enabled??'inherit');
    select.onchange=()=>set(select.value==='inherit'?null:select.value==='true',repo.backendId);
    const local=el('label',repo.name+' · '+(effective(reader,repo)?'已启用':'已停用'));
    local.append(select);
    panel.append(label,options(reader),local,options(reader,repo));
    return panel;
  }
  function showLibrary(initialFolder,repoId){
      closeDrawers();
      if (!dialog.open) dialog.showModal();
      screen('library','媒体库');
      const pick=activePicker=repoSelect(()=>{trackSelection();redraw();});
      if(repoId)pick.value=repoId;
      trackSelection();
      redraw=()=>{
        release();
        message();
        const repo=repos().find(r=>r.id===pick.value);
        if (!repo) return message('请先创建或加入仓库。');
        const reader=libraryReader();
        const ink=reader&&effective(reader,repo)?reader:null;
        const inkSettings=ink&&values(ink,repo);
        const archiveFormats=inkSettings?.formats||[];
        const configured=()=>Object.keys({...data.registry.defaults?.[readerId],...override(reader,repo)?.values});
        function openArchive(file,subset=[file]) {
          const selected=repoSelect(null,[repo]);
          selected.disabled=true;
          const stop=launchScript({cardBlob,singleWork:true,app:{...ink,configured,resolveSettings:r=>values(ink,r),
            authorize:r=>invoke('plugin_manager',{request:{action:'resolve',plugin:ink.id,repo:r.backendId,version:ink.version}})},
            body,repos:()=>[repo],pick:selected,files:()=>subset,invoke,message});
          return ()=>{stop();message();};
        }
        shelf=mountShelf({createFolder,body,pick,repo,files:files(repo.files),invoke,cardBlob,el,button,archiveFormats,
          addRepo:()=>{dialog.close();window.openAddRepoModal();},
          menu:byId('libraryMenu'),openArchive,openWindow:state.android?null:openWindow,
          comicSettings:reader?()=>comicSettings(reader,repo):null,
          cachedCover:cachedInkCover,
          inkPlugin:ink&&{...ink,settings:inkSettings,configured:configured()},initialFolder,remount:redraw,
          bridgeInk:!!ink&&inkSettings.remember!==false,
          inkFolders:!!ink&&inkSettings.formats?.includes('图片目录'),
          otherRepos:()=>repos().filter(r=>r.backendId!==repo.backendId&&!r.paused).map(r=>({id:r.backendId,name:r.name,files:files(r.files)})),
          locate:f=>{dialog.close();if(state.android)window.showEntryProperties(f.id);else window.revealEntry(f.id);}});
        initialFolder=undefined;
      };
      redraw();
  }
  byId('pluginSettings').addEventListener('click',() => open());
  byId('pluginRefresh').addEventListener('click',refreshView);
  byId('pluginBack').addEventListener('click',render);
  byId('pluginClose').addEventListener('click',() => dialog.close());
  dialog.addEventListener('close',() => {dialog.onkeydown=null;activePicker=redraw=currentFiles=null;release(); if (!busy) serial++;});
  dialog.addEventListener('cancel',e => {if (page==='library') {if(shelf?.back()) e.preventDefault();return;} if (page !== 'manager' && page !== 'image') {e.preventDefault(); render();}});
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
  for (const [id,filter] of [['pluginAll','all'],['pluginEnabled','enabled'],['pluginDisabled','disabled']]) {
    byId(id).addEventListener('click',() => {tab=filter;search.value='';render();});
  }

  search.addEventListener('input',render);
  function serviceStatus(plugin,repo,status) {
    const service=data?.services.find(s=>s.descriptor.id===plugin);
    if(!service) return;
    for(const [key,on] of [['running',status.running],['configured',status.enabled]]){
      service[key]=service[key].filter(id=>id!==repo);
      if(on) service[key].push(repo);
    }
    const row=serviceLabels.get(plugin);
    if(row?.r.backendId===repo) row.label.textContent=serviceLabel(row.p,row.r);
  }
  function repositoriesChanged(){
    if(!data && page!=='library') return;
    if(!dialog.open) return;
    if(!activePicker) return;
    const selected=repos().find(r=>r.id===activePicker.value);
    if(!selected && page==='library' && !repos().length && !activePicker.value) return;
    if(!selected) return refreshView();
    if(sameFiles(currentFiles,selected.files)) return;
    if(browsing){
      const scroll=body.scrollTop;
      refreshView();
      body.scrollTop=scroll;
    } else byId('pluginRefresh').textContent='刷新列表';
  }
  return {showLibrary,repositoriesChanged,refresh:() => load(),links:shortcuts,open,openImage,serviceStatus};
}
