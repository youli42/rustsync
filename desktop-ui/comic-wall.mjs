import {parent,rule} from './media.mjs';
import { shelfBooks } from './shelf.mjs';
import { minimalReadingContext, openReadingWindow, inkPosition, loadInk } from './reading.mjs';
import { cachedInkCover } from './js-plugin.mjs';

export function comicBooks(files,formats,rules){
  const books=shelfBooks(files,formats,rules).filter(b=>b.kind!=='小说' &&
    (b.pages[0].archive || formats.includes('图片目录')));
  for(const file of files){
    if(rule(parent(file.path),rules)!=='排除' && file.availability==='local' && ['zip','rar'].includes(file.ext) && formats.includes(file.ext)){
      books.push({kind:'漫画',key:JSON.stringify(['漫画',file.path]),title:file.name,path:file.path,pages:[{file,archive:true}]});
    }
  }
  for(const b of books){
    if(!b.pages[0].archive)continue;
    const path=b.path.slice(0,b.path.lastIndexOf('.'));
    b.cover=books.find(other=>other.path===path)?.cover;
  }
  return books;
}

export function mountComicWall({context,root,invoke,el,button,message}){
  const {repo,plugin}=context;
  const prefix='rustsync.shelf.1.'+JSON.stringify(repo.backendId)+'.';
  function get(key){
    try{return JSON.parse(localStorage.getItem(prefix+key))||{};}catch{return {};}
  }
  const books=comicBooks(context.book.pages.map(p=>p.file),plugin.settings.formats,get('library').rules||{});
  root.className='comic-wall';
  const heading=el('h1','墨页'), search=el('input'), bar=el('nav'), grid=el('section');
  search.type='search'; search.placeholder='搜索作品或路径';
  search.setAttribute('aria-label',search.placeholder);
  const top=el('header');
  top.append(heading,el('span',repo.name),search);
  const count=el('small');
  let filter='全部',revision=0;
  const urls=[];
  for(const name of ['全部','继续阅读','收藏','漫画包','图片目录']){
    bar.append(button(name,()=>{filter=name;render();}));
  }
  bar.append(count);
  root.prepend(top,bar); root.append(grid);
  function cleanup(){
    ++revision;
    for(const url of urls.splice(0))URL.revokeObjectURL(url);
  }
  function render(){
    cleanup();
    const ticket=revision;
    const records=plugin.settings.remember!==false?loadInk(localStorage):{};
    for(const tab of bar.querySelectorAll('button'))tab.setAttribute('aria-pressed',String(tab.textContent===filter));
    grid.replaceChildren();
    const queue=[];
    const rows=books.map(book=>{
      const mark=get(book.key);
      Object.assign(mark,inkPosition(records,repo.backendId,book,mark));
      return {book,mark,archive:book.pages[0].archive};
    }).filter(({book,mark,archive})=>
      book.path.toLowerCase().includes(search.value.trim().toLowerCase()) &&
      ({'全部':true,'继续阅读':mark.path&&!mark.done,'收藏':mark.star,'漫画包':archive,'图片目录':!archive})[filter]);
    rows.sort((a,b)=>(b.mark.time||0)-(a.mark.time||0));
    count.textContent=rows.length+' 部';
    if(!rows.length)grid.append(el('p','暂无匹配作品'));
    for(const {book,mark,archive} of rows){
      const file=book.pages[0].file;
      const index=Math.max(0,book.pages.findIndex(p=>p.file.path===mark.path));
      const card=el('article');
      const open=button('',async()=>{
        const ctx=minimalReadingContext({repo,book,index,y:mark.hash===book.pages[index].file.contentHash?mark.y:0,
          ...(archive?{mode:'ink',plugin}:{})});
        if(!await openReadingWindow(invoke,ctx))message('打开失败，请从主窗口重新打开漫画墙。',true);
      });
      open.title=book.path;
      const art=el('div',archive?file.ext.toUpperCase():'图');
      const status=mark.done?'已读完':mark.path?'继续 · '+(mark.member||String(index+1)+' / '+book.pages.length):'开始阅读';
      const badge=el('small',archive?file.ext.toUpperCase():book.pages.length+' 张');
      const star=button(mark.star?'★':'☆',()=>{
        try{localStorage.setItem(prefix+book.key,JSON.stringify({...get(book.key),star:!mark.star}));render();}
        catch{message('收藏保存失败',true);}
      });
      star.setAttribute('aria-label',(mark.star?'取消收藏 ':'收藏 ')+book.title);
      open.append(art,badge,el('strong',book.title),el('span',status));
      card.append(open,star);grid.append(card);
      queue.push(async()=>{
        const cached=archive&&plugin.settings.remember!==false&&cachedInkCover(repo.backendId,file);
        if(!cached&&!book.cover)return;
        const blob=cached||new Blob([await invoke('card_thumbnail',{id:repo.backendId,path:book.cover.path})]);
        if(ticket!==revision)return;
        const img=el('img');img.alt='';img.src=URL.createObjectURL(blob);urls.push(img.src);
        img.onload=()=>art.replaceChildren(img);
      });
    }
    async function worker(){while(ticket===revision&&queue.length){try{await queue.shift()();}catch{/* retain format tile */}}}
    for(let i=0;i<4;i++)void worker();
  }
  search.oninput=render;
  window.addEventListener('focus',render);
  window.addEventListener('pagehide',cleanup);
  render();
}
