import {parent} from './media.mjs';

export function directoryTree(files,compare){
  const tree=new Map([['',[]]]);
  for(const f of files){
    let path=f.type==='folder'?f.path:parent(f.path);
    while(path&&!tree.has(path)){
      tree.set(path,[]);
      path=parent(path);
    }
  }
  for(const path of tree.keys())if(path)tree.get(parent(path)).push(path);
  for(const children of tree.values())children.sort(compare);
  return tree;
}

export function homeShelves(books,marks){
  const recent=(a,b)=>(marks.get(b).time||0)-(marks.get(a).time||0);
  return [
    ['继续阅读',books.filter(b=>marks.get(b).path&&!marks.get(b).done).sort(recent)],
    ['最近添加',[...books].sort((a,b)=>marks.get(b).seen-marks.get(a).seen||b.modified-a.modified)],
    ['收藏',books.filter(b=>marks.get(b).star).sort(recent)]
  ];
}

// Index membership must not depend on downloads or the current reader settings.
export function archiveBlock(book,reader,formats){
  const first=book.pages[0];
  if(!first?.archive)return '';
  if(first.file.availability!=='local')return '请先下载漫画包';
  if(!reader)return '请先启用墨页漫画阅读器';
  if(!formats.includes(first.file.ext))return '请在漫画阅读设置中启用 '+first.file.ext.toUpperCase();
  return '';
}

// Keep format-specific units separate. Ink reports a member name, not a page count.
export function readingState(book,mark){
  const pages=book.pages;
  const found=pages.findIndex(p=>p.file.path===mark.path);
  const index=Math.max(0,found),{file,archive}=pages[index];
  const valid=found>=0&&!!mark.hash&&mark.hash===file.contentHash;
  const start={index,page:valid?mark.page||0:0,y:valid?mark.y||0:0,offset:valid?mark.offset:undefined};
  const action=valid?'继续阅读':archive?'打开漫画':book.kind==='图片'?'查看图片':'开始阅读';
  if(!valid)return {start,action,label:mark.path?'原位置已变化，将从当前章节或作品开头打开':'未读'};
  const status=mark.done?'已读':'在读';
  if(archive)return {start,action,label:status+' · '+(mark.member||file.name)};
  const novel=book.kind==='小说';
  const total=Math.max(1,Math.ceil((file.size||0)/4096));
  const location=novel
    ?'第 '+(index+1)+' / '+pages.length+' 章 · 第 '+(start.page+1)+' / '+total+' 页 · '+file.name
    :(index+1)+' / '+pages.length+' 张';
  const fraction=novel?(start.page+1)/total:1;
  const value=mark.done?1:Math.min(.99,(index+fraction)/pages.length);
  return {start,action,label:status+' · '+location,value};
}
