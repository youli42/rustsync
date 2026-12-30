// Shelf recognition decides which files belong together. Both reader surfaces
// use the same format routing, including the optional Ink archive adapter.
export function readerFor(page){
  if(page.archive)return 'ink';
  return ['txt','md'].includes(page.file.ext)?'text':'image';
}

import {parent,join,safe} from './media.mjs';

const inkKey='rustsync-js-v2:example.ink-reader';
const scope=(repo,page)=>JSON.stringify([repo,page.archive?page.file.path:parent(page.file.path)]);
export function loadInk(storage){
  try{return JSON.parse(storage.getItem(inkKey))||{};}catch{return {};}
}

// Only the bundled reader shares positions. Keep its spread, RTL and fit preferences.
export function writeInk(storage,repo,page,mark){
  const records=loadInk(storage),key=scope(repo,page);
  const previous=records[key]||{};
  delete records[key];
  records[key]={...previous,name:page.archive?mark.member:page.file.name,readAt:mark.time,revision:page.file.contentHash};
  while(Object.keys(records).length>100||JSON.stringify(records).length>131072)delete records[Object.keys(records)[0]];
  storage.setItem(inkKey,JSON.stringify(records));
}

export function inkPosition(records,repo,book,mark){
  if(book.kind==='小说')return;
  let best;
  for(const p of book.pages){
    const rec=records[scope(repo,p)];
    if(!rec?.name||(!p.archive&&rec.name!==p.file.name))continue;
    if(rec.revision&&rec.revision!==p.file.contentHash)continue;
    const time=rec.readAt||1;
    if(time<=(mark.time||0)||time<=(best?.time||0))continue;
    best={path:p.file.path,time,hash:p.file.contentHash,page:0,y:0,done:false,member:p.archive?rec.name:null};
  }
  return best;
}

export const uuid=/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
export function exportPosition(book,mark,device){
  const p=book.pages.find(p=>p.file.path===mark.path);
  if(!p||!mark.hash||p.file.contentHash!==mark.hash||!mark.time)throw Error('先打开本机当前版本，再发送进度。');
  const chapter=mark.path.slice(book.root?book.root.length+1:0);
  return {...(book.kind==='小说'&&mark.offset!=null?{offset:mark.offset}:{}),work:book.shared.id,device,chapter,hash:mark.hash,page:mark.page||0,scroll:Math.max(0,Math.round(mark.y||0)),member:p.archive?mark.member:null,time:mark.time};
}
export function resolvePosition(book,position){
  if(!position||position.work!==book.shared?.id||!safe(position.chapter)||book.duplicate)return -1;
  return book.pages.findIndex(p=>p.file.path===join(book.root,position.chapter)&&p.file.contentHash===position.hash&&
    (p.archive?safe(position.member):!position.member)&&
    (book.kind==='小说'?position.page*4096<Math.max(1,p.file.size):!position.page));
}

// Store only validated positions. Never expose repository paths or device IDs to a script.
const progressKey=repo=>'rustsync.progress.1.'+JSON.stringify(repo);
export function positions(storage,repo){
  try{
    const entries=JSON.parse(storage.getItem(progressKey(repo))||'[]');
    return Array.isArray(entries)?entries.filter(x=>x&&typeof x.path==='string'):[];
  }catch{return [];}
}
export function putPosition(storage,repo,mark){
  const {path,hash,time,member,offset,page}=mark;
  if(!path||!hash)return;
  const list=positions(storage,repo).filter(p=>p.path!==path);
  list.unshift({path,hash,time,member,offset,page});
  storage.setItem(progressKey(repo),JSON.stringify(list.slice(0,200)));
}
export function pluginProgress({file,items},value){
  const i=value?.index,entry=items[i],source=file||entry;
  if(!Number.isInteger(i)||!entry||!source.contentHash)return;
  const text=file&&/\.(txt|md)$/i.test(file.path);
  const offset=value.offset??0;
  if(text?(i!==0||!Number.isSafeInteger(offset)||offset<0||offset>=Math.max(1,file.size)):offset!==0)return;
  if(file&&!text&&!safe(entry.name))return;
  return {path:source.path,hash:source.contentHash,time:Date.now(),member:file&&!text?entry.name:null,
    page:Math.floor(offset/4096),offset:text?offset:undefined};
}
export function pluginResume({file,items},list){
  const byPath=new Map(items.map((item,i)=>[file?item.name:item.path,i]));
  for(const p of list){
    if(file&&p.path!==file.path)continue;
    const index=file?(p.member?byPath.get(p.member):0):byPath.get(p.path);
    const value={index,offset:p.offset??0};
    const match=pluginProgress({file,items},value);
    if(match&&match.hash===p.hash&&match.member===(p.member||null))return value;
  }
}
export function pluginMark(book,list,mark){
  const files=new Map(book.pages.map(p=>[p.file.path,p]));
  for(const p of list){
    const item=files.get(p.path);
    if(item&&p.hash===item.file.contentHash&&!!item.archive===!!p.member&&p.time>(mark.time||0))
      return {...p,offset:p.offset,member:p.member,y:0,done:false,received:false};
  }
}

// The stored byte points to the first readable line. Geometry is used only locally.
export function textAnchor(body,paragraph,start){
  const node=paragraph.firstChild;
  if(!node||!Number.isSafeInteger(start))return null;
  const bytes=[0],chars=[0],range=document.createRange(),encoder=new TextEncoder();
  for(const ch of node.data){
    bytes.push(bytes.at(-1)+(ch.codePointAt(0)<128?1:encoder.encode(ch).length));
    chars.push(chars.at(-1)+ch.length);
  }
  function rect(i){
    range.setStart(node,chars[i]);range.setEnd(node,chars[i+1]);
    return range.getBoundingClientRect();
  }
  const top=()=>body.getBoundingClientRect().top+body.clientTop;
  return {
    capture(){
      if(rect(0).top>top()+1)return;
      let lo=0,hi=chars.length-2;
      while(lo<hi){
        const mid=(lo+hi)>>1;
        if(rect(mid).bottom<=top()+1)lo=mid+1;else hi=mid;
      }
      return start+bytes[lo];
    },
    restore(offset){
      const i=bytes.indexOf(offset-start);
      if(i<0||i>=chars.length-1)return false;
      body.scrollTop+=rect(i).top-top()-2;
      return true;
    }
  };
}

export function readerDevice(storage){
  let id=storage.getItem('rustsync.reader.device');
  if(!uuid.test(id)){id=crypto.randomUUID();storage.setItem('rustsync.reader.device',id);}
  return id;
}
export function deviceKeys(target,work){
  const prefix='rs-read-'+work+'-',keys=new Set();
  for(const f of target.files){
    if(f.type!=='file'||!f.path.startsWith(prefix)||!f.path.endsWith('.json'))continue;
    const key=f.path.slice(prefix.length,-5);
    if(uuid.test(key))keys.add(key);
  }
  return keys;
}
export function remoteMark(book,data){
  const index=resolvePosition(book,data);
  if(index<0||!data.time||data.time>Date.now()+300000)return;
  return {path:book.pages[index].file.path,hash:data.hash,member:data.member,page:data.page,
    offset:data.offset,y:data.scroll,time:data.time,done:false,received:true};
}

// Serialize writes for a single work, coalesce scrolling and recheck consent after reads.
const sending=new Map();
export function queuePosition(key,invoke,args,update,allowed,report,delay=750){
  let state=sending.get(key);
  if(!state){state={};sending.set(key,state);}
  clearTimeout(state.timer);
  state.timer=setTimeout(async()=>{
    state.chain=(state.chain||Promise.resolve()).then(async()=>{
      if(!allowed())return;
      const {version,data}=await invoke('reading_position',args);
      if(!allowed())return;
      if(data&&data.time>=update.time){
        if(data.time>update.time)throw Error('本设备已有较新记录，请重新读取');
      }else await invoke('reading_position',{...args,expected:version,update});
      report(null);
    }).catch(report);
    const active=state.chain,timer=state.timer;
    await active;
    if(active===state.chain&&timer===state.timer)sending.delete(key);
  },delay);
}

// Desktop reader windows receive a bounded, work-scoped context. The label is
// stable for one repository/work pair, so reopening a work focuses its window.
export function readingWindowLabel(repo, book){
  const input=`${repo?.backendId||repo?.id||''}\u0000${book?.shared?.id||book?.key||book?.path||''}`;
  let hash=2166136261;
  for(let i=0;i<input.length;i++){hash^=input.charCodeAt(i);hash=Math.imul(hash,16777619)>>>0;}
  return `reader-${hash.toString(36)}`;
}

function minimalFile(file){
  return Object.fromEntries(['path','name','ext','type','size','availability','contentHash','previewType','contentPreview','modifiedMs']
    .filter(key=>file?.[key]!=null).map(key=>[key,file[key]]));
}
export function minimalReadingContext({repo,book,index=0,page=0,y=0,offset,mode='book',plugin}){
  const pages=(book?.pages||[]).map(item=>({file:minimalFile(item.file||item),archive:!!item.archive,
    arts:(item.arts||[]).map(art=>minimalFile(art))}));
  const result={mode,title:String(book?.title||book?.base||book?.path||'RustSync'),
    repo:{id:repo?.id,backendId:repo?.backendId,name:repo?.name},
    book:{key:book?.key||book?.path,kind:book?.kind,path:book?.path,root:book?.root,
      shared:book?.shared?.id?{id:book.shared.id}:undefined,pages},
    start:{index,page,y:Math.max(0,Number(y)||0),...(offset==null?{}:{offset})},
    storageKey:repo?.backendId&&book?.key?`rustsync.shelf.1.${JSON.stringify(repo.backendId)}.${book.key}`:undefined,
    plugin:plugin?{id:plugin.id,name:plugin.name,version:plugin.version,api_version:plugin.api_version,
      access:plugin.access,extensions:plugin.extensions,javascript:plugin.javascript,settings:plugin.settings||{},
      configured:plugin.configured||[]}:undefined};
  return JSON.parse(JSON.stringify(result));
}
export async function openReadingWindow(invoke,context){
  const wall=context?.mode==='wall';
  if(typeof invoke!=='function'||!context?.repo?.backendId||(!wall&&!context?.book?.pages?.length))return false;
  const label=readingWindowLabel(context.repo,context.book);
  try{
    await invoke('open_reading_window',{label:wall?label.replace('reader-','reader-wall-'):label,
      title:context.title,context:JSON.stringify(context)});
    return true;
  } catch(error){console.warn('无法打开独立阅读窗口',error);return false;}
}

// Use the visible reading viewport, including letterboxing, even for a zoomed page.
export function bindComicTaps(stage, action, enabled=()=>true) {
  let down;
  stage.addEventListener('pointerdown', e=>{
    down=e.isPrimary===false ? false : {x:e.clientX,y:e.clientY};
  });
  stage.addEventListener('pointercancel',()=>{down=false;});
  stage.addEventListener('click', e=>{
    if(!enabled() || e.button!==0 || e.target.closest('button,input,select,a,textarea'))return;
    // Capture the old image's click before the plug-in can advance a second time.
    e.stopPropagation();
    const start=down;
    down=undefined;
    if(start===false || (start && Math.hypot(e.clientX-start.x,e.clientY-start.y)>10))return;
    const x=e.clientX-stage.getBoundingClientRect().left-stage.clientLeft;
    const width=stage.clientWidth;
    if(x<0 || x>=width)return;
    action(x<width/3?'left':x>=width*2/3?'right':'menu');
  },true);
}
