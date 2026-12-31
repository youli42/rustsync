export {bindComicTaps} from '../ink-reader.mjs';
export {positions,putPosition} from '../../plugin-progress.mjs';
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

// A second mount may supersede a pending read. Keep writes serialized across mounts.
const sending=new Map();
export function queuePosition(key,invoke,args,update,allowed,report,delay=750){
  const state=sending.get(key) || {chain:Promise.resolve()};
  sending.set(key,state);
  state.current?.cancel();
  let cancelled=false,started=false;
  const valid=()=>!cancelled && allowed();
  const task={cancel,flush};
  state.current=task;
  const timer=setTimeout(flush,delay);
  function cleanup(){
    if(state.current===task)sending.delete(key);
  }
  function cancel(){
    cancelled=true;
    clearTimeout(timer);
    if(!started)void state.chain.then(cleanup);
  }
  function flush(){
    if(started||cancelled)return state.chain;
    started=true;
    clearTimeout(timer);
    state.chain=state.chain.then(async()=>{
      if(!valid())return;
      const {version,data}=await invoke('reading_position',args);
      if(!valid())return;
      if(data&&data.time>=update.time){
        if(data.time>update.time)throw Error('本设备已有较新记录，请重新读取');
      }else await invoke('reading_position',{...args,expected:version,update});
      if(valid())report(null);
    }).catch(error=>{if(valid())report(error);}).finally(cleanup);
    return state.chain;
  }
  return task;
}

// Ink opens one image directory or one archive, even when the shelf groups
// several chapters into the same work. A page number is not a window identity.
function inkTarget(page){
  const path=page?.file?.path||page?.path||'';
  return page?.archive||/\.(cbz|cbr|zip|rar)$/i.test(path)?{archive:path}:{directory:parent(path)};
}

export function readingWindowLabel(repo, book, mode='book'){
  const work=(!book?.duplicate&&book?.shared?.id)||book?.key||book?.path||'';
  const selection=mode==='ink'?(book?.inkTarget||inkTarget(book?.pages?.[0])):null;
  const input=JSON.stringify([repo?.backendId||repo?.id||'',work,selection]);
  let hash=2166136261;
  for(let i=0;i<input.length;i++){hash^=input.charCodeAt(i);hash=Math.imul(hash,16777619)>>>0;}
  return `reader-${mode}-${hash.toString(36)}`;
}

function minimalFile(file){
  return Object.fromEntries(['path','name','ext','type','size','availability','contentHash','previewType','contentPreview','modifiedMs']
    .filter(key=>file?.[key]!=null).map(key=>[key,file[key]]));
}
export function minimalReadingContext({repo,book,index=0,page=0,y=0,offset,mode='book'}){
  const pages=(book?.pages||[]).map(item=>({file:minimalFile(item.file||item),archive:!!item.archive,
    arts:mode==='book'&&book.kind==='小说'?(item.arts||[]).map(art=>minimalFile(art)):[]}));
  const result={mode,title:String(book?.title||book?.base||book?.path||'RustSync'),
    repo:{id:repo?.id,backendId:repo?.backendId,name:repo?.name},
    book:{key:book?.key||book?.path,kind:book?.kind,path:book?.path,root:book?.root,
      inkTarget:mode==='ink'?inkTarget(pages[index]||pages[0]):undefined,
      shared:!book?.duplicate&&book?.shared?.id?{id:book.shared.id}:undefined,pages},
    start:{index,page,y:Math.max(0,Number(y)||0),...(offset==null?{}:{offset})},
    storageKey:repo?.backendId&&book?.key?`rustsync.shelf.1.${JSON.stringify(repo.backendId)}.${book.key}`:undefined,
  };
  return JSON.parse(JSON.stringify(result));
}
export async function openReadingWindow(invoke,context){
  if(typeof invoke!=='function'||!context?.repo?.backendId||!context?.book?.pages?.length)return false;
  const label=readingWindowLabel(context.repo,context.book,context.mode);
  // A rejected selection must not be retried in a less restricted reader.
  const opened=await invoke('open_reading_window',{label,title:context.title,context:JSON.stringify(context)});
  return opened!==false;
}
