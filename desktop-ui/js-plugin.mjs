import {bindComicTaps,positions,putPosition,pluginProgress,pluginResume} from './reading.mjs';
// API 2 and 3. The package never runs in this realm. Its only outputs are UI data
// and a small JSON record scoped to the selected folder and installed ID.
export const accessLabels = {
  comic:'图片目录及漫画包内图片预览',file:'读取所选文件的完整内容',
  archive:'读取所选压缩包内条目及完整内容',media:'使用宿主播放所选媒体',gallery:'浏览选定目录的媒体缩略图'
};
export function parseScript(source) {
  const line = source.split('\n',1)[0].trim().match(/^\/\/\s*@rustsync\s+(.+)$/);
  if (!line) throw Error('JS 文件首行应为 // @rustsync 加插件元数据。');
  const meta = JSON.parse(line[1]);
  if (![2,3].includes(meta?.api_version) || !['id','name','version','description'].every(k => typeof meta[k] === 'string')) {
    throw Error('需要 API 2 或 3 的 JavaScript 插件信息。');
  }
  if (meta.api_version === 3 && (!Object.hasOwn(accessLabels,meta.access) || !Array.isArray(meta.extensions) || !meta.extensions.length)) throw Error('缺少 SDK 3 权限或扩展名');
  return {...meta, javascript:source};
}

export function runWorker(script, context, onFrame, fail) {
  let timer, pending = false, stopped = false;
  const worker = new Worker(new URL('./assets/plugin-worker.js',import.meta.url));
  function dispose() {
    stopped = true;
    clearTimeout(timer);
    worker.terminate();
  }
  function abort(reason) {
    if (stopped) return;
    dispose();
    fail(reason);
  }
  function send(message) {
    if (pending || stopped) return;
    pending = true;
    timer = setTimeout(() => abort('插件未响应，已停止。'),message.start?10000:1400);
    worker.postMessage(message);
  }
  worker.onerror = () => abort('无法启动插件引擎，请检查应用版本。');
  worker.onmessage = ({data}) => {
    if (stopped) return;
    clearTimeout(timer);
    pending = false;
    if (data.error) return abort(data.error);
    if (data.checked) dispose();
    try { onFrame(data.frame); } catch (e) { abort(String(e.message || e)); }
  };
  send({start:true,source:script,check:!context,context,event:{type:'start'}});
  return {dispose, dispatch:event => send({event})};
}

export function checkScript(source) {
  return new Promise((resolve,reject) => runWorker(source,null,resolve,reject));
}

const storageKey = id => 'rustsync-js-v2:' + id;
const coversKey='rustsync.ink.covers.1';
const coverKey=(repoId,file)=>JSON.stringify([repoId,file.path,file.contentHash]);
function inkCovers(){
  const entries=JSON.parse(localStorage.getItem(coversKey)||'[]');
  return Array.isArray(entries)?entries:[];
}
export function cachedInkCover(repoId,file){
  if(!file?.contentHash)return null;
  try {
    const key=coverKey(repoId,file);
    const encoded=inkCovers().find(entry=>entry.key===key)?.jpeg;
    if(encoded)return new Blob([Uint8Array.from(atob(encoded),ch=>ch.charCodeAt(0))],{type:'image/jpeg'});
  } catch {}
  return null;
}
// The shelf itself never opens an archive. Reuse the reader's active grant
// and request only a host-generated JPEG of the first naturally sorted page.
async function cacheInkCover(invoke,repoId,file,opened,isCurrent){
  try {
    const key=coverKey(repoId,file);
    if(!file.contentHash||!opened.entries.length||inkCovers().some(entry=>entry.key===key))return;
    const order=new Intl.Collator('zh-CN',{numeric:true});
    const index=opened.entries.reduce((best,item,i,all)=>order.compare(item.name,all[best].name)<0?i:best,0);
    const bytes=new Uint8Array(await invoke('plugin_read',{token:opened.token,request:{kind:'page',index,thumbnail:true}}));
    if(!isCurrent()||bytes.length>256*1024||bytes[0]!==255||bytes[1]!==216||bytes[2]!==255)return;
    let binary='';
    for(let i=0;i<bytes.length;i+=8192)binary+=String.fromCharCode(...bytes.subarray(i,i+8192));
    const entries=inkCovers().filter(entry=>entry.key!==key);
    entries.unshift({key,jpeg:btoa(binary)});
    while(entries.length>12||JSON.stringify(entries).length>1024*1024)entries.pop();
    localStorage.setItem(coversKey,JSON.stringify(entries));
  } catch {} // Thumbnail failures must not interrupt reading.
}
export function forgetScript(id) {
  try { localStorage.removeItem(storageKey(id)); } catch {}
  if(id==='example.ink-reader')try{localStorage.removeItem(coversKey);}catch{}
}

const allowed = new Set(('display flex flexDirection flexWrap alignItems justifyContent gap gridTemplateColumns '+
  'padding margin width height minWidth maxWidth minHeight maxHeight overflow overflowY borderRadius backgroundColor '+
  'color fontSize fontWeight textAlign lineHeight letterSpacing objectFit cursor whiteSpace wordBreak touchAction').split(' '));
const tags = new Set(['media','div','span','p','strong','button','img','small','h3','range','select']);
export function drawTree(doc, tree, dispatch, queueImage, media) {
  let count = 0;
  function build(n, depth) {
    if (++count>450 || depth>16 || !tags.has(n?.tag)) throw Error('插件界面包含不支持的组件或层级过多。');
    if (n.tag === 'media') {
      if (!media) throw Error('未授权媒体播放');
      return media();
    }
    const node = doc.createElement(n.tag === 'range'?'input':n.tag);
    if (n.text != null) node.textContent = String(n.text);
    if (typeof n.title === 'string') {node.title = n.title; node.setAttribute('aria-label',n.title);}
    if (n.tag === 'button') {node.type='button'; node.disabled=!!n.disabled;}
    if (n.tag === 'img') {
      node.alt = String(n.title || '');
      node.draggable = false;
      queueImage(node,n.file,!!n.thumbnail);
    }
    if (n.tag === 'range') {
      node.type='range';
      node.min=String(Number(n.min)||0);
      node.max=String(Number(n.max)||1);
      node.value=String(Number(n.value)||0);
    }
    if (n.tag === 'select') {
      if (!Array.isArray(n.options) || n.options.length > 250) throw Error('选项数量超限。');
      n.options.forEach((name,i) => {
        const opt=doc.createElement('option');
        opt.value=String(i);
        opt.textContent=String(name);
        node.append(opt);
      });
      node.value=String(n.value);
    }
    for (const [key,value] of Object.entries(n.style || {})) {
      if (allowed.has(key) && typeof value === 'string' && !/url\s*\(/i.test(value) && /^[#%.,() a-zA-Z0-9-]{1,100}$/.test(value)) node.style[key]=value;
    }
    if (typeof n.action === 'string') {
      const change = n.tag === 'range' || n.tag === 'select';
      node.addEventListener(change?'change':'click',event => {
        event.stopPropagation();
        dispatch({type:'action',id:n.action,value:change?Number(node.value):null});
      });
    }
    if (Array.isArray(n.children)) for (const child of n.children) node.append(build(child,depth+1));
    return node;
  }
  return build(tree,0);
}

// The script can ask for bytes only by an index in the current grant.
export async function readChunk(invoke,grant,access,query) {
  if (!grant || !['file','archive'].includes(access)) throw Error('未授权内容读取');
  const {index,offset,length,format}=query;
  const entry=grant.entries[index];
  if (!Number.isInteger(index) || index<0 || !entry || !Number.isSafeInteger(offset) || offset<0 || offset>entry.size ||
      !Number.isInteger(length) || length<1 || length>65536 || !['bytes','text'].includes(format)) throw Error('读取范围无效');
  const request={kind:'bytes',index,offset,length};
  const bytes=new Uint8Array(await invoke('plugin_read',{token:grant.token,request}));
  let used=bytes.length;
  if (format==='text' && offset+used<entry.size) {
    let p=used-1;
    while (p>0 && (bytes[p]&192)===128) p--;
    const lead=bytes[p];
    if ((lead>=240?4:lead>=224?3:lead>=192?2:1)>used-p) used=p;
    if (!used) throw Error('文本块太小，请至少读取 4 字节');
  }
  const data=format==='text'?new TextDecoder('utf-8',{ignoreBOM:offset!==0}).decode(bytes.subarray(0,used)):Array.from(bytes);
  return {type:'data',index,offset,data,next:offset+used,eof:offset+used>=entry.size};
}

export function launchScript({cardBlob,app,body,repos,pick,files,invoke,message,singleWork=false}) {
  const doc = body.ownerDocument;
  // Only the built-in reader receives a work explicitly opened from the shelf.
  // Third-party scripts still require the normal file picker and confirmation.
  const direct=singleWork && app.builtin && app.id==='example.ink-reader' &&
    app.api_version===3 && app.access==='comic' && typeof app.authorize==='function';
  const bar=doc.createElement('div'), folder=doc.createElement('select'), stage=doc.createElement('div');
  bar.className='plugin-config js-tools';
  stage.className='js-stage';
  stage.tabIndex=0;
  stage.setAttribute('aria-label',app.name);
  folder.setAttribute('aria-label','选择目录或文件');
  if(!direct) {bar.append(pick,folder);body.append(bar,stage);}
  let worker, revision=0, urls=[], groups, touch, currentRepo, grant, player;
  const ink=app.builtin && app.id==='example.ink-reader';
  let menuHidden=true, readingPages=false;
  if(ink){
    bindComicTaps(stage,zone=>{
      if(zone==='menu'){
        menuHidden=!menuHidden;
        stage.classList.toggle('immersive',menuHidden);
      }else worker?.dispatch({type:'action',id:zone});
    },()=>readingPages);
    stage.addEventListener('keydown',e=>{
      if(e.key==='Escape' && readingPages){
        menuHidden=false;
        stage.classList.remove('immersive');
      }
    });
  }
  const access=app.api_version===3?app.access:'images';
  const sharing=doc.createElement('input');
  sharing.type='checkbox';
  sharing.checked=!!app.builtin;
  if(!app.builtin&&['images','comic','file'].includes(access)){
    const label=doc.createElement('label');
    label.textContent='与书架共享进度（仅本次）';
    label.append(sharing);body.append(label);
    sharing.onchange=()=>start();
  }
  const closeGrant=g=>invoke('plugin_close',{token:g.token}).catch(()=>{});
  const openButton=doc.createElement('button');
  openButton.textContent=access==='media'?'打开播放':access==='comic'?'打开漫画':'授权读取';
  openButton.addEventListener('click',()=>start(true));
  openButton.hidden=true;
  if(direct) body.append(openButton,stage);
  else bar.append(openButton);
  function clear() {
    revision++;
    for (const u of urls) URL.revokeObjectURL(u);
    urls=[];
    stage.replaceChildren();
  }
  function stop() {
    readingPages=false;
    stage.classList?.remove('immersive');
    worker?.dispose(); worker=null;
    if (player) {player.pause();player.removeAttribute('src');player.load();player=null;}
    if (grant) {void closeGrant(grant);grant=null;}
    clear();
  }
  function error(reason) { stop(); openButton.hidden=!groups[Number(folder.value)]?.[2]; message(String(reason),true); }
  async function start(authorized=false) {
    stop();
    message();
    const repo=currentRepo;
    const group=groups[Number(folder.value)];
    openButton.hidden=true;
    if (!group) {
      stage.textContent='当前仓库没有匹配的本机文件或图片预览。请先下载原件或切换仓库。';
      return;
    }
    const [dir,images,file]=group;
    const requestRevision=revision;
    let settings;
    if(app.authorize){
      try {settings=await app.authorize(repo);}
      catch(e){if(requestRevision===revision) error(e);return;}
      if(requestRevision!==revision) return;
    }
    let items=images;
    if (file) {
      openButton.hidden=direct;
      if (authorized!==true) {
        stage.textContent='请选择要打开的文件，然后点击「'+openButton.textContent+'」。本次权限仅用于 '+file.path;
        return;
      }
      stage.textContent='正在读取…';
      const ticket=revision;
      try {
        const opened=await invoke('plugin_open',{id:repo.backendId,path:file.path,plugin:app.id});
        if (ticket!==revision) {void closeGrant(opened);return;}
        openButton.hidden=true;
        grant=opened;
        items=grant.entries;
      } catch (e) {if (ticket===revision) error(e);return;}
    }
    const key=storageKey(app.id);
    const scope=JSON.stringify([repo.backendId,dir]);
    function loadRecords(){
      try {
        const records=JSON.parse(localStorage.getItem(key)||'{}');
        if(records && typeof records==='object' && !Array.isArray(records))return records;
      } catch {}
      return {};
    }
    const context={configured:app.configured?.(repo),settings:settings??app.resolveSettings?.(repo)??{},access,folder:dir.split('/').pop() || repo.name, saved:loadRecords()[scope]??null,
      files:items.map((f,index)=>({index,name:f.name,size:f.size,modified:f.modifiedMs}))};
    const shareProgress=sharing.checked&&context.settings.remember!==false&&
      (['comic','images'].includes(access)||(access==='file'&&/\.(txt|md)$/i.test(file?.path)));
    if(shareProgress)context.progress=pluginResume({file,items},positions(localStorage,repo.backendId));
    if (JSON.stringify(context).length > 2000000) return error('目录过大，请选择较小的文件夹。');
    if(direct&&file&&shareProgress){
      const opened=grant;
      void cacheInkCover(invoke,repo.backendId,file,opened,()=>grant===opened);
    }
    stage.textContent='正在启动插件…';
    const dispatch=e=>worker?.dispatch(e);
    function makePlayer() {
      if (access!=='media' || !grant?.mime) throw Error('未授权媒体播放');
      if (!player) {
        player=doc.createElement(grant.mime.startsWith('video/')?'video':'audio');
        player.controls=true;
        player.preload='metadata';
        player.style.width='100%';
        player.style.maxHeight='58vh';
        player.onerror=()=>{if (player) message('播放失败，请检查文件格式或重新打开。',true);};
        player.src=globalThis.__TAURI__?.core?.convertFileSrc
          ? globalThis.__TAURI__.core.convertFileSrc(grant.token,'rsmedia')
          : '/plugin-media/'+grant.token;
      }
      return player;
    }
    function paint(frame) {
      clear();
      const ticket=revision;
      const queue=[];
      let originals=0;
      const tree=drawTree(doc,frame.ui,dispatch,(node,index,thumb)=>{
        if (!['images','comic','gallery'].includes(access)||!Number.isInteger(index)||!items[index]||queue.length>=30||(!thumb && ++originals>2)) {
          throw Error('图片编号无效或超过单屏加载上限。');
        }
        queue.push(async () => {
          const item=items[index];
          try {
            const bytes=access==='gallery' && cardBlob ? await cardBlob(repo,item) : grant ? await invoke('plugin_read',{token:grant.token,request:{kind:'page',index,thumbnail:thumb}})
              : await invoke(thumb||access==='gallery'?'card_thumbnail':'preview_file',{id:repo.backendId,path:item.path});
            if (ticket!==revision) return;
            const url=URL.createObjectURL(bytes instanceof Blob ? bytes : new Blob([bytes],{type:thumb||access==='gallery'?'image/jpeg':item.previewType||''}));
            urls.push(url);
            node.src=url;
          } catch (e) {
            if (ticket===revision) {
              node.alt=item.availability==='local'||grant?'无法读取图片，请检查格式或文件大小。':'暂时无法预览，请先下载原件。';
              if (!thumb) message(String(e),true);
            }
          }
        });
      },makePlayer);
      if (frame.read) {
        readChunk(invoke,grant,access,frame.read).then(event=>{
          if(ticket===revision) dispatch(event);
        }).catch(e=>{if(ticket===revision) error(e);});
      }
      if(ink){
        // Ink's third row is either the page spread or the thumbnail grid.
        readingPages=frame.ui.children?.[2]?.children?.[0]?.tag==='img';
        if(readingPages && tree.children?.[2])tree.children[2].className='ink-pages';
        stage.classList?.toggle('immersive',readingPages && menuHidden);
      }
      stage.append(tree);
      stage.scrollTop=0;
      stage.focus({preventScroll:true});
      if(shareProgress&&frame.progress){
        const mark=pluginProgress({file,items},frame.progress);
        if(mark)try{putPosition(localStorage,repo.backendId,mark);}
        catch{message('无法保存共享进度',true);}
      }
      if (frame.save !== undefined) {
        if (JSON.stringify(frame.save).length>8192) throw Error('插件保存记录超过 8 KiB。');
        // Other reader windows may have saved different works since launch.
        const records=loadRecords();
        delete records[scope];
        records[scope]=frame.save;
        if(app.builtin&&app.id==='example.ink-reader'&&frame.save?.name&&context.settings.remember!==false){
          const source=file||items.find(f=>f.name===frame.save.name);
          if(source)records[scope]={...frame.save,readAt:Date.now(),revision:source.contentHash};
        }
        while (Object.keys(records).length>100 || JSON.stringify(records).length>131072) delete records[Object.keys(records)[0]];
        try {localStorage.setItem(key,JSON.stringify(records));} catch {message('本机存储不可用，无法保存进度。',true);}
      }
      async function pump() {while (queue.length && ticket===revision) await queue.shift()();}
      void pump(); void pump(); void pump();
    }
    try {worker=runWorker(app.javascript,context,paint,error);} catch(e) {error(e);}
  }
  function choose(previous) {
    currentRepo=repos().find(r=>String(r.id)===pick.value);
    const settings=currentRepo && app.resolveSettings?.(currentRepo);
    const formats=access==='comic' && Array.isArray(settings?.formats)?settings.formats:null;
    const map=new Map(), singles=[];
    for (const f of currentRepo?files(currentRepo.files):[]) {
      if (f.type!=='file') continue;
      const matches=app.extensions?.includes(f.ext);
      if (matches && access!=='gallery' && access!=='images' && f.availability==='local') {
        if(!formats || formats.includes(f.ext)) singles.push([f.path,null,f]);
        continue;
      }
      if(formats && !formats.includes('图片目录')) continue;
      if (!f.previewType && !(access==='gallery' && ['audio','video'].includes(f.contentPreview))) continue;
      if (access==='gallery' ? !matches : !['comic','images'].includes(access) || !/^(png|jpe?g|gif|webp|bmp|avif|ico)$/.test(f.ext)) continue;
      const dir=f.path.slice(0,Math.max(0,f.path.lastIndexOf('/')));
      if (!map.has(dir)) map.set(dir,[]);
      map.get(dir).push(f);
    }
    const byPath=([a],[b])=>a.localeCompare(b,'zh-CN',{numeric:true});
    groups=[...singles.sort(byPath),...[...map].sort(byPath)];
    if(direct){
      if(groups.length!==1){
        groups=[];
        stop();
        openButton.hidden=true;
        message('请返回书架，选择一个可用的本机漫画包或图片目录。',true);
        return;
      }
      start(true);
      return;
    }
    folder.replaceChildren(...groups.map(([dir,items,file],i)=>{
      const opt=doc.createElement('option');
      opt.value=String(i);
      opt.textContent=file?dir:(dir||'根目录')+' · '+items.length+(access==='gallery'?' 项':' 张');
      return opt;
    }));
    const initial=groups.findIndex(([dir])=>typeof previous==='string'?dir===previous:dir && dir===settings?.directory);
    if(initial>=0) folder.value=String(initial);
    folder.disabled=!groups.length;
    start();
  }
  pick.addEventListener('change',choose);
  folder.addEventListener('change',start);
  stage.addEventListener('keydown',e=>{
    if(!['comic','images'].includes(access)) return;
    if (!['ArrowLeft','ArrowRight','Home','End','PageUp','PageDown'].includes(e.key) || ['INPUT','SELECT','VIDEO','AUDIO'].includes(e.target.tagName)) return;
    e.preventDefault();
    worker?.dispatch({type:'key',key:e.key});
  });
  stage.addEventListener('touchstart',e=>{touch=e.touches.length===1?e.touches[0]:null;},{passive:true});
  stage.addEventListener('touchend',e=>{
    if (!touch || ['INPUT','SELECT','VIDEO','AUDIO'].includes(e.target.tagName)) return;
    const dx=e.changedTouches[0].clientX-touch.clientX,dy=e.changedTouches[0].clientY-touch.clientY;
    if (Math.abs(dx)>55 && Math.abs(dx)>Math.abs(dy)*1.5) worker?.dispatch({type:'swipe',direction:dx<0?'left':'right'});
    touch=null;
  },{passive:true});
  choose();
  stop.refresh=()=>choose(groups[Number(folder.value)]?.[0]);
  return stop;
}
