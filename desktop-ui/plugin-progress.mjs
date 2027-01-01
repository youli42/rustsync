import {safe} from './plugin-paths.mjs';

// Store only validated positions. Never expose repository paths or device IDs to a script.
export const progressKey=repo=>'rustsync.progress.1.'+JSON.stringify(repo);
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
