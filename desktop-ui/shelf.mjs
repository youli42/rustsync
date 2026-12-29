import {parent,inside,join,safe,split,words,rule,identify,matchBook} from './media.mjs';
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
    if(rule(folder,rules)==="排除")continue;
    if (archiveFormats.includes(f.ext) && ['cbz','cbr'].includes(f.ext) && f.availability==='local') {
      add('漫画',f.path,[{file:f,archive:true}]);
      continue;
    }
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
  return [...books.values()].sort((a,b)=>order.compare(a.path,b.path));
}

export function mountShelf({body,pick,repo,files,invoke,cardBlob,el,button,archiveFormats,openArchive,initialFolder,remount,locate}) {
  const prefix='rustsync.shelf.1.'+JSON.stringify(repo.backendId)+'.';
  const storage=prefix+'library';
  let settings={};
  try{settings=JSON.parse(localStorage.getItem(storage))||{};}catch{}
  const rules=settings.rules||{};
  const collections=settings.collections||[];
  const index=new Map(files.filter(f=>f.type==='file').map(f=>[f.path,f]));
  const folders=new Set(['']);
  for(const f of files){
    let path=f.type==='folder'?f.path:parent(f.path);
    while(path&&!folders.has(path)){folders.add(path);path=parent(path);}
  }
  const defaults={folder:'',search:'',tags:'',all:false,direct:false,status:'',sort:'名称',show:false};
  let q={...defaults,...settings.query};
  if(initialFolder!=null)q={...defaults,folder:initialFolder};
  if(!folders.has(q.folder))q.folder='';
  function persist(){
    try{localStorage.setItem(storage,JSON.stringify({rules,collections,query:q,filter}));}
    catch{warning.textContent='本机存储失败';}
  }
  function input(value,placeholder){
    const node=el('input');node.value=value||'';node.placeholder=placeholder;node.setAttribute('aria-label',placeholder);return node;
  }
  function choice(items,current,change,label){
    const node=el('select');node.setAttribute('aria-label',label);
    for(const [value,text] of items){const opt=el('option',text);opt.value=value;node.append(opt);}
    node.value=current;node.onchange=()=>change(node.value);return node;
  }
  const pairs=items=>items.map(t=>[t,t]);
  function reset(){start=wallY=0;wall();}
  let drawer='',searchTimer,returnDetail;
  function controls(tabs){
    const main=el('div',null,'media-main');
    const top=el('div',null,'library-nav');
    const tree=el('div',null,'media-tree');
    const go=folder=>{drawer='目录';q.folder=folder;reset();};
    const trail=row(btn('根目录',()=>go('')));
    let path='';
    for(const part of q.folder.split('/').filter(Boolean)){
      const dest=path=join(path,part);trail.append(btn(part,()=>go(dest)));
    }
    const mode=choice([['','继承上级'],...pairs(['自动','漫画','小说','相册','排除'])],Object.hasOwn(rules,q.folder)?rules[q.folder]:'',v=>{
      if(v)Object.defineProperty(rules,q.folder,{value:v,enumerable:true,configurable:true,writable:true});else delete rules[q.folder];
      persist();remount();
    },'当前目录类型');
    tree.append(mode,btn(q.direct?'仅本层':'含子目录',()=>{q.direct=!q.direct;reset();}));
    for(const folder of [...folders].sort(order.compare)){
      if(folder&&parent(folder)===q.folder)tree.append(btn('▸ '+leaf(folder),()=>go(folder)));
    }
    const search=input(q.search,'搜索作品、作者、标签、章节');
    const tags=input(q.tags,'标签，逗号分隔');
    const submit=()=>{q.search=search.value.trim();q.tags=tags.value.trim();reset();};
    search.onkeydown=tags.onkeydown=e=>{if(e.key==='Enter'&&!e.isComposing)submit();};
    const filters=el('div',null,'media-filters');
    const tagsInUse=[...new Set(books.flatMap(b=>[...words(b.meta.tags),...words(marks.get(b).privateTags)]))].sort(order.compare);
    if(tagsInUse.length){
      const tagsMenu=choice([['','添加标签条件'],...pairs(tagsInUse)],'',tag=>{
        if(!tag)return;
        tags.value=[...new Set([...split(tags.value),tag])].join('，');submit();
      },'添加标签条件');
      filters.append(tagsMenu);
    }

    const status=choice([['','阅读状态'],...pairs(['未读','在读','已读'])],q.status,v=>{q.status=v;reset();},'阅读状态');
    const sort=choice(pairs(['名称','最近修改','最近加入']),q.sort,v=>{q.sort=v;reset();},'排序');
    const name=input('','合集名称');
    search.type='search';
    search.oninput=e=>{
      clearTimeout(searchTimer);
      if(e.isComposing)return;
      q.search=search.value;
      searchTimer=setTimeout(()=>{
        const focused=document.activeElement===search;
        const cursor=search.selectionStart;
        reset();
        if(focused){
          const next=body.querySelector('input[type=search]');
          next.focus({preventScroll:true});
          next.setSelectionRange(cursor,cursor);
        }
      },300);
    };
    tags.oninput=()=>{q.tags=tags.value.trim();};
    const saveList=btn('保存合集',()=>{
      if(!name.value.trim()){name.focus();return;}
      q.search=search.value;q.tags=tags.value;
      collections.push({name:name.value.trim(),query:{...q},filter});reset();
    });
    filters.append(row(tags,btn(q.all?'全部标签':'任一标签',()=>{q.all=!q.all;submit();}),status,
      btn(q.show?'隐藏插图':'显示插图',()=>{q.show=!q.show;persist();remount();}),btn('应用筛选',()=>{drawer='';submit();})));
    const chips=row();
    for(const key of ['search','tags','status','direct'])if(q[key])chips.append(btn((key==='direct'?'仅本层':q[key])+' ×',()=>{q[key]=defaults[key];reset();}));
    const sets=el('div',null,'media-sets');
    sets.append(row(name,saveList,el('small','保存当前范围和条件，内容随仓库更新')));
    for(const [i,c] of collections.entries()){
      const remove=btn('×',()=>{collections.splice(i,1);wall();});
      remove.title='移除 '+c.name;
      sets.append(row(btn('◇ '+c.name,()=>{q={...defaults,...c.query};filter=c.filter;persist();remount();}),remove));
    }
    const nav=el('div',null,'library-tabs');
    nav.append(...tabs);
    top.append(pick,nav,search,btn('搜索',submit));
    const tools=el('div',null,'library-tools');
    const panels=el('div');
    for(const [label,panel] of [['目录',tree],['筛选',filters],['合集',sets]]){
      const toggle=btn(label,()=>{drawer=drawer===label?'':label;wall();});
      toggle.setAttribute('aria-expanded',String(drawer===label));
      panel.hidden=drawer!==label;
      tools.append(toggle);panels.append(panel);
    }
    const clearFilters=btn('清空条件',()=>{q={...defaults};filter='全部';persist();remount();});
    clearFilters.hidden=!(chips.childElementCount||q.folder||filter!=='全部'||q.show);
    tools.append(clearFilters,sort);
    main.append(top);
    if(q.folder)main.append(trail);
    if(chips.childElementCount)main.append(chips);
    body.append(main);
    return {main,tools,panels};
  }
  function apply(b){
    const mark=marks.get(b);
    const m=b.meta={...b.shared,...mark.draft};
    b.title=typeof m.title==='string'&&m.title||b.base;
    const imageFor=p=>safe(p)&&index.get(join(b.root,p))?.previewType?index.get(join(b.root,p)):null;
    b.cover=imageFor(m.cover)||b.original;
    for(const p of b.pages)p.art=p.file.path===join(b.root,m.chapterFile)?imageFor(m.illustration)||p.original:p.original;
  }
  function detail(b,edit=false){
    clear();back=wall;
    returnDetail=()=>detail(b);
    const m=b.meta,mark=marks.get(b);
    const panel=el('div',null,'media-detail'),cover=el('div',null,'shelf-cover');
    void image(b.cover,cover);
    const info=el('div');
    body.append(row(btn('返回媒体库',wall),btn('定位源文件',()=>locate(b.pages[0].file)),el('small',b.path)),panel);
    panel.append(cover,info);
    info.append(el('h2',b.title),el('p',[b.kind,...words(m.authors),...words(m.aliases)].join(' · ')));
    const stale=mark.draft && (mark.baseVersion!==(b.version||null)||mark.basePath!==b.side);
    if(stale){
      info.append(el('p','仓库资料与本机草稿版本不同，已阻止覆盖。可导出草稿或恢复仓库版本。'),
        btn('备份草稿并恢复仓库版本',()=>{
          save(b,{backup:mark.draft,draft:null});apply(b);detail(b);
        }));
    }
    if(mark.backup){
      const backup=el('details');backup.append(el('summary','查看本机冲突备份'),el('pre',JSON.stringify(mark.backup,null,2)));info.append(backup);
    }
    if(b.error)info.append(el('p',b.error));
    if(b.duplicate)info.append(el('p','重复作品 ID · 按路径分开保存'));
    if(!edit){
      const resume=Math.max(0,b.pages.findIndex(p=>p.file.path===mark.path));
      info.append(el('p',m.summary||'暂无简介'),row(...[...words(m.tags),...words(mark.privateTags)].map(t=>btn('# '+t,()=>{q.tags=t;reset();}))),
        row(btn(mark.path?'继续阅读':'开始阅读',()=>read(b,resume,mark.page||0,mark.y||0)),btn('编辑资料',()=>detail(b,true)),btn(mark.star?'取消收藏':'收藏',()=>{save(b,{star:!mark.star});detail(b);})));
      for(const other of books.filter(o=>o!==b&&o.meta.id&&words(m.relatedIds).includes(o.meta.id)))info.append(btn('关联 · '+other.title,()=>detail(other)));
      panel.classList.add('media-overview');
      const chapters=el('div',null,'media-chapters');
      body.append(chapters);
      chapters.append(el('h3',(b.kind==='小说'?'章节目录':'页面目录')+' · '+b.pages.length,'media-heading'));
      b.pages.forEach((p,i)=>{
        const entry=btn('',()=>read(b,i));
        entry.append(el('small',String(i+1).padStart(2,'0')),el('strong',p.file.path.slice(b.root?b.root.length+1:0)),
          el('span',p.file.path===mark.path?'上次阅读':p.art?'含插图':''));
        chapters.append(entry);
      });
      return;
    }
    back=()=>detail(b);
    const fields={};
    for(const [key,label] of Object.entries({title:'作品名',aliases:'别名',authors:'作者',tags:'共享标签',privateTags:'私密标签 · 仅本机',summary:'简介'})){
      const val=key==='privateTags'?mark.privateTags:key==='title'?b.title:m[key];
      fields[key]=input(Array.isArray(val)?val.join('，'):val,label);
      fields[key].disabled=words(m.lockedFields).includes(key);
      const line=el('label',label);line.append(fields[key]);info.append(line);
    }
    const images=[...index.values()].filter(f=>f.previewType&&inside(f.path,b.root)&&/^(png|jpe?g|gif|webp|bmp|avif|ico)$/.test(f.ext));
    const relative=f=>f.path.slice(b.root?b.root.length+1:0);
    for(const [key,label,items] of [['cover','封面',images],['chapterFile','关联章节',b.pages.map(p=>p.file)],['illustration','插图',images]]){
      const line=el('label',label);
      fields[key]=choice([['','自动'],...pairs([...new Set([...(safe(m[key])?[m[key]]:[]),...items.map(relative)])])],m[key]||'',()=>{},label);
      line.append(fields[key]);info.append(line);
    }
    const related=books.filter(o=>o!==b&&o.meta.id&&!o.duplicate);
    const links=el('div','关联作品');
    const ids=new Set(words(m.relatedIds));
    for(const o of related){
      const check=el('input');check.type='checkbox';check.checked=ids.has(o.meta.id);
      check.onchange=()=>check.checked?ids.add(o.meta.id):ids.delete(o.meta.id);
      const label=el('label',o.title);label.append(check);links.append(label);
    }
    info.append(links);
    const preview=el('div'),notice=el('p');
    if(b.pages[0].archive)info.append(btn('读取本机 ComicInfo.xml',async()=>{
      try{
        const xml=await invoke('comic_info',args(b.pages[0].file));
        if(/<!DOCTYPE|<!ENTITY/i.test(xml))throw Error('不支持外部声明');
        const doc=new DOMParser().parseFromString(xml,'application/xml');
        if(doc.documentElement.nodeName!=='ComicInfo')throw Error('无效的 ComicInfo.xml');
        for(const [key,name] of Object.entries({title:'Title',authors:'Writer',summary:'Summary',tags:'Genre'})){
          const value=doc.querySelector('ComicInfo > '+name)?.textContent;
          if(value&&!fields[key].disabled&&(!fields[key].value||fields[key].value===b.base))fields[key].value=value;
        }
        preview.replaceChildren();notice.textContent='已填入空白字段，请核对后保存。';
      }catch(e){notice.textContent=String(e);}
    }));
    const enabled=el('input');enabled.type='checkbox';
    const label=el('label','允许本次将资料保存到文件夹 · 将同步给仓库成员');label.append(enabled);
    const draft=()=>{
      const data={id:m.id||mark.draft?.id||crypto.randomUUID(),type:b.kind,relatedIds:[...ids]};
      for(const [k,node] of Object.entries(fields))if(k!=='privateTags')data[k]=['aliases','authors','tags'].includes(k)?split(node.value):node.value.trim();
      save(b,{draft:data,baseVersion:mark.draft?mark.baseVersion:b.version||null,basePath:mark.draft?mark.basePath:b.side,privateTags:split(fields.privateTags.value)});
      apply(b);return data;
    };
    info.append(label,row(btn('导出 JSON',()=>{
      const data=draft();
      const out=el('textarea');out.readOnly=true;out.rows=9;out.style.width='100%';
      out.value=JSON.stringify({schemaVersion:1,...data},null,2);
      preview.replaceChildren(el('p','复制便携资料 · '+b.side),out);out.select();
    }),btn('仅存本机',()=>{draft();detail(b);}),btn('预览写入',()=>{
      if(stale){notice.textContent='请先处理版本冲突';return;}
      if(!enabled.checked||b.error){notice.textContent=b.error||'请先允许本次写入';return;}
      const patch=draft();
      const expected=b.version||null;
      const diff=Object.fromEntries(Object.entries(patch).filter(([k,v])=>JSON.stringify(v)!==JSON.stringify(b.shared?.[k])));
      const confirm=btn('确认写入',async()=>{
        confirm.disabled=true;
        try{
          const result=await invoke('media_record',{id:repo.backendId,path:b.side,expected,patch});
          if(!preview.isConnected)return;
          b.shared=result.data;b.version=result.version;save(b,{draft:null});apply(b);
          if(preview.isConnected)detail(b);
        }catch(e){notice.textContent='写入失败，保留双方版本和本机草稿。'+e;}
      });
      preview.replaceChildren(el('strong',b.side),el('pre',JSON.stringify(diff,null,2)),confirm);
    }),btn('取消',()=>detail(b))),notice,preview);
    info.oninput=()=>preview.replaceChildren();
  }

  const books=shelfBooks(files,archiveFormats,rules,q.show);
  identify(books,index);
  let filter=initialFolder==null?settings.filter||'全部':'全部', start=0, wallY=0, generation=0, urls=[], back, stopArchive;
  const marks=new Map();
  let currentBook,select,flip,touch;
  function onKey(event) {
    if((event.ctrlKey||event.metaKey)&&event.key.toLowerCase()==='k'){
      const search=body.querySelector('input[type=search]');
      if(search){event.preventDefault();search.focus();search.select();}
      return;
    }
    if (!flip || event.target.tagName==='SELECT' || event.altKey || event.ctrlKey || event.metaKey) return;
    if (event.key==='ArrowRight' || event.key==='ArrowLeft') {
      event.preventDefault();
      flip(event.key==='ArrowRight');
    }
  }
  const dialog=body.closest('dialog');
  dialog.addEventListener('keydown',onKey);
  body.ontouchstart=e=>{touch=e.touches.length===1?e.touches[0]:null;};
  body.ontouchend=e=>{
    if (!touch || !flip || e.target.tagName==='SELECT') return;
    const dx=e.changedTouches[0].clientX-touch.clientX;
    const dy=e.changedTouches[0].clientY-touch.clientY;
    if (Math.abs(dx)>60 && Math.abs(dx)>Math.abs(dy)*2) flip(dx<0);
    touch=null;
  };
  const warning=el('small');
  for (const book of books) {
    let mark={};
    try { mark=JSON.parse(localStorage.getItem(prefix+book.key))||{}; } catch {}
    if(!mark || typeof mark!=='object'||Array.isArray(mark))mark={};
    marks.set(book,mark);
    if(!mark.seen)save(book,{seen:Date.now()});
    apply(book);
  }
  function save(book,patch) {
    const mark=Object.assign(marks.get(book),patch);
    try { localStorage.setItem(prefix+book.key,JSON.stringify(mark)); }
    catch { warning.textContent='存储不可用，进度仅本次有效'; }
  }
  function clear() {
    clearTimeout(searchTimer);
    flip=touch=null;
    stopArchive?.();
    stopArchive=null;
    generation++;
    urls.forEach(url=>URL.revokeObjectURL(url));
    urls=[];
    body.replaceChildren();
    body.scrollTop=0;
  }
  const row=(...nodes)=>{const r=el('div',null,'plugin-config'); r.append(...nodes);return r;};
  const btn=(label,fn,off=false)=>{const b=button(label,fn);b.disabled=off;return b;};
  const args=f=>({id:repo.backendId,path:f.path});
  async function image(f,target,full=false) {
    const ticket=generation;
    target.textContent='暂无封面';
    if (!f || !f.previewType) {
      if (full) target.textContent='暂无预览，请先下载原件或检查图片大小';
      return;
    }
    try {
      const original=full && f.availability==='local' && !(f.size>64*1024*1024);
      const blob=original ? new Blob([new Uint8Array(await invoke('preview_file',args(f)))],{type:f.previewType}) : await cardBlob(repo,f);
      if (ticket!==generation) return;
      const img=el('img');
      img.alt=f.name;
      img.onerror=()=>{target.textContent=full?'图片不可用，请检查本机原件':'暂无封面';};
      img.src=URL.createObjectURL(blob);
      urls.push(img.src);
      target.replaceChildren(img);
    } catch {target.textContent=full?'无法打开图片，请检查本机原件或大小限制':'暂无封面';}
  }
  function wall() {
    clear();
    currentBook=select=returnDetail=null;
    back=drawer?()=>{drawer='';wall();}:null;
    const ticket=generation;
    persist();

    const hidden=new Set();
    for(const book of books){
      if(book.kind!=='图片'&&book.cover&&(!q.show||!book.pages.some(p=>p.art===book.cover)))hidden.add(book.cover);
      if(!q.show)for(const page of book.pages)if(page.art)hidden.add(page.art);
    }
    for(const book of books.filter(b=>b.kind==='图片')){
      book.allPages ||= book.pages;
      book.pages=book.allPages.filter(p=>!hidden.has(p.file));
      if(hidden.has(book.cover))book.cover=book.pages[0]?.file;
    }
    const list=books.filter(b=>b.pages.length&&matchBook(b,q,marks.get(b))&&(filter==='全部'||b.kind===filter||
      (filter==='收藏'&&marks.get(b).star)||(filter==='最近阅读'&&marks.get(b).time)));
    if(q.sort==='最近加入')list.sort((a,b)=>marks.get(b).seen-marks.get(a).seen);
    else if(q.sort==='最近修改')list.sort((a,b)=>b.modified-a.modified);
    else list.sort((a,b)=>order.compare(a.title,b.title));
    if (filter==='最近阅读') list.sort((a,b)=>marks.get(b).time-marks.get(a).time);
    if (start>=list.length) start=Math.max(0,Math.floor((list.length-1)/18)*18);
    const filters=['全部','漫画','小说','图片','收藏','最近阅读'].map(name=>{
      const b=btn(name,()=>{filter=name;start=wallY=0;wall();});
      b.setAttribute('aria-pressed',String(name===filter));
      return b;
    });
    const {main,tools,panels}=controls(filters);
    const queue=[];
    const resumeBook=b=>{
      wallY=body.scrollTop;
      const m=marks.get(b),i=b.pages.findIndex(p=>p.file.path===m.path);
      const same=i>=0&&m.hash===b.pages[i].file.contentHash;
      read(b,Math.max(0,i),same?m.page||0:0,same?m.y||0:0);
    };
    const home=filter==='全部'&&!start&&!q.folder&&!q.search&&!q.tags&&!q.status&&!q.direct&&!drawer;
    const recent=list.filter(b=>marks.get(b).path&&!marks.get(b).done)
      .sort((a,b)=>marks.get(b).time-marks.get(a).time).slice(0,8);
    if(home&&recent.length){
      const rail=el('div',null,'resume-rail');
      main.append(el('h3','继续阅读','media-heading'),rail);
      for(const b of recent){
        const m=marks.get(b);
        const i=Math.max(0,b.pages.findIndex(p=>p.file.path===m.path));
        const tile=button('',()=>resumeBook(b),'resume-tile');
        const art=el('span'),text=el('span');
        queue.push(()=>image(b.cover,art));
        const progress=el('progress');
        progress.max=b.pages.length;
        progress.value=i+(b.kind==='小说'?Math.min(.98,((m.page||0)+1)*4096/Math.max(4096,b.pages[i].file.size||0)):1);
        progress.setAttribute('aria-label',b.title+' 阅读进度');
        const location=b.kind==='小说'?stem(b.pages[i].file)+' · 第 '+((m.page||0)+1)+' 页':(i+1)+' / '+b.pages.length+' 张';
        text.append(el('strong',b.title),el('small',location),progress);
        tile.append(art,text);rail.append(tile);
      }
    }else if(home&&list.length){
      const b=list.find(o=>o.cover&&o.meta.summary)||list.find(o=>o.kind!=='图片'&&o.cover)||list[0];
      const feature=el('section',null,'media-feature');
      const art=el('div',null,'feature-art'),copy=el('div',null,'feature-copy');
      const open=btn(b.pages[0].archive?'墨页打开':'开始阅读',()=>resumeBook(b));
      open.className='media-play';
      copy.append(el('small','精选作品   /   '+b.kind),el('h2',b.title),
        el('p',b.meta.summary||[...words(b.meta.authors),b.pages.length+(b.kind==='小说'?' 章':' 张')].join(' · ')),
        row(open,btn('查看详情',()=>detail(b))));
      feature.append(art,copy);main.append(feature);
      queue.push(()=>image(b.cover,art));
    }
    const grid=el('div',null,'shelf-grid');
    const jump=n=>{start+=n;wallY=0;wall();};
    const heading=el('div',null,'library-heading');
    const title=el('h3',q.search?'搜索结果':filter==='全部'?'全部作品':filter,'media-heading');
    title.append(el('small',String(list.length)));
    heading.append(title,tools);
    main.append(warning,heading,panels,grid);
    if(list.length>18)main.append(row(btn('上一组',()=>jump(-18),!start),el('small',(start/18+1)+' / '+Math.ceil(list.length/18)),btn('下一组',()=>jump(18),start+18>=list.length)));
    if (!list.length) main.append(el('p','暂无匹配作品，请切换目录或调整筛选条件。','plugin-empty'));
    for (const book of list.slice(start,start+18)) {
      const mark=marks.get(book);
      const open=()=>resumeBook(book);
      const more=()=>{wallY=body.scrollTop;detail(book);};
      const card=el('article'),cover=button('',more,'shelf-cover');
      cover.setAttribute('aria-label',book.title);
      const poster=el('div',null,'poster');
      queue.push(async()=>{
        await image(book.cover,cover);
        if(!cover.querySelector('img'))cover.textContent=book.title;
      });
      const star=btn(mark.star?'★':'☆',()=>{wallY=body.scrollTop;save(book,{star:!mark.star});wall();});
      star.title=mark.star?'取消收藏':'收藏';
      star.className='poster-star';
      star.setAttribute('aria-pressed',String(!!mark.star));
      const play=button('▶',open,'poster-play');
      play.title=book.pages[0].archive?'墨页打开':mark.path?'继续阅读':'开始阅读';
      play.setAttribute('aria-label',play.title+' '+book.title);
      poster.append(cover,star,play);
      const title=button(book.title,more,'poster-title');
      title.title=book.path;
      const caption=book.pages[0].archive?'漫画 · 墨页':book.kind+' · '+book.pages.length+(book.kind==='小说'?' 章':' 张');
      card.append(poster,title,el('small',caption+(mark.done?' · 已读':'')));
      if(book.hit>=0)card.append(btn('直达 '+book.pages[book.hit].file.name,()=>{wallY=body.scrollTop;read(book,book.hit);}));
      if(book.duplicate)card.append(el('small','重复 ID'));
      grid.append(card);
    }
    async function worker(){while(ticket===generation && queue.length) await queue.shift()();}
    for(let i=0;i<3;i++) void worker();
    body.scrollTop=wallY;
  }
  async function read(book,index,page=0,y=0) {
    clear();
    const ticket=generation;
    back=returnDetail||wall;
    const {file,art}=book.pages[index], novel=book.kind==='小说';
    if (novel && file.size!=null && page*4096>=file.size) page=0;
    if (book.pages[index].archive) {
      body.append(btn('返回书架',wall));
      stopArchive=openArchive(file);
      return;
    }
    if (currentBook!==book) {
      currentBook=book;
      select=el('select');
      select.setAttribute('aria-label',novel?'章节':'页码');
      book.pages.forEach(({file:f},i)=>{
        const opt=el('option',f.path.slice(book.path && f.path.startsWith(book.path+'/')?book.path.length+1:0));
        opt.value=i;
        select.append(opt);
      });
    }
    select.value=String(index);
    select.onchange=()=>read(book,Number(select.value));
    const prev=()=>page?read(book,index,page-1):read(book,index-1,
      novel?Math.max(0,Math.ceil((book.pages[index-1]?.file.size||0)/4096)-1):0);
    const next=()=>read(book,index+1);
    const stage=el('div',null,'shelf-stage');
    const bar=row(btn('返回书架',wall),select,btn('上一页',prev,!index&&!page),btn('下一页',next,true));
    if(returnDetail)bar.prepend(btn('返回详情',returnDetail));
    body.append(bar,warning,stage);
    let more=false;
    if (!novel && file.availability!=='local') stage.append(el('small','云端图片 · 仅预览'));
    if (!novel && file.size>64*1024*1024) stage.append(el('small','超过 64 MiB · 仅预览'));
    if (novel) {
      stage.textContent='正在读取…';
      try {
        const result=await invoke('reading_page',{...args(file),page});
        if(ticket!==generation) return;
        more=result.truncated;
        stage.replaceChildren();
        if (art && !page) {
          const thumb=button('',()=>{
            const scroll=body.scrollTop;
            clear();
            back=()=>read(book,index,page,scroll);
            const large=el('div',null,'shelf-stage shelf-large');
            body.append(btn('返回正文',back),large);
            void image(art,large,true);
          },'shelf-art');
          stage.append(thumb);
          void image(art,thumb);
        }
        stage.append(el('small',file.name+' · 第 '+(page+1)+' 页'),el('p',result.content));
      } catch(error) {stage.textContent='无法阅读，请检查本机 UTF-8 原件。'+error;return;}
    } else {
      const zoom=button('',()=>zoom.classList.toggle('expanded'),'shelf-page');
      zoom.title='切换整页 / 适宽';
      stage.append(zoom);
      await image(file,zoom,true);
      if(ticket!==generation) return;
    }
    const forward=more?()=>read(book,index,page+1):next;
    const disabled=!more&&index===book.pages.length-1;
    flip=right=>{
      if (right && !disabled) forward();
      if (!right && (index || page)) prev();
    };
    bar.lastChild.replaceWith(btn('下一页',forward,disabled));
    if(novel) stage.append(row(btn('上一页',prev,!index&&!page),btn('下一页',forward,disabled),btn('返回书架',wall)));
    body.scrollTop=y;
    const record=()=>save(book,{path:file.path,page,
      done:disabled&&body.scrollTop+body.clientHeight>=body.scrollHeight-10,
      y:body.scrollTop,hash:file.contentHash,time:Date.now()});
    record();
    body.onscroll=()=>{if(ticket===generation) record();};
  }
  async function rebuild(){
    const ticket=generation;
    const queue=books.filter(b=>index.has(b.side)||b.fallback);
    async function worker(){
      while(queue.length&&ticket===generation){
        const b=queue.shift();
        try{
          const path=b.fallback||b.side;
          if(index.get(path).availability!=='local')throw Error('请先下载资料');
          const result=await invoke('media_record',{id:repo.backendId,path});
          if(b.fallback){
            if(result.data?.type!==b.kind)continue;
            b.side=path;
          }
          if(ticket!==generation)return;
          b.shared=result.data;b.version=result.version;apply(b);
        }catch(e){b.error=String(e);}
      }
    }
    if(queue.length){
      body.append(el('p','正在读取本机资料…'));
      await Promise.all([worker(),worker()]);
      if(ticket!==generation)return;
    }
    const ids=new Map();
    for(const b of books){
      if(!b.meta.id)continue;
      const prior=ids.get(b.meta.id);
      if(prior)prior.duplicate=b.duplicate=true;
      ids.set(b.meta.id,b);
    }
    for(const b of books){
      if(!b.shared?.id||b.duplicate)continue;
      const key=prefix+'id.'+b.shared.id;
      try {
        const previous=JSON.parse(localStorage.getItem(key)||'null');
        if(previous&&previous.key!==b.key&&!books.some(o=>o.key===previous.key)){
          const old=JSON.parse(localStorage.getItem(prefix+previous.key)||'null');
          if(old&&Object.keys(marks.get(b)).every(k=>k==='seen')){
            const {draft,...personal}=old;
            if(personal.path&&inside(personal.path,previous.root))personal.path=join(b.root,personal.path.slice(previous.root?previous.root.length+1:0));
            save(b,personal);
          }
        }
        localStorage.setItem(key,JSON.stringify({key:b.key,root:b.root}));
      }catch{}
    }
    wall();
  }
  void rebuild();
  return {
    back(){if(!back)return false;back();return true;},
    stop(){
      dialog.removeEventListener('keydown',onKey);
      body.ontouchstart=body.ontouchend=body.onscroll=null;
      clear();
    }
  };
}
