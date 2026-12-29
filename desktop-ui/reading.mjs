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
  return {work:book.shared.id,device,chapter,hash:mark.hash,page:mark.page||0,scroll:Math.max(0,Math.round(mark.y||0)),member:p.archive?mark.member:null,time:mark.time};
}
export function resolvePosition(book,position){
  if(!position||position.work!==book.shared?.id||!safe(position.chapter)||book.duplicate)return -1;
  return book.pages.findIndex(p=>p.file.path===join(book.root,position.chapter)&&p.file.contentHash===position.hash&&
    (p.archive?safe(position.member):!position.member)&&
    (book.kind==='小说'?position.page*4096<Math.max(1,p.file.size):!position.page));
}
