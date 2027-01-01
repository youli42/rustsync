import {join,safe} from './media.mjs';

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

const readPosition=(invoke,args)=>invoke('reading_position',args);

// Manual sends use the version displayed in the device list. Automatic sends
// read again when the queue drains and skip an already published timestamp.
export async function savePosition(invoke,args,{version,data},update,mode='auto'){
  if(data?.time>update.time)throw Error(mode==='manual'?'已有更新进度，请刷新':'本设备已有较新记录，请重新读取');
  if(mode==='auto'&&data?.time===update.time)return;
  await invoke('reading_position',{...args,expected:version,update});
}

export async function visitPositions({invoke,sourceId,target,book,active,includeLocal=false,storage=localStorage},accept,failed){
  const work=book.shared.id,local=readerDevice(storage);
  const devices=deviceKeys(target,work);
  devices.delete(local);
  const current=()=>active()&&book.shared?.id===work;
  for(const device of includeLocal?[local,...devices]:devices){
    if(!current())return;
    const args={sourceId,id:target.id,work,device};
    try{
      const record=await readPosition(invoke,args);
      if(!current())return;
      accept(args,record,device===local);
    }catch(error){
      if(!current())return;
      failed(error);
    }
  }
}

export async function latestPosition(options,failed){
  let latest;
  await visitPositions(options,(_,record)=>{
    const candidate=remoteMark(options.book,record.data);
    if(candidate&&candidate.time>(latest?.time||0))latest=candidate;
  },failed);
  if(options.active())return latest;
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
      const current=await readPosition(invoke,args);
      if(!valid())return;
      await savePosition(invoke,args,current,update);
      if(valid())report(null);
    }).catch(error=>{if(valid())report(error);}).finally(cleanup);
    return state.chain;
  }
  return task;
}
