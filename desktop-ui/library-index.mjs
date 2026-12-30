import {rule,matchBook} from './media.mjs';

const order = new Intl.Collator('zh-CN',{numeric:true});
const dir = path => path.slice(0,Math.max(0,path.lastIndexOf('/')));
const leaf = path => path.split('/').pop();
const stem = file => file.name.slice(0,file.name.lastIndexOf('.'));
const isCover = file => /^(cover|封面)$/i.test(stem(file));
const chapter = /^(?:第\s*[0-9一二三四五六七八九十百千零〇]+\s*[话話章节卷回]|(?:ch(?:apter)?[ _.-]*)?\d+(?:$|[ ._-]))/i;

export function shelfBooks(files,archiveFormats=[],rules={},show=false) {
  const groups = new Map(), books = new Map();
  for (const f of files.filter(f=>f.type==='file').sort((a,b)=>order.compare(a.path,b.path))) {
    const folder=dir(f.path);
    const mode=rule(folder,rules);
    if(mode==='排除')continue;
    const comic=['cbz','cbr'].includes(f.ext)||(mode==='漫画'&&['zip','rar'].includes(f.ext));
    if (comic && archiveFormats.includes(f.ext) && f.availability==='local') {
      add('漫画',f.path,[{file:f,archive:true}]);
      continue;
    }
    if(/^rs-cover-[a-f0-9-]{36}\.jpg$/i.test(f.name))continue;
    const text=['txt','md'].includes(f.ext);
    if (!text && !/^(jpg|jpeg|png|webp|gif|bmp|avif|ico)$/.test(f.ext)) continue;
    if (!groups.has(folder)) groups.set(folder,{texts:[],images:[]});
    groups.get(folder)[text?'texts':'images'].push(f);
  }
  function add(kind,path,pages,cover) {
    const key=JSON.stringify([kind,path]);
    if (!books.has(key)) books.set(key,{key,kind,path,title:leaf(path)||'根目录',pages:[],cover});
    const book=books.get(key);
    for (const page of pages) book.pages.push(page);
    book.cover ||= cover;
  }
  const used=new Set();
  for (const [folder,{texts,images}] of groups) {
    if (!texts.length) continue;
    const covers=images.filter(isCover);
    const cover=folder && covers.length===1 && (texts.length===1 || texts.every(t=>chapter.test(stem(t)))) ? covers[0] : null;
    const unique=new Map();
    for (const item of images) {
      if (!isCover(item)) unique.set(stem(item),unique.has(stem(item))?null:item);
    }
    const titles=new Set();
    for (const item of texts) {
      if (titles.has(stem(item))) unique.delete(stem(item));
      titles.add(stem(item));
    }
    if (cover) used.add(cover);
    for (const file of texts) {
      const title=stem(file);
      const separate=!folder || (rule(folder,rules)!=='小说'&&!chapter.test(title));
      const art=unique.get(title);
      if (art&&!show) used.add(art);
      add('小说',separate?file.path:folder,[{file,art}],separate?art||cover:cover);
    }
  }
  for (const [folder,{images}] of groups) {
    const parent=dir(folder);
    const mode=rule(folder,rules);
    const numbered=parent && chapter.test(leaf(folder)) && !/^(19|20)\d\d$/.test(leaf(folder));
    const comic=mode==='漫画'||(mode==='自动'&&numbered&&!groups.get(folder)?.texts.length);
    const path=comic&&numbered?parent:folder;
    const covers=groups.get(path)?.images.filter(i=>isCover(i)&&!used.has(i))||[];
    const cover=covers.length===1?covers[0]:null;
    const pages=images.filter(i=>!used.has(i) && i!==cover);
    if (pages.length) add(comic?'漫画':'图片',path,pages.map(file=>({file})),cover||pages[0]);
  }
  const represented=new Set(used);
  for (const book of books.values()) {
    represented.add(book.cover);
    for (const page of book.pages) represented.add(page.file);
  }
  for (const [folder,{images}] of groups) {
    const alone=images.filter(i=>isCover(i)&&!represented.has(i));
    if (alone.length) add('图片',folder,alone.map(file=>({file})),alone[0]);
  }
  // Reuse a sibling image folder without opening the archive while browsing.
  for(const book of books.values()){
    if(!book.pages[0].archive)continue;
    const path=book.path.slice(0,book.path.lastIndexOf('.'));
    book.cover=books.get(JSON.stringify(['漫画',path]))?.cover||books.get(JSON.stringify(['图片',path]))?.cover;
  }
  return [...books.values()].sort((a,b)=>order.compare(a.path,b.path));
}

export function queryShelf(books,marks,q,filter){
  const hidden=new Set();
  for(const book of books){
    if(!book.pages[0].archive&&book.kind!=='图片'&&book.cover&&(!q.show||!book.pages.some(p=>p.art===book.cover)))hidden.add(book.cover);
    if(!q.show)for(const page of book.pages)for(const art of page.arts)hidden.add(art);
  }
  for(const book of books.filter(b=>b.kind==='图片')){
    book.allPages ||= book.pages;
    book.pages=book.allPages.filter(p=>!hidden.has(p.file));
    if(hidden.has(book.cover))book.cover=book.pages[0]?.file;
  }
  const list=books.filter(b=>b.pages.length&&matchBook(b,q,marks.get(b))&&(['全部','首页','最近添加'].includes(filter)||b.kind===filter||
    (filter==='继续阅读'&&marks.get(b).path&&!marks.get(b).done)||
    (filter==='收藏'&&marks.get(b).star)||(filter==='最近阅读'&&marks.get(b).time)));
  if(q.sort==='最近加入')list.sort((a,b)=>marks.get(b).seen-marks.get(a).seen||b.modified-a.modified);
  else if(q.sort==='最近修改')list.sort((a,b)=>b.modified-a.modified);
  else list.sort((a,b)=>order.compare(a.title,b.title));
  if(q.sort==='阅读时间')list.sort((a,b)=>(marks.get(b).time||0)-(marks.get(a).time||0));
  return list;
}
