import {readerFor,bindComicTaps,readerDevice,deviceKeys,remoteMark,queuePosition,positions,putPosition,pluginMark,textAnchor,loadInk,writeInk,inkPosition,exportPosition,resolvePosition,uuid} from './reading.mjs';
import {parent,inside,join,safe,split,words,rule,identify,matchBook} from './media.mjs';
import {directoryTree,homeShelves,readingState} from './library.mjs';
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
  return [...books.values()].sort((a,b)=>order.compare(a.path,b.path));
}

export function mountShelf({createFolder,body,pick,repo,files,invoke,cardBlob,el,button,archiveFormats,openArchive,openWindow,inkPlugin,initialFolder,remount,locate,otherRepos=()=>[],bridgeInk=false,inkFolders=false}) {
  const prefix='rustsync.shelf.1.'+JSON.stringify(repo.backendId)+'.';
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
  const expanded=new Set(['']);
  let navY=0;
  function navigate(next,folder=''){
    drawer='';
    filter=next;
    q={...defaults,show:q.show,folder,scope:next==='目录'?'目录':'',sort:next==='最近添加'?'最近加入':['最近阅读','继续阅读'].includes(next)?'阅读时间':'名称'};
    if(next==='目录')filter='全部';
    reset();
  }
  function controls(){
    const shell=el('div',null,'library-shell');
    const main=el('div',null,'media-main');
    const nav=el('nav',null,'library-sidebar');
    nav.setAttribute('aria-label','媒体库导航');
    const menu=btn('浏览类型、目录与合集',()=>{nav.classList.toggle('visible');menu.setAttribute('aria-expanded',String(nav.classList.contains('visible')));});
    menu.className='library-menu';
    menu.setAttribute('aria-expanded','false');
    const link=(label,active,action)=>{
      const node=btn(label,action);
      if(active)node.setAttribute('aria-current','page');
      return node;
    };
    nav.append(pick);
    for(const label of ['首页','全部','最近阅读','收藏','漫画','小说','图片']){
      if(label==='漫画')nav.append(el('h4','媒体类型'));
      nav.append(link(label==='全部'?'全部作品':label,!q.scope&&filter===label,()=>navigate(label)));
    }
    nav.append(el('h4','真实文件夹'));
    const go=folder=>navigate('目录',folder);
    for(let p=q.folder;p;p=parent(p))expanded.add(parent(p));
    function branch(path){
      const group=el('div',null,'folder-branch');
      const line=el('div',null,'folder-line');
      const children=folders.get(path);
      const label=leaf(path)||'根目录';
      if(children.length){
        const toggle=btn(expanded.has(path)?'▾':'▸',()=>{
          if(expanded.has(path))expanded.delete(path);else expanded.add(path);
          group.replaceWith(branch(path));
        });
        toggle.setAttribute('aria-label','展开或折叠 '+label);
        toggle.setAttribute('aria-expanded',String(expanded.has(path)));
        line.append(toggle);
      }else line.append(el('span'));
      const open=link(label,q.scope==='目录'&&q.folder===path,()=>{expanded.add(path);go(path);});
      open.title=path||label;
      line.append(open);group.append(line);
      if(expanded.has(path))for(const child of children)group.append(branch(child));
      return group;
    }
    nav.append(branch(''),el('h4','虚拟合集 · 仅本机'));
    if(!collections.length)nav.append(el('small','在筛选中保存当前条件'));
    for(const [i,c] of collections.entries()){
      const remove=btn('×',()=>{collections.splice(i,1);if(q.collection===c.name)navigate('全部');else wall();});
      remove.title='移除虚拟合集 '+c.name;
      nav.append(row(link('◇ '+c.name,q.collection===c.name,()=>{
        q={...defaults,...c.query,scope:'合集',collection:c.name};
        filter=c.filter;persist();remount();
      }),remove));
    }
    nav.onscroll=()=>{navY=nav.scrollTop;};
    body.append(shell);shell.append(menu,nav,main);
    nav.scrollTop=navY;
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
        row(name,create,error),el('small',repo.paused?'仓库暂停中':'在当前真实目录下创建，随仓库同步'));
      main.append(trail,manage);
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
    const saveList=btn('保存合集',()=>{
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
      })),row(name,saveList,el('small','虚拟合集只保存条件，原文件不移动')));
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
    try{return localStorage.getItem(autoKey(b));}catch{return null;}
  }
  function publish(b){
    const mark=marks.get(b),id=binding(b);
    if(!id||mark.received||!mark.time||mark.sent===mark.time)return;
    try{
      const device=readerDevice(localStorage),work=b.shared.id;
      const update=exportPosition(b,mark,device);
      queuePosition(autoKey(b),invoke,{id,device,work},update,
        ()=>binding(b)===id&&mark.time===update.time&&!mark.received,
        error=>{
          if(binding(b)!==id||mark.time!==update.time)return;
          if(!error)save(b,{sent:update.time});
          warning.textContent=error?'进度待同步 · '+error:'已写入个人仓库';
        });
    }catch(e){warning.textContent='进度未发送 · '+String(e);}
  }
  async function receive(b){
    const id=binding(b);
    if(!id)return;
    const target=otherRepos().find(r=>r.id===id);
    if(!target)return;
    const work=b.shared.id,mark=marks.get(b),ticket=generation;
    const keys=deviceKeys(target,work);
    keys.delete(readerDevice(localStorage));
    let latest;
    for(const device of keys){
      if(ticket!==generation||binding(b)!==id)return;
      try{
        const {data}=await invoke('reading_position',{id,work,device});
        const candidate=remoteMark(b,data);
        if(candidate&&candidate.time>(latest?.time||0))latest=candidate;
      }catch{warning.textContent='部分进度暂不可用，请在详情重新读取';}
    }
    if(ticket!==generation||binding(b)!==id||!latest||latest.time<=(mark.time||0))return;
    if(!mark.received&&mark.time&&mark.sent!==mark.time){
      publish(b);
      return;
    }
    save(b,latest);
    putPosition(localStorage,repo.backendId,latest);
    return true;
  }
  function devicePanel(book){
    const panel=el('details',null,'reading-devices');
    panel.append(el('summary','跨设备续读'));
    panel.ontoggle=()=>{
      if(!panel.open)return;
      while(panel.children.length>1)panel.lastChild.remove();
      if(!uuid.test(book.shared?.id)||book.duplicate){
        panel.append(el('p','请先把作品资料保存到目录，并确保作品 ID 唯一。'));return;
      }
      const options=otherRepos();
      const bound=binding(book);
      if(bound){
        const stop=btn('关闭自动续读',()=>{
          localStorage.removeItem(autoKey(book));panel.ontoggle();
        });
        panel.append(row(el('strong','已开启 · '+(options.find(r=>r.id===bound)?.name||'个人仓库不可用')),stop));
      }
      if(!options.length){panel.append(el('p','请另建或加入只在自己设备间同步的个人仓库。'));return;}
      panel.append(el('p','仅选择自己的个人仓库。仓库成员可看到作品 ID、章节文件名、版本哈希、位置和阅读时间。不会发送收藏或私密标签。'));
      const list=el('div'),status=el('p');
      let request=0;
      const load=async id=>{
        const ticket=++request;
        list.replaceChildren();status.textContent='';
        const target=otherRepos().find(r=>r.id===id);
        if(!target)return;
        try{
          const device=readerDevice(localStorage),work=book.shared.id;
          const devices=new Set([device,...deviceKeys(target,work)]);
          if(!bound){
            list.append(el('small','仅本作品 · 阅读后自动发送，打开媒体库时采用最新匹配位置。请在另一台设备也开启。'),
              btn('开启自动续读',async()=>{
                if(!panel.isConnected||binding(book))return;
                localStorage.setItem(autoKey(book),id);
                publish(book);
                await receive(book);
                if(panel.isConnected)detail(book);
              }));
          }
          const mark=marks.get(book);
          const args={id,work};
          for(const key of devices){
            if(ticket!==request||!panel.isConnected)return;
            try{
              const {data,version}=await invoke('reading_position',{...args,device:key});
              if(ticket!==request||!panel.isConnected)return;
              if(key===device){
                const send=btn('发送本机进度',async()=>{
                  send.disabled=true;
                  try{
                    const update=exportPosition(book,mark,device);
                    if(data&&update.time<data.time)throw Error('此设备已有更新的记录，请先核对。');
                    await invoke('reading_position',{...args,device,expected:version,update});
                    if(binding(book)===id)save(book,{sent:update.time});
                    status.textContent='已写入个人仓库，另一端同步后可接着读。';
                  }catch(e){status.textContent=String(e);}
                },!mark.path);
                list.append(row(send,el('small',mark.path?leaf(mark.path)+' · 本机 '+device.slice(0,6):'请先阅读本作品')));
              }
              if(!data)continue;
              const index=resolvePosition(book,data);
              const label=(key===device?'本机 ': '设备 ')+key.slice(0,6)+' · '+new Date(data.time).toLocaleString()+' · '+(data.member||data.chapter)+' · 第 '+(data.page+1)+' 页';
              list.append(row(el('span',label),btn(index<0?'文件版本不匹配':'接着读',()=>{
                const p=book.pages[index];
                if(p.archive){
                  if(!bridgeInk)return;
                  const next={path:p.file.path,hash:data.hash,member:data.member,time:Date.now(),page:0,y:0,done:false};
                  writeInk(localStorage,repo.backendId,p,next);save(book,next);
                }
                read(book,index,data.page,data.scroll,data.offset);
              },index<0||(book.pages[index]?.archive&&!bridgeInk))));
            }catch(e){if(ticket===request)list.append(el('p',String(e)));}
          }
        }catch(e){status.textContent=String(e);}
      };
      const select=choice([['','选择个人仓库'],...options.map(r=>[r.id,r.name])],bound||'',load,'个人仓库');
      panel.append(row(select,btn('重新读取',()=>load(select.value))),list,status);
      if(bound&&select.value)void load(bound);
    };
    return panel;
  }
  function inkUpdate(book,records){
    if(!bridgeInk)return;
    try{
      const update=inkPosition(records,repo.backendId,book,marks.get(book));
      if(update)save(book,{...update,received:false,offset:undefined});
    }catch{warning.textContent='墨页进度暂不可用';}
  }
  function launchInk(book,file){
    const subset=book.pages.filter(p=>parent(p.file.path)===parent(file.path)).map(p=>p.file);
    if(openWindow){
      void openWindow({mode:'ink',repo,book:{...book,pages:subset.map(file=>({file}))},index:0,
        plugin:inkPlugin}).then(opened=>{
          if(opened)return;
          clear();back=returnDetail||wall;
          body.append(btn('返回书架',()=>wall()));stopArchive=openArchive(file,subset);
        });
      return;
    }
    clear();
    back=returnDetail||wall;
    const leave=()=>wall();
    enterReader();
    body.append(btn('返回书架',leave));
    stopArchive=openArchive(file,subset);
  }
  async function posterImage(book,target){
    target.dataset.kind=book.kind;
    await image(book.cover,target);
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
  function resumeBook(b){
    const {index,page,y,offset}=readingState(b,marks.get(b)).start;
    returnDetail=()=>detail(b);
    return read(b,index,page,y,offset);
  }
  function detail(b,edit=false){
    clear();back=wall;
    returnDetail=()=>detail(b);
    const m=b.meta,mark=marks.get(b);
    const panel=el('div',null,'media-detail'),cover=el('div',null,'shelf-cover');
    void posterImage(b,cover);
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
      const {start:{index:resume},action}=readingState(b,mark);
      info.append(el('p',m.summary||'暂无简介'),row(...[...words(m.tags),...words(mark.privateTags)].map(t=>btn('# '+t,()=>{q={...defaults,show:q.show,tags:t};filter='全部';reset();}))),
        progress(b),row(button(action,()=>resumeBook(b),'plugin-primary media-play'),btn('编辑资料',()=>detail(b,true)),btn(mark.star?'取消收藏':'收藏',()=>{save(b,{star:!mark.star});detail(b);})));
      const nearby=books.filter(o=>o!==b&&o.pages.length&&o.root===b.root&&o.kind!==b.kind);
      const directory=row(btn('所在文件夹 · '+(b.root||'根目录'),()=>navigate('目录',b.root)));
      directory.classList.add('same-folder');
      if(nearby.length){
        directory.append(el('small','同目录的其他类型 · '+nearby.length));
        for(const other of nearby.slice(0,4))directory.append(btn(other.kind+' · '+other.title,()=>detail(other)));
      }
      info.append(directory);
      for(const other of books.filter(o=>o!==b&&o.pages.length&&o.meta.id&&words(m.relatedIds).includes(o.meta.id)))info.append(btn('关联 · '+other.title,()=>detail(other)));
      if(inkFolders&&b.kind!=='小说'&&!b.pages[0].archive)info.append(btn('用墨页阅读',()=>launchInk(b,b.pages[resume].file)));
      info.append(devicePanel(b));
      panel.classList.add('media-overview');
      const chapters=el('div',null,'media-chapters');
      body.append(chapters);
      chapters.append(el('h3',b.pages[0].archive?'漫画文件':(b.kind==='小说'?'章节目录':'页面目录')+' · '+b.pages.length,'media-heading'));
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
    const draft=(previewOnly=false)=>{
      const data={id:m.id||mark.draft?.id||crypto.randomUUID(),type:b.kind,relatedIds:[...ids]};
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
          b.shared=result.data;b.version=result.version;save(b,{draft:null});apply(b);
          if(preview.isConnected)detail(b);
        }catch(e){notice.textContent='写入失败，保留双方版本和本机草稿。'+e;}
      });
      preview.replaceChildren(el('strong',b.side+(upload?' + '+join(b.root,upload.name):'')),el('pre',JSON.stringify(diff,null,2)),confirm);
    }),btn('取消',()=>detail(b))),notice,preview);
    info.oninput=()=>preview.replaceChildren();
  }

  const books=shelfBooks(files,archiveFormats,rules,q.show);
  identify(books,index);
  let filter=initialFolder==null?settings.filter||'首页':'全部', start=0, wallY=0, generation=0, urls=[], back, stopArchive;
  const marks=new Map();
  let menuHidden=true,widePage=false;
  let currentBook,select,flip,touch,readerResize,readerAnchor;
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
  const indexedAt=Date.now();
  for (const book of books) {
    let mark={};
    try { mark=JSON.parse(localStorage.getItem(prefix+book.key))||{}; } catch {}
    if(!mark || typeof mark!=='object'||Array.isArray(mark))mark={};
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
    flip=touch=null;
    if(readerResize){
      window.removeEventListener('resize',readerResize);
      window.removeEventListener('orientationchange',readerResize);
      window.visualViewport?.removeEventListener('resize',readerResize);
      readerResize=null;
    }
    readerAnchor=null;
    dialog.classList.remove('shelf-reader');
    stopArchive?.();
    stopArchive=null;
    generation++;
    urls.forEach(url=>URL.revokeObjectURL(url));
    urls=[];
    body.replaceChildren();
    body.scrollTop=0;
  }
  function enterReader() {
    dialog.classList.add('shelf-reader');
    const updateViewport=()=>{
      const height=window.visualViewport?.height||window.innerHeight;
      if(height)dialog.style.setProperty('--reader-vh',`${Math.round(height)}px`);
      const y=body.scrollTop, offset=readerAnchor?.capture();
      requestAnimationFrame(()=>{
        if(!body.isConnected)return;
        body.scrollTop=y;
        if(offset!=null)readerAnchor?.restore(offset);
      });
    };
    readerResize=updateViewport;
    window.addEventListener('resize',readerResize,{passive:true});
    window.addEventListener('orientationchange',readerResize,{passive:true});
    window.visualViewport?.addEventListener('resize',readerResize,{passive:true});
    updateViewport();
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
  function mergeProgress(){
    const records=bridgeInk?loadInk(localStorage):null;
    const list=positions(localStorage,repo.backendId);
    for(const book of books){
      const mark=marks.get(book);
      if(records)inkUpdate(book,records);
      const update=pluginMark(book,list,mark);
      if(update)save(book,update);
      publish(book);
    }
  }
  function wall() {
    clear();
    currentBook=select=returnDetail=null;
    back=drawer?()=>{drawer='';wall();}:null;
    const ticket=generation;
    persist();

    mergeProgress();
    const hidden=new Set();
    for(const book of books){
      if(book.kind!=='图片'&&book.cover&&(!q.show||!book.pages.some(p=>p.art===book.cover)))hidden.add(book.cover);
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
      const open=btn(readingState(b,marks.get(b)).action,()=>openBook(b));
      open.className='media-play';
      copy.append(el('small','精选作品   /   '+b.kind),el('h2',b.title),
        el('p',b.meta.summary||[...words(b.meta.authors),b.pages.length+(b.kind==='小说'?' 章':' 张')].join(' · ')),
        row(open,btn('查看详情',()=>detail(b))));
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
          main.append(el('small',name==='继续阅读'?'打开作品后，在这里接着读。':name==='收藏'?'点作品上的星标即可收藏。':'这个仓库暂无可浏览的作品。'));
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
      if(!list.length)main.append(el('p','暂无匹配作品，请切换目录或调整筛选条件。','plugin-empty'));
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
        const play=button('▶',open,'poster-play');
        play.title=readingState(book,mark).action;
        play.setAttribute('aria-label',play.title+' '+book.title);
        poster.append(cover,star,play);
        const title=button(book.title,more,'poster-title');
        title.title=book.path;
        const caption=book.pages[0].archive?'漫画 · 墨页':book.kind+' · '+book.pages.length+(book.kind==='小说'?' 章':' 张');
        card.append(poster,title,el('small',caption+(mark.done?' · 已读':'')));
        if(mark.path&&!mark.done)card.append(progress(book));
        if(book.hit>=0)card.append(btn('直达 '+book.pages[book.hit].file.name,()=>{wallY=body.scrollTop;returnDetail=()=>detail(book);read(book,book.hit);}));
        if(book.duplicate)card.append(el('small','重复 ID'));
        grid.append(card);
      }
    }
    async function worker(){while(ticket===generation && queue.length) await queue.shift()();}
    for(let i=0;i<3;i++) void worker();
    body.scrollTop=wallY;
  }
  async function read(book,index,page=0,y=0,offset) {
    const reader=readerFor(book.pages[index]);
    const archive=reader==='ink';
    if(openWindow && await openWindow({repo,book,index,page,y,offset,...(archive?{mode:'ink',plugin:inkPlugin}:{})}))return;
    clear();
    const ticket=generation;
    back=returnDetail||wall;
    const leave=returnDetail||wall;
    enterReader();
    const {file}=book.pages[index], novel=reader==='text';
    if (novel && file.size!=null && page*4096>=file.size) page=0;
    if (archive) {
      body.append(btn(returnDetail?'返回详情':'返回书架',leave));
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
    const bar=row(btn(returnDetail?'返回详情':'返回书架',leave),select,btn('上一页',prev,!index&&!page),btn('下一页',next,true));

    body.append(bar,warning,stage);
    let more=false,anchor;
    if (!novel && file.availability!=='local') stage.append(el('small','云端图片 · 仅预览'));
    if (!novel && file.size>64*1024*1024) stage.append(el('small','超过 64 MiB · 仅预览'));
    if (novel) {
      stage.textContent='正在读取…';
      try {
        const result=await invoke('reading_page',{...args(file),page});
        if(ticket!==generation) return;
        more=result.truncated;
        stage.replaceChildren();
        if(!page)for(const art of book.pages[index].arts){
          const thumb=button('',()=>{
            const scroll=body.scrollTop;
            clear();
            enterReader();
            back=()=>read(book,index,page,scroll);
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
          },'shelf-art');
          stage.append(thumb);
          void image(art,thumb);
        }
        const paragraph=el('p',result.content);
        stage.append(el('small',file.name+' · 第 '+(page+1)+' 页'),paragraph);
        anchor=textAnchor(body,paragraph,result.start);
        readerAnchor=anchor;
      } catch(error) {stage.textContent='无法阅读，请检查本机 UTF-8 原件。'+error;return;}
    } else {
      const zoom=el('div',null,'shelf-page');
      const layout=()=>{
        zoom.classList.toggle('expanded',widePage);
        zoom.classList.toggle('immersive',menuHidden);
        bar.classList.toggle('immersive-bar',menuHidden);
      };
      bar.prepend(btn('整页 / 适宽',()=>{widePage=!widePage;layout();}));
      layout();
      bindComicTaps(zoom,zone=>{
        if(zone==='menu'){menuHidden=!menuHidden;layout();}
        else flip?.(zone==='right');
      });
      stage.append(zoom);
      await image(file,zoom,true);
      if(ticket!==generation) return;
    }
    if(!novel&&inkFolders)bar.prepend(btn('墨页',()=>launchInk(book,file)));
    const forward=more?()=>read(book,index,page+1):next;
    const disabled=!more&&index===book.pages.length-1;
    flip=right=>{
      if (right && !disabled) forward();
      if (!right && (index || page)) prev();
    };
    bar.lastChild.replaceWith(btn('下一页',forward,disabled));
    if(novel) stage.append(row(btn('上一页',prev,!index&&!page),btn('下一页',forward,disabled),btn(returnDetail?'返回详情':'返回书架',leave)));
    body.scrollTop=y;
    if(anchor&&offset!=null)anchor.restore(offset);
    const initialY=body.scrollTop;
    const last=marks.get(book);
    const restoring=last.received&&last.path===file.path&&last.hash===file.contentHash&&last.page===page;
    function record(){
      save(book,{path:file.path,page,offset:anchor?.capture(),member:null,received:false,
        done:disabled&&body.scrollTop+body.clientHeight>=body.scrollHeight-10,
        y:body.scrollTop,hash:file.contentHash,time:Date.now()});
      try{putPosition(localStorage,repo.backendId,marks.get(book));}catch{warning.textContent='无法保存插件进度';}
      publish(book);
    }
    if(!restoring)record();
    else warning.textContent='已恢复其他设备的进度';
    if(bridgeInk&&inkFolders&&!novel){
      try{writeInk(localStorage,repo.backendId,book.pages[index],marks.get(book));}catch{warning.textContent='无法更新墨页进度';}
    }
    let previous=initialY;
    body.onscroll=()=>{
      if(ticket!==generation||body.scrollTop===previous)return;
      previous=body.scrollTop;
      record();
    };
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
    mergeProgress();
    for(const b of books){
      if(!binding(b))continue;
      try{await receive(b);}catch{warning.textContent='自动续读不可用，请检查个人仓库';}
      if(ticket!==generation)return;
    }
    wall();
  }
  function refreshMarks(event){
    if(!event.key?.startsWith(prefix) || event.key===storage)return;
    const book=books.find(b=>prefix+b.key===event.key);
    if(!book)return;
    try{Object.assign(marks.get(book),JSON.parse(event.newValue));}catch{return;}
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
    back(){if(!back)return false;back();return true;},
    stop(){
      window.removeEventListener('storage',refreshMarks);
      dialog.removeEventListener('keydown',onKey);
      body.ontouchstart=body.ontouchend=body.onscroll=null;
      clear();
    }
  };
}
