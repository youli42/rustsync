import {readerFor,readerDevice,deviceKeys,remoteMark,queuePosition,positions,putPosition,pluginMark,loadInk,writeInk,inkPosition,exportPosition,uuid} from './reading.mjs';
import {parent,inside,join,safe,split,words,identify} from './media.mjs';
import {directoryTree,homeShelves,readingState,archiveBlock} from './library.mjs';
import {shelfBooks,queryShelf} from './library-index.mjs';
import {libraryShell} from './library-shell.mjs';
import {inlineReader,readerViewport} from './inline-reader.mjs';
import {continuationPanel,prepareWork,refreshIdentities} from './continuation.mjs';
export {shelfBooks};

export async function loadShelfMetadata(books,index,id,invoke,active,apply) {
  for(let start=0;start<books.length&&active();start+=16){
    const batch=books.slice(start,start+16).filter(book=>{
      if(index.get(book.fallback||book.side)?.availability==='local')return true;
      book.error='请先下载资料';
      return false;
    });
    if(!batch.length)continue;
    const paths=batch.map(b=>b.fallback||b.side);
    let results;
    try{results=await invoke('media_records',{id,paths});}
    catch(e){if(active())for(const b of batch)b.error=String(e);continue;}
    if(!active())return;
    batch.forEach((b,i)=>{
      try{
        const result=results[i];
        if(result.error)throw Error(result.error);
        if(b.fallback){
          if(result.data?.type!==b.kind)return;
          b.side=paths[i];
        }else if(result.data?.type && result.data.type!==b.kind){
          throw Error('资料类型与作品不符，已保留原文件');
        }
        b.shared=result.data;b.version=result.version;apply(b);
      }catch(e){b.error=String(e);}
    });
  }
}
const order = new Intl.Collator('zh-CN',{numeric:true});
const leaf = path => path.split('/').pop();

export function mountShelf({menu,canAccess,download,addRepo,comicSettings,cachedCover,createFolder,body,pick,repo,files,invoke,cardBlob,el,button,archiveFormats,openArchive,openWindow,inkPlugin,initialFolder,remount,locate,otherRepos=()=>[],bridgeInk=false,inkFolders=false}) {
  const prefix='rustsync.shelf.1.'+JSON.stringify(repo.backendId)+'.';
  const progressStorage='rustsync.progress.1.'+JSON.stringify(repo.backendId);
  const inkStorage='rustsync-js-v2:example.ink-reader';
  const storage=prefix+'library';
  let settings={};
  try{settings=JSON.parse(localStorage.getItem(storage))||{};}catch{}
  const rules=settings.rules||{};
  const collections=settings.collections||[];
  const index=new Map(files.filter(f=>f.type==='file').map(f=>[f.path,f]));
  const folders=directoryTree(files,order.compare);
  const defaults={folder:'',search:'',tags:'',all:false,direct:false,status:'',sort:'名称',show:false};
  let q={...defaults,...settings.query};
  if(initialFolder!=null)q={...defaults,folder:initialFolder,scope:'目录'};
  if(!q.scope&&q.folder)q.scope='目录';
  if(!q.scope&&!q.search&&!q.status&&!q.direct&&!q.tags&&settings.filter==='全部'&&settings.query?.scope==null){
    settings.filter='首页';
  }
  if(!folders.has(q.folder)&&q.scope!=='合集')q.folder='';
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
  function navigate(next,folder=''){
    drawer='';
    filter=next;
    q={...defaults,show:q.show,folder,scope:next==='目录'?'目录':'',sort:next==='最近添加'?'最近加入':['最近阅读','继续阅读'].includes(next)?'阅读时间':'名称'};
    if(next==='目录')filter='全部';
    reset();
  }
  function controls(){
    const main=shell.render(q,filter);
    const go=folder=>navigate('目录',folder);
    const mode=choice([['','继承上级'],...pairs(['自动','漫画','小说','相册','排除'])],Object.hasOwn(rules,q.folder)?rules[q.folder]:'',v=>{
      if(v)Object.defineProperty(rules,q.folder,{value:v,enumerable:true,configurable:true,writable:true});else delete rules[q.folder];
      persist();remount();
    },'当前目录类型');
    if(q.scope==='目录'){
      const trail=row(btn('根目录',()=>go('')));
      let path='';
      for(const part of q.folder.split('/').filter(Boolean)){
        const dest=path=join(path,part);
        trail.append(el('small','/'),btn(part,()=>go(dest)));
      }
      const manage=el('details',null,'folder-manage');
      const name=input('','新文件夹名称'),error=el('small');
      const create=btn('新建文件夹',async()=>{
        const value=name.value.trim(),base=q.folder;
        if(!safe(value)||value.includes('/')){error.textContent='请输入单个文件夹名称';return;}
        create.disabled=true;
        try{
          await createFolder(repo.backendId,base,value);
          if(!create.isConnected)return;
          q={...defaults,scope:'目录',folder:join(base,value),show:q.show};
          persist();remount();
        }catch(e){error.textContent=String(e);create.disabled=false;}
      },repo.paused||!createFolder);
      manage.append(el('summary','文件夹设置与新建'),row(el('small','此目录的识别方式'),mode),
        row(name,create,error),el('small',repo.paused?'仓库暂停中':'新文件夹随仓库同步'));
      main.append(trail,manage);
    }
    const search=input(q.search,'搜索作品、作者、标签…');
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
    const sort=choice(pairs(['名称','最近修改','最近加入','阅读时间']),q.sort,v=>{q.sort=v;reset();},'排序');
    sort.hidden=filter==='首页'&&!q.search&&!q.tags&&!q.direct&&!q.status;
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
    const saveList=btn('保存为虚拟合集',()=>{
      if(!name.value.trim()){name.focus();return;}
      q.search=search.value;q.tags=tags.value;
      collections.push({name:name.value.trim(),query:{...q},filter:filter==='首页'?'全部':filter});
      drawer='';reset();
    });
    filters.append(row(tags,btn(q.all?'全部标签':'任一标签',()=>{q.all=!q.all;submit();}),status,
      btn(q.show?'隐藏插图':'显示插图',()=>{q.show=!q.show;persist();remount();}),btn('应用筛选',()=>{drawer='';submit();})));
    const count=[q.tags,q.status,q.direct,q.show].filter(Boolean).length;
    const toggle=btn(count?'筛选 · '+count:'筛选',()=>{drawer=drawer?'':'筛选';wall();});
    toggle.setAttribute('aria-expanded',String(!!drawer));
    filters.hidden=!drawer;
    filters.append(row(btn(q.direct?'仅本层':'含子目录',()=>{q.direct=!q.direct;reset();}),
      btn('清空条件',()=>{
        const rebuild=q.show;
        Object.assign(q,{search:'',tags:'',status:'',all:false,show:false,direct:false});
        drawer='';
        if(rebuild){persist();remount();}else reset();
      })),row(name,saveList));
    const tools=el('div',null,'library-tools');
    tools.append(search,sort,toggle);
    return {main,tools,filters};
  }
  function apply(b){
    const mark=marks.get(b);
    const m=b.meta={...b.shared,...mark.draft};
    b.title=typeof m.title==='string'&&m.title||b.base;
    const imageFor=p=>safe(p)&&index.get(join(b.root,p))?.previewType?index.get(join(b.root,p)):null;
    b.cover=m.coverHidden?null:imageFor(m.cover)||b.original;
    for(const p of b.pages){
      const chapter=p.file.path.slice(b.root?b.root.length+1:0);
      const paths=words(m.illustrations?.[chapter]);
      if(!paths.length&&chapter===m.chapterFile)paths.push(m.illustration);
      p.arts=paths.length?paths.map(imageFor).filter(Boolean):[p.original].filter(Boolean);
      p.art=p.arts[0];
    }
  }
  const autoKey=b=>prefix+'auto.'+b.shared?.id;
  function binding(b){
    if(b.duplicate||!uuid.test(b.shared?.id))return;
    try{
      const id=localStorage.getItem(autoKey(b));
      if(!id)return;
      const owner=JSON.parse(localStorage.getItem(prefix+'id.'+b.shared.id)||'null');
      return !owner||owner.key===b.key?id:null;
    }catch{return null;}
  }
  const pending=new Map();
  let stopped=false;
  function publish(b){
    const mark=marks.get(b),id=binding(b);
    if(stopped||!id||!canAccess(id)||mark.received||!mark.time||mark.sent===mark.time)return;
    try{
      const device=readerDevice(localStorage),work=b.shared.id;
      const update=exportPosition(b,mark,device);
      const task=queuePosition(autoKey(b),invoke,{sourceId:repo.backendId,sourcePath:mark.path,id,device,work},update,
        ()=>canAccess(id)&&b.shared.id===work&&binding(b)===id&&mark.time===update.time&&!mark.received,
        error=>{
          if(b.shared.id!==work||binding(b)!==id||mark.time!==update.time)return;
          // The reader can advance before its storage event reaches this page.
          if(!error)try{
            const latest=storedMark(b);
            if(latest?.time===update.time && latest.path===mark.path && latest.hash===mark.hash){
              localStorage.setItem(prefix+b.key,JSON.stringify({...latest,sent:update.time}));
              mark.sent=update.time;
            }
          }catch{}
          if(stopped)return;
          warning.textContent=error?'进度待同步 · '+error:'已写入个人仓库';
        });
      pending.set(b,{task,id});
    }catch(e){warning.textContent='进度未发送 · '+String(e);}
  }
  async function receive(b,initial=false){
    const id=binding(b);
    if(!id)return;
    const target=otherRepos().find(r=>r.id===id);
    if(!target)return;
    const work=b.shared.id,mark=marks.get(b),ticket=generation;
    const keys=deviceKeys(target,work);
    keys.delete(readerDevice(localStorage));
    let latest;
    for(const device of keys){
      if(ticket!==generation||!canAccess(id)||binding(b)!==id)return;
      try{
        const {data}=await invoke('reading_position',{sourceId:repo.backendId,id,work,device});
        const candidate=remoteMark(b,data);
        if(candidate&&candidate.time>(latest?.time||0))latest=candidate;
      }catch{warning.textContent='部分进度暂不可用，请在详情重新读取';}
    }
    if(ticket!==generation||!canAccess(id)||binding(b)!==id||!latest||latest.time<=(mark.time||0))return;
    if(!initial&&!mark.received&&mark.time&&mark.sent!==mark.time){
      publish(b);
      return;
    }
    save(b,latest);
    putPosition(localStorage,repo.backendId,latest);
    return true;
  }
  function devicePanel(book){
    const mark=marks.get(book);
    return continuationPanel({
      book,mark,repo,otherRepos,invoke,el,btn,row,choice,binding,save,read,bridgeInk,addRepo,
      stop(){
        pending.get(book)?.task.cancel();
        pending.delete(book);
        localStorage.removeItem(autoKey(book));
        detail(book);
      },
      async enable(id,active){
        const ticket=generation;
        readerDevice(localStorage);
        const patch=await prepareWork({book,books,mark,repo,invoke});
        if(patch){
          save(book,patch);
          apply(book);
        }
        if(ticket!==generation)return;
        if(!active())throw Error('请重新选择个人仓库');
        localStorage.setItem(prefix+'id.'+book.shared.id,JSON.stringify({key:book.key,root:book.root}));
        localStorage.setItem(autoKey(book),id);
        if(mark.sent)save(book,{sent:null});
        await receive(book,true);
        if(ticket===generation&&binding(book)===id){
          publish(book);
          if(active())detail(book);
        }
      }
    });
  }
  async function tryWindow(selection){
    if(!openWindow)return false;
    try{return await openWindow(selection);}
    catch(error){warning.textContent=String(error);return true;}
  }
  async function launchInk(book,file){
    const subset=book.pages.filter(p=>parent(p.file.path)===parent(file.path)).map(p=>p.file);
    const ticket=generation;
    if(await tryWindow({mode:'ink',repo,book:{...book,pages:subset.map(file=>({file}))},index:0}))return;
    if(ticket!==generation)return;
    beginReader();
    body.append(btn(returnDetail?'返回详情':'返回书架',back));
    stopArchive=openArchive(file,subset);
  }
  async function posterImage(book,target){
    target.dataset.kind=book.kind;
    const archive=book.pages[0];
    const cached=bridgeInk&&archive.archive&&!book.meta.cover&&!book.meta.coverHidden&&cachedCover?.(repo.backendId,archive.file);
    await image(book.cover,target,false,cached);
    if(!target.querySelector('img')){
      const fallback=el('span',null,'cover-type');
      fallback.append(el('small',book.kind),el('strong',book.title));
      target.replaceChildren(fallback);
    }
  }
  function progress(b){
    const state=readingState(b,marks.get(b));
    const box=el('div',null,'reading-progress');
    box.append(el('small',state.label));
    if(state.value!=null){
      const bar=el('progress');
      bar.value=state.value;
      bar.setAttribute('aria-label',b.title+' 阅读进度');
      box.append(bar);
    }
    return box;
  }
  const blocked=b=>archiveBlock(b,inkPlugin,archiveFormats);
  const actionLabel=b=>blocked(b)?'查看详情':readingState(b,marks.get(b)).action;
  function resumeBook(b){
    const {index,page,y,offset}=readingState(b,marks.get(b)).start;
    returnDetail=()=>detail(b);
    return read(b,index,page,y,offset);
  }
  function iconAction(name,label,action,pressed){
    const icon=globalThis.lucide?.icons?.[name];
    const node=btn(label,action);
    if(icon){
      node.replaceChildren(globalThis.lucide.createElement(icon));
      node.classList.add('library-icon');
      node.title=label;
      node.setAttribute('aria-label',label);
    }
    if(pressed!=null)node.setAttribute('aria-pressed',String(pressed));
    return node;
  }
  function detail(b,edit=false){
    clear();back=wall;
    returnDetail=()=>detail(b);
    const m=b.meta,mark=marks.get(b);
    const panel=el('div',null,'media-detail'),cover=el('div',null,'shelf-cover');
    void posterImage(b,cover);
    const info=el('div');
    const source=iconAction('FolderOpen','定位源文件',()=>locate(b.pages[0].file));
    source.title='定位源文件 · '+(b.path||'根目录');
    body.append(row(iconAction('ArrowLeft','返回媒体库',wall),source,btn(b.root||'根目录',()=>navigate('目录',b.root))),panel);
    panel.append(cover,info);
    info.append(el('h2',b.title),el('p',[b.kind,...words(m.authors),...words(m.aliases)].join(' · ')));
    const stale=mark.draft && (mark.baseVersion!==(b.version||null)||mark.basePath!==b.side);
    if(stale){
      info.append(el('p','资料已更新，本机草稿已保留。'),
        btn('备份草稿并恢复仓库版本',()=>{
          save(b,{backup:mark.draft,draft:null});apply(b);detail(b);
        }));
    }
    if(mark.backup){
      const backup=el('details');backup.append(el('summary','查看本机冲突备份'),el('pre',JSON.stringify(mark.backup,null,2)));info.append(backup);
    }
    if(b.error)info.append(el('p',b.error));
    if(!edit){
      const {start:{index:resume},action}=readingState(b,mark);
      if(m.summary)info.append(el('p',m.summary));
      const tags=[...words(m.tags),...words(mark.privateTags)];
      if(tags.length)info.append(row(...tags.map(t=>btn('# '+t,()=>{q={...defaults,show:q.show,tags:t};filter='全部';reset();}))));
      const reason=blocked(b);
      const primary=reason?el('small',reason):button(action,()=>resumeBook(b),'plugin-primary media-play');
      if(reason && b.pages[0].file.availability==='cloud' && download){
        const downloadButton=btn('下载到本机',async()=>{
          downloadButton.disabled=true;
          primary.textContent='正在下载…';
          try{
            const ready=await download(b.pages[0].file);
            if(!downloadButton.isConnected)return;
            if(ready)return remount();
            primary.textContent='已加入下载队列，完成后请刷新列表';
          }catch(error){primary.textContent=String(error);downloadButton.disabled=false;}
        },repo.paused);
        info.append(downloadButton);
      }else if(reason&&comicSettings&&b.pages[0].file.availability==='local'){
        info.append(btn('漫画阅读设置',openSettings));
      }
      info.append(progress(b),row(primary,iconAction('Pencil','编辑资料',()=>detail(b,true)),iconAction('Star',mark.star?'取消收藏':'收藏',()=>{save(b,{star:!mark.star});detail(b);},!!mark.star)));
      const nearby=books.filter(o=>o!==b&&o.pages.length&&o.root===b.root&&o.kind!==b.kind);
      if(nearby.length){
        const directory=row(el('small','同目录 · '+nearby.length));
        directory.classList.add('same-folder');
        for(const other of nearby.slice(0,4))directory.append(btn(other.kind+' · '+other.title,()=>detail(other)));
        info.append(directory);
      }
      for(const other of books.filter(o=>o!==b&&o.pages.length&&o.meta.id&&words(m.relatedIds).includes(o.meta.id)))info.append(btn('关联 · '+other.title,()=>detail(other)));
      if(inkFolders&&b.kind!=='小说'&&!b.pages[0].archive)info.append(btn('漫画模式',()=>launchInk(b,b.pages[resume].file)));
      info.append(devicePanel(b));
      panel.classList.add('media-overview');
      const chapters=el('div',null,'media-chapters');
      body.append(chapters);
      chapters.append(el('h3',b.pages[0].archive?'漫画文件':(b.kind==='小说'?'章节目录':'页面目录')+' · '+b.pages.length,'media-heading'));
      b.pages.forEach((p,i)=>{
        const entry=btn('',()=>read(b,i),!!reason);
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
    const imageOptions=images.map(relative);
    let upload=null;
    const coverLine=el('label','封面');
    const coverPick=choice([['','自动选择'],[':none','不显示封面'],...pairs([...new Set([...(safe(m.cover)?[m.cover]:[]),...imageOptions])])],
      m.coverHidden?':none':m.cover||'',v=>{
        upload=null;coverHint.textContent='';
        void image(v===':none'?null:v?index.get(join(b.root,v)):b.original,cover);
      },'封面');
    coverLine.append(coverPick);info.append(coverLine);
    const picker=el('input');picker.type='file';picker.accept='image/jpeg,image/png,image/webp';picker.hidden=true;
    const coverHint=el('small','导入会生成独立 JPEG，确认写入后同步，不替换原图。');
    picker.onchange=()=>{
      const file=picker.files[0];if(!file)return;
      if(file.size>4194304||!['image/jpeg','image/png','image/webp'].includes(file.type)){
        coverHint.textContent='请选择 4 MiB 以内的 JPG、PNG 或 WebP。';return;
      }
      const name='rs-cover-'+crypto.randomUUID()+'.jpg';
      upload={file,name};
      coverPick.value='';
      const img=el('img');img.src=URL.createObjectURL(file);urls.push(img.src);
      cover.replaceChildren(img);coverHint.textContent=file.name+' · 待确认写入';
      preview.replaceChildren();
    };
    info.append(picker,row(btn('导入封面',()=>picker.click()),btn('移除封面',()=>{
      upload=null;coverPick.value=':none';cover.textContent='暂无封面';preview.replaceChildren();
      coverHint.textContent='仅取消显示，保留已有文件。';
    }),coverHint));
    const illustrations=new Map(Object.entries(m.illustrations||{}).filter(([k,v])=>safe(k)&&Array.isArray(v)).map(([k,v])=>[k,words(v)]));
    if(safe(m.chapterFile)&&safe(m.illustration)&&!illustrations.has(m.chapterFile))illustrations.set(m.chapterFile,[m.illustration]);
    if(b.kind==='小说'){
      const box=el('div',null,'illustration-editor');
      const assigned=el('div');
      const chapters=b.pages.map(p=>relative(p.file));
      const chapter=choice(pairs(chapters),chapters[0],()=>{},'关联章节');
      const art=choice([['','选择图片'],...pairs(imageOptions)],'',()=>{},'插图');
      const show=()=>{
        assigned.replaceChildren();
        for(const [chapterName,paths] of illustrations){
          paths.forEach((name,i)=>{
            const remove=btn('移除',()=>{
              paths.splice(i,1);if(!paths.length)illustrations.delete(chapterName);
              preview.replaceChildren();show();
            });
            const thumbnail=el('span',null,'art-mini');
            void image(index.get(join(b.root,name)),thumbnail);
            assigned.append(row(thumbnail,el('span',chapterName+' · '+(i+1)+' / '+name),remove));
          });
        }
      };
      const add=btn('添加插图',()=>{
        if(!chapter.value||!art.value)return;
        const paths=illustrations.get(chapter.value)||[];
        if(!paths.includes(art.value)&&paths.length<32)paths.push(art.value);
        illustrations.set(chapter.value,paths);art.value='';preview.replaceChildren();show();
      });
      box.append(el('strong','章节插图'),row(chapter,art,add),assigned,el('small','按添加顺序显示在章首。未指定的章节使用同名图片。'));
      info.append(box);show();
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
    if(b.pages[0].archive&&b.pages[0].file.availability==='local')info.append(btn('读取本机 ComicInfo.xml',async()=>{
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
    const label=el('label','保存到文件夹 · 仓库成员可见');label.append(enabled);
    const editorId=b.shared?.id||m.id||crypto.randomUUID();
    const draft=(previewOnly=false)=>{
      const data={id:editorId,type:b.kind,relatedIds:[...ids]};
      for(const [k,node] of Object.entries(fields))if(k!=='privateTags')data[k]=['aliases','authors','tags'].includes(k)?split(node.value):node.value.trim();
      data.coverHidden=coverPick.value===':none';
      data.cover=upload?.name||(data.coverHidden?'':coverPick.value);
      if(b.kind==='小说'){
        data.illustrations=Object.fromEntries(illustrations);
        const first=illustrations.entries().next().value;
        data.chapterFile=first?.[0]||'';data.illustration=first?.[1][0]||'';
      }
      if(previewOnly)return data;
      save(b,{draft:data,baseVersion:mark.draft?mark.baseVersion:b.version||null,basePath:mark.draft?mark.basePath:b.side,privateTags:split(fields.privateTags.value)});
      apply(b);return data;
    };
    info.append(label,row(btn('导出 JSON',()=>{
      if(upload){notice.textContent='导入封面需预览并确认写入。';return;}
      const data=draft();
      const out=el('textarea');out.readOnly=true;out.rows=9;out.style.width='100%';
      out.value=JSON.stringify({schemaVersion:1,...data},null,2);
      preview.replaceChildren(el('p','复制便携资料 · '+b.side),out);out.select();
    }),btn('仅存本机',()=>{if(upload){notice.textContent='导入封面需预览并确认写入。';return;}draft();detail(b);}),btn('预览写入',()=>{
      if(stale){notice.textContent='请先处理版本冲突';return;}
      if(!enabled.checked||b.error){notice.textContent=b.error||'请先允许本次写入';return;}
      const patch=draft(true);
      const expected=b.version||null;
      const diff=Object.fromEntries(Object.entries(patch).filter(([k,v])=>JSON.stringify(v)!==JSON.stringify(b.shared?.[k])));
      const confirm=btn('确认写入',async()=>{
        confirm.disabled=true;
        try{
          if(upload){
            const {file,name}=upload;
            const bytes=Array.from(new Uint8Array(await file.arrayBuffer()));
            if(!confirm.isConnected)return;
            await invoke('import_cover',{id:repo.backendId,directory:b.root,name,bytes});
            index.set(join(b.root,name),{type:'file',path:join(b.root,name),name,ext:'jpg',availability:'local',previewType:'image/jpeg'});
            upload=null;
            const opt=el('option',name);opt.value=name;coverPick.append(opt);coverPick.value=name;
          }
          if(!confirm.isConnected)return;
          draft();
          const result=await invoke('media_record',{id:repo.backendId,path:b.side,expected,patch});
          if(!preview.isConnected)return;
          b.shared=result.data;b.version=result.version;save(b,{draft:null});apply(b);refreshIdentities(books);
          if(preview.isConnected)detail(b);
        }catch(e){notice.textContent='写入失败，保留双方版本和本机草稿。'+e;}
      });
      preview.replaceChildren(el('strong',b.side+(upload?' + '+join(b.root,upload.name):'')),el('pre',JSON.stringify(diff,null,2)),confirm);
    }),btn('取消',()=>detail(b))),notice,preview);
    info.oninput=()=>preview.replaceChildren();
  }

  const books=shelfBooks(files,rules,q.show);
  identify(books,index);
  let filter=initialFolder==null?settings.filter||'首页':'全部', start=0, wallY=0, generation=0, urls=[], back, stopArchive;
  const marks=new Map();
  let viewport;
  function onKey(event) {
    if((event.ctrlKey||event.metaKey)&&event.key.toLowerCase()==='k'){
      const search=body.querySelector('input[type=search]');
      if(search){event.preventDefault();search.focus();search.select();}
      return;
    }
  }
  const dialog=body.closest('dialog');
  dialog.addEventListener('keydown',onKey);
  const warning=el('small');
  const indexedAt=Date.now();
  function storedMark(book){
    try{
      const value=JSON.parse(localStorage.getItem(prefix+book.key));
      if(value && typeof value==='object' && !Array.isArray(value))return value;
    }catch{}
  }
  for (const book of books) {
    const mark=storedMark(book)||{};
    marks.set(book,mark);
    if(!mark.seen)save(book,{seen:indexedAt});
    apply(book);
  }
  function save(book,patch) {
    const mark=Object.assign(marks.get(book),patch);
    try { localStorage.setItem(prefix+book.key,JSON.stringify(mark)); }
    catch { warning.textContent='存储不可用，进度仅本次有效'; }
  }
  function clear() {
    clearTimeout(searchTimer);
    shell.clear();
    viewport?.stop();
    viewport=null;
    stopArchive?.();
    stopArchive=null;
    generation++;
    urls.forEach(url=>URL.revokeObjectURL(url));
    urls=[];
    body.replaceChildren();
    body.scrollTop=0;
  }
  function beginReader(){
    clear();
    back=returnDetail||wall;
    viewport=readerViewport(body);
  }
  const row=(...nodes)=>{const r=el('div',null,'plugin-config'); r.append(...nodes);return r;};
  const btn=(label,fn,off=false)=>{const b=button(label,fn);b.disabled=off;return b;};
  function openSettings(){
    wallY=body.scrollTop;
    clear();
    back=remount;
    body.append(btn('返回媒体库',back),comicSettings());
  }
  const shell=libraryShell({body,menu,pick,folders,collections,el,btn,row,navigate,
    openSettings:comicSettings?openSettings:null,
    openCollection(c){
      q={...defaults,...c.query,scope:'合集',collection:c.name};
      filter=c.filter;persist();remount();
    },
    removeCollection(i){
      const [removed]=collections.splice(i,1);
      if(q.collection===removed.name)navigate('全部');else wall();
    }
  });
  const args=f=>({id:repo.backendId,path:f.path});
  async function image(f,target,full=false,cached=null) {
    const ticket=generation;
    target.textContent='暂无封面';
    if (!cached && !f?.previewType) {
      if (full) target.textContent='暂无预览，请先下载原件或检查图片大小';
      return;
    }
    try {
      const original=full && f.availability==='local' && !(f.size>64*1024*1024);
      const blob=cached||(original ? new Blob([new Uint8Array(await invoke('preview_file',args(f)))],{type:f.previewType}) : await cardBlob(repo,f));
      if (ticket!==generation) return;
      const img=el('img');
      img.alt=f?.name||'漫画封面';
      img.onerror=()=>{target.textContent=full?'图片不可用，请检查本机原件':'暂无封面';};
      img.src=URL.createObjectURL(blob);
      urls.push(img.src);
      target.replaceChildren(img);
    } catch {target.textContent=full?'无法打开图片，请检查本机原件或大小限制':'暂无封面';}
  }
  function mergeProgress({changedOnly=false,leaving=false}={}){
    const records=bridgeInk?loadInk(localStorage):null;
    const list=positions(localStorage,repo.backendId);
    for(const book of books){
      const mark=marks.get(book),previous=mark.time;
      const ink=records&&inkPosition(records,repo.backendId,book,mark);
      const shared=pluginMark(book,list,mark);
      const update=ink&&(!shared||ink.time>=shared.time)?{...ink,offset:undefined}:shared;
      // A full shelf mark is saved before its compact plugin copy. Storage
      // events may still be queued when the shelf closes or redraws.
      if(update || (leaving&&binding(book))){
        const full=storedMark(book);
        if(full?.time>(mark.time||0))Object.assign(mark,full);
        if(update?.time>(mark.time||0))save(book,update);
      }
      if(!changedOnly||mark.time!==previous)publish(book);
    }
  }
  function wall() {
    clear();
    returnDetail=null;
    back=()=>{
      if(drawer){drawer='';wall();return;}
      if(q.search){q.search='';reset();return;}
      if(q.scope==='目录'&&q.folder){navigate('目录',parent(q.folder));return;}
      navigate('首页');
    };
    if(!drawer&&!q.search&&filter==='首页'&&!q.status&&!q.direct&&!q.tags)back=null;
    const ticket=generation;
    persist();

    mergeProgress();
    const list=queryShelf(books,marks,q,filter);
    if (start>=list.length) start=Math.max(0,Math.floor((list.length-1)/18)*18);
    const {main,tools,filters}=controls();
    const queue=[];
    const openBook=b=>{wallY=body.scrollTop;return resumeBook(b);};
    const home=filter==='首页'&&!q.search&&!q.tags&&!q.status&&!q.direct;
    const heading=el('div',null,'library-heading');
    const label=q.scope==='合集'?'◇ '+q.collection:q.scope==='目录'?leaf(q.folder)||'根目录':
      filter==='首页'&&!home?'搜索结果':filter==='全部'?'全部作品':filter;
    const title=el('h3',label,'media-heading');
    if(!home)title.append(el('small',String(list.length)));
    heading.append(title,tools);
    main.append(heading,filters,warning);
    const sections=home?homeShelves(list,marks):[];
    if(home&&!sections[0][1].length&&list.length){
      const b=list.find(o=>o.cover&&o.meta.summary)||list.find(o=>o.kind!=='图片'&&o.cover)||list[0];
      const feature=el('section',null,'media-feature');
      const art=el('div',null,'feature-art'),copy=el('div',null,'feature-copy');
      const open=btn(actionLabel(b),()=>openBook(b));
      open.className='media-play';
      copy.append(el('small','精选作品   /   '+b.kind),el('h2',b.title),
        el('p',blocked(b)||b.meta.summary||[...words(b.meta.authors),b.pages.length+(b.kind==='小说'?' 章':' 张')].join(' · ')),
        blocked(b)?open:row(open,btn('查看详情',()=>detail(b))));
      feature.append(art,copy);main.append(feature);
      queue.push(()=>image(b.cover,art));
    }
    if(home){
      for(const [name,items] of sections){
        const heading=el('div',null,'library-heading');
        heading.append(el('h3',name,'media-heading'));
        if(items.length)heading.append(btn('查看全部 · '+items.length,()=>navigate(name)));
        main.append(heading);
        if(!items.length){
          main.append(el('small',name==='继续阅读'?'暂无阅读记录':name==='收藏'?'☆ 暂无收藏':'暂无作品'));
          continue;
        }
        if(name==='继续阅读'){
          const rail=el('div',null,'resume-rail');
          for(const b of items.slice(0,8)){
            const tile=button('',()=>openBook(b),'resume-tile');
            const art=el('span'),copy=el('span');
            queue.push(()=>posterImage(b,art));
            copy.append(el('strong',b.title),progress(b));
            tile.append(art,copy);rail.append(tile);
          }
          main.append(rail);
        }else cards(items.slice(0,10),true);
      }
    }else{
      cards(list.slice(start,start+18));
      const jump=n=>{start+=n;wallY=0;wall();};
      if(list.length>18)main.append(row(btn('上一组',()=>jump(-18),!start),el('small',(start/18+1)+' / '+Math.ceil(list.length/18)),btn('下一组',()=>jump(18),start+18>=list.length)));
      if(!list.length)main.append(el('p','暂无匹配作品','plugin-empty'));
    }
    function cards(items,rail=false){
      const grid=el('div',null,rail?'shelf-grid shelf-rail':'shelf-grid');
      main.append(grid);
      for(const book of items){
        const mark=marks.get(book);
        const open=()=>openBook(book);
        const more=()=>{wallY=body.scrollTop;detail(book);};
        const card=el('article'),cover=button('',more,'shelf-cover');
        cover.setAttribute('aria-label',book.title);
        const poster=el('div',null,'poster');
        queue.push(()=>posterImage(book,cover));
        const star=btn(mark.star?'★':'☆',()=>{wallY=body.scrollTop;save(book,{star:!mark.star});wall();});
        star.title=mark.star?'取消收藏':'收藏';
        star.className='poster-star';
        star.setAttribute('aria-pressed',String(!!mark.star));
        const play=button(blocked(book)?'…':'▶',open,'poster-play');
        play.title=actionLabel(book);
        play.setAttribute('aria-label',play.title+' '+book.title);
        poster.append(cover,star,play);
        const title=button(book.title,more,'poster-title');
        title.title=book.path;
        const caption=book.pages[0].archive?'漫画 · '+book.pages[0].file.ext.toUpperCase():book.kind+' · '+book.pages.length+(book.kind==='小说'?' 章':' 张');
        card.append(poster,title,el('small',blocked(book)||caption+(mark.done?' · 已读':'')));
        if(mark.path&&!mark.done)card.append(progress(book));
        if(book.hit>=0)card.append(btn('直达 '+book.pages[book.hit].file.name,()=>{wallY=body.scrollTop;returnDetail=()=>detail(book);read(book,book.hit);}));
        grid.append(card);
      }
    }
    async function worker(){while(ticket===generation && queue.length) await queue.shift()();}
    for(let i=0;i<3;i++) void worker();
    body.scrollTop=wallY;
  }
  const showPage=inlineReader({
    body,el,btn,button,row,warning,image,read,
    launchInk:inkFolders?launchInk:null,
    readPage:(file,page)=>invoke('reading_page',{...args(file),page}),
    showArt(art,leave){
      beginReader();
      back=leave;
      const large=el('div',null,'shelf-stage shelf-large');
      large.tabIndex=0;
      large.title='双击切换放大';
      const toggleLarge=()=>large.classList.toggle('expanded');
      large.addEventListener('dblclick',toggleLarge);
      large.addEventListener('keydown',event=>{
        if(event.key==='Enter'||event.key===' '){event.preventDefault();toggleLarge();}
      });
      body.append(btn('返回正文',back),large);
      void image(art,large,true);
    }
  });
  async function read(book,index,page=0,y=0,offset) {
    const ticket=generation;
    const item=book.pages[index],{file}=item;
    const reader=readerFor(item),archive=reader==='ink',novel=reader==='text';
    if(archive&&blocked(book))return detail(book);
    if(novel&&file.size!=null&&page*4096>=file.size)page=0;
    if(await tryWindow({repo,book,index,page,y,offset,...(archive?{mode:'ink'}:{})}))return;
    if(ticket!==generation)return;
    beginReader();
    const leaveLabel=returnDetail?'返回详情':'返回书架';
    if(archive){
      body.append(btn(leaveLabel,back));
      stopArchive=openArchive(file);
      return;
    }
    const last=marks.get(book);
    let restoring=last.received&&last.path===file.path&&last.hash===file.contentHash&&last.page===page;
    return showPage({viewport,book,index,page,y,offset,novel,leave:back,leaveLabel,
      onPosition(position){
        if(restoring){
          warning.textContent='已恢复其他设备的进度';
          restoring=false;
        }else{
          save(book,{...position,member:null,received:false,time:Date.now()});
          try{putPosition(localStorage,repo.backendId,marks.get(book));}catch{warning.textContent='无法保存插件进度';}
          publish(book);
        }
        if(bridgeInk&&inkFolders&&!novel){
          try{writeInk(localStorage,repo.backendId,item,marks.get(book));}catch{warning.textContent='无法更新漫画进度';}
        }
      }
    });
  }
  async function rebuild(){
    const ticket=generation;
    const queue=books.filter(b=>index.has(b.side)||b.fallback);
    if(queue.length){
      body.append(el('p','正在读取本机资料…'));
      await loadShelfMetadata(queue,index,repo.backendId,invoke,()=>ticket===generation,apply);
      if(ticket!==generation)return;
    }
    refreshIdentities(books);
    for(const b of books){
      if(!b.shared?.id||b.duplicate)continue;
      const key=prefix+'id.'+b.shared.id;
      try {
        const previous=JSON.parse(localStorage.getItem(key)||'null');
        // A split copy must never inherit the old work's automatic uploads.
        if(previous&&previous.key!==b.key&&books.some(o=>o.key===previous.key))continue;
        if(previous&&previous.key!==b.key){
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
    mergeProgress();
    for(const b of books){
      if(!binding(b))continue;
      try{await receive(b);}catch{warning.textContent='自动续读不可用，请检查个人仓库';}
      if(ticket!==generation)return;
    }
    wall();
  }
  function refreshMarks(event){
    if(event.key===progressStorage || (bridgeInk&&event.key===inkStorage)){
      mergeProgress({changedOnly:true});
      if(body.querySelector('.media-main')){
        wallY=body.scrollTop;
        wall();
      }else if(body.querySelector('.media-overview')&&returnDetail){
        const y=body.scrollTop;
        returnDetail();
        body.scrollTop=y;
      }
      return;
    }
    if(!event.key?.startsWith(prefix) || event.key===storage)return;
    const book=books.find(b=>prefix+b.key===event.key);
    if(!book)return;
    try{
      const mark=marks.get(book),next=JSON.parse(event.newValue);
      if(!next || (next.time||0)<(mark.time||0))return;
      Object.assign(mark,next);
      publish(book);
    }catch{return;}
    if(body.querySelector('.media-main')){
      wallY=body.scrollTop;
      wall();
    }else if(body.querySelector('.media-overview')&&returnDetail){
      const y=body.scrollTop;
      returnDetail();
      body.scrollTop=y;
    }
  }
  window.addEventListener('storage',refreshMarks);
  void rebuild();
  return {
    back(){
      if(shell.dismiss())return true;
      const settings=body.querySelector('.folder-manage[open]');
      if(settings){settings.open=false;return true;}
      if(!back)return false;
      back();return true;
    },
    permissionsChanged(){
      for(const [book,{task,id}] of pending){
        if(!canAccess(id)){task.cancel();pending.delete(book);}
      }
    },
    stop(){
      // Same-window Ink saves do not dispatch storage events.
      if(!stopped)mergeProgress({changedOnly:true,leaving:true});
      stopped=true;
      // The local mark was saved synchronously. Flush on ordinary navigation only.
      const draining=[];
      for(const {task,id} of pending.values()){
        if(canAccess(id))draining.push(task.flush());
        else task.cancel();
      }
      shell.stop();
      window.removeEventListener('storage',refreshMarks);
      dialog.removeEventListener('keydown',onKey);
      clear();
      return Promise.allSettled(draining).then(()=>pending.clear());
    }
  };
}
