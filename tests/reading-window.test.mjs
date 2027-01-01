import test from 'node:test';
import { readFile } from 'node:fs/promises';
import assert from 'node:assert/strict';
import { minimalReadingContext, readingWindowLabel, openReadingWindow } from '../desktop-ui/builtins/library/reading.mjs';

test('reader window context is stable and scoped to one work', () => {
  const repo = {id:'repo-id', backendId:'repo-backend', name:'Library'};
  const book = {key:'book-key', title:'A book', kind:'小说', path:'Books/A', root:'Books/A', shared:{id:'work-id'}, pages:[
    {file:{path:'Books/A/01.txt',name:'01.txt',ext:'txt',type:'file',size:12,contentHash:'hash',availability:'local',secret:'drop-me'}, arts:[]}
  ]};
  const context = minimalReadingContext({repo, book, index:0, page:2, y:18});
  assert.equal(readingWindowLabel(repo, book), readingWindowLabel(repo, book));
  assert.notEqual(readingWindowLabel(repo, book), readingWindowLabel(repo, {...book, shared:{id:'other-work'}}));
  assert.equal(context.book.pages[0].file.secret, undefined);
  assert.equal(context.book.pages[0].file.path, 'Books/A/01.txt');
});

test('reader window opener reports native creation failures for embedded fallback', async () => {
  const context = minimalReadingContext({repo:{backendId:'repo'}, book:{key:'book', pages:[{file:{path:'a.txt'}}]}});
  const calls = [];
  assert.equal(await openReadingWindow(async (command, args) => { calls.push({command, args}); }, context), true);
  assert.deepEqual(JSON.parse(calls[0].args.context),context);
  assert.equal(calls[0].command, 'open_reading_window');
  assert.equal(await openReadingWindow(async () => false, context), false);
  await assert.rejects(openReadingWindow(async () => { throw Error('作品已变化'); }, context), /作品已变化/);
});

test('reader window keeps the existing novel marker and page command', async () => {
  const source = await readFile(new URL('../desktop-ui/builtins/library/reading-window.mjs', import.meta.url), 'utf8');
  assert.match(source, /book\.kind === '小说'/);
  assert.match(source, /invoke\('reading_page'/);
});

test('独立阅读页引用的样式随页面一起打包，长正文由阅读区域滚动',async()=>{
  const url=new URL('../desktop-ui/builtins/library/reading.html',import.meta.url);
  const html=await readFile(url,'utf8');
  const links=[...html.matchAll(/<link rel="stylesheet" href="([^"]+)"/g)];
  const styles=await Promise.all(links.map(([,href])=>readFile(new URL(href,url),'utf8')));
  assert.match(styles.join('\n'),/#readerRoot\.page-reader\s*\{[^}]*height:\s*100dvh/);
  assert.match(styles.join('\n'),/\.page-reader \.reader-stage\s*\{[^}]*overflow:\s*auto/);
});

for(const [scenario,title] of [
  ['scroll','原生关闭等待在途校验，只确认一次，并保存最后的滚动位置'],
  ['resize','窗口放大后滚动位置不变，关闭时仍保存已读状态'],
  ['shrink','窗口缩小后滚动位置不变，关闭时恢复在读状态'],
  ['reflow','窗口换行变化后滚动位置和已读状态不变，关闭时更新正文锚点'],
])test(title,async t=>{
  const saved=new Map(),nodes={};
  const context=minimalReadingContext({repo:{backendId:'A'},book:{key:'test',kind:'小说',
    pages:[{file:{path:'书/a.txt',name:'a.txt',ext:'txt',contentHash:'hash'}}]},
    y:scenario==='reflow'?20:0});
  let columns=2;
  function createRange(){
    let index;
    return {setStart(_,i){index=i;},setEnd(){},getBoundingClientRect(){
      const top=Math.floor(index/columns)*20-nodes.main.scrollTop;
      return {top,bottom:top+20};
    }};
  }
  const createElement=tag=>nodes[tag]=Object.assign(new EventTarget(),{
    append(){},replaceChildren(){},setAttribute(){},style:{setProperty(){}},
    clientTop:0,getBoundingClientRect:()=>({top:0}),
    firstChild:tag==='p'&&scenario==='reflow'?{data:'一二三四五六'}:null,
    classList:{add(){},toggle(){},remove(){}},scrollTop:0,clientHeight:scenario==='shrink'?725:100,scrollHeight:725,
  });
  const win=new EventTarget(),acknowledged=[];
  let resume,checks=0;
  win.__TAURI__={core:{async invoke(command){
    if(command==='reader_context')return JSON.stringify(context);
    if(command==='reading_page')return {content:'一二三四五六',start:0,truncated:false};
    if(command==='reader_verify'){
      if(++checks>1)await new Promise(resolve=>{resume=resolve;});
      return;
    }
    if(command==='reader_close_ready'){
      acknowledged.push(JSON.parse(saved.get(context.storageKey)));
      return;
    }
    throw Error(command);
  }}};
  for(const [key,value] of Object.entries({window:win,document:{createElement,createRange,querySelector:createElement},
    localStorage:{getItem:k=>saved.get(k),setItem:(k,v)=>saved.set(k,v)}})){
    const previous=Object.getOwnPropertyDescriptor(globalThis,key);
    t.after(()=>previous?Object.defineProperty(globalThis,key,previous):delete globalThis[key]);
    Object.defineProperty(globalThis,key,{configurable:true,value});
  }
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  await import('../desktop-ui/builtins/library/reading-window.mjs?close='+scenario);
  await tick();
  assert.equal(JSON.parse(saved.get(context.storageKey)).done,scenario==='shrink');
  if(scenario==='scroll'){
    nodes.main.scrollTop=347;
    void nodes.main.onscroll();
    nodes.main.scrollTop=625;
  }else if(scenario==='reflow'){
    assert.equal(JSON.parse(saved.get(context.storageKey)).offset,6);
    columns=3;
  }else nodes.main.clientHeight=scenario==='resize'?725:100;
  win.dispatchEvent(new Event('rustsync-reader-close'));
  win.dispatchEvent(new Event('rustsync-reader-close'));
  await tick();
  assert.equal(checks,2);
  assert.deepEqual(acknowledged,[]);
  resume();
  await tick();
  assert.equal(acknowledged.length,1);
  assert.equal(acknowledged[0].y,scenario==='scroll'?625:context.start.y);
  assert.equal(acknowledged[0].done,scenario==='scroll'||scenario==='resize');
  if(scenario==='reflow')assert.equal(acknowledged[0].offset,9);
  nodes.main.scrollTop=0;
  win.dispatchEvent(new Event('pagehide'));
  assert.equal(checks,2);
});

import { shelfBooks } from '../desktop-ui/builtins/library/library-index.mjs';

test('library retains matching covers and only treats generic archives in explicit comic folders as comics',()=>{
  const files=['A/10.jpg','A/2.png','A/cover.jpg','A.cbz','B.zip','C/1.webp','C/private.zip','D/book.zip','D/2.rar']
    .map(path=>({path,name:path.split('/').at(-1),ext:path.split('.').at(-1),type:'file',availability:'local'}));
  const rules={'C':'排除','D':'漫画'};
  const books=shelfBooks(files,rules);
  assert.deepEqual(books.map(b=>b.path).sort(),['A','A.cbz','D/2.rar','D/book.zip']);
  assert.deepEqual(books.find(b=>b.path==='A').pages.map(p=>p.file.name),['2.png','10.jpg']);
  assert.equal(books.find(b=>b.path==='A.cbz').cover.name,'cover.jpg');
  assert.deepEqual(shelfBooks(files).map(b=>b.path).sort(),['A','A.cbz','C']);
});

test('reader windows require a selected work',async()=>{
  const context=minimalReadingContext({repo:{backendId:'repo'},book:{pages:[]}});
  const calls=[];
  assert.equal(await openReadingWindow(async(...args)=>calls.push(args),context),false);
  assert.equal(calls.length,0);
});

import { bindComicTaps } from '../desktop-ui/builtins/library/reading.mjs';

test('comic taps use viewport thirds, ignore controls, drags and cancelled gestures',()=>{
  const events={},actions=[];
  const stage={addEventListener:(name,fn)=>events[name]=fn,clientWidth:900,clientLeft:1,
    getBoundingClientRect:()=>({left:99})};
  let enabled=true;
  bindComicTaps(stage,zone=>actions.push(zone),()=>enabled);
  function tap(x,control=false){
    events.click({button:0,clientX:x,clientY:123,target:{closest:()=>control},stopPropagation(){}});
  }
  for(const x of [100,399,400,699,700,999,1000])tap(x);
  tap(880,true);
  events.pointerdown({clientX:200,clientY:123});
  tap(500);
  events.pointercancel();
  tap(800);
  enabled=false;
  tap(190);
  assert.deepEqual(actions,['left','left','menu','menu','right','right']);
});

test('阅读窗口上下文不接受页面提供的脚本或设置',()=>{
  const context=minimalReadingContext({repo:{backendId:'A'},mode:'ink',book:{pages:[{file:{path:'a.cbz'}}]},
    plugin:{id:'example.ink-reader',javascript:'untrusted',settings:{remember:true}}});
  assert.equal(context.mode,'ink');
  assert.equal(Object.hasOwn(context,'plugin'),false);
});

test('普通图片和墨页各自复用同仓库同作品的窗口',async()=>{
  const labels=[], book={key:'test',pages:[{file:{path:'test/a.jpg'}}]};
  for(const [backendId,mode] of [['A','book'],['A','ink'],['A','book'],['A','ink'],['B','ink']]){
    const context=minimalReadingContext({repo:{backendId},book,mode});
    assert.ok(await openReadingWindow(async(_,args)=>labels.push(args.label),context));
  }
  assert.notEqual(labels[0],labels[1]);
  assert.equal(labels[0],labels[2]);
  assert.equal(labels[1],labels[3]);
  assert.notEqual(labels[1],labels[4]);
});

test('墨页按所选章节目录或漫画包复用窗口，保留作品标识和进度键',async()=>{
  const open=async(path,mode='ink',archive=false)=>{
    const book={key:'test',shared:{id:'shared-work'},pages:[{file:{path},archive}]};
    const context=minimalReadingContext({repo:{backendId:'A'},book,mode});
    let result;
    assert.ok(await openReadingWindow(async(_,args)=>{result=args;},context));
    assert.equal(result.label,readingWindowLabel(context.repo,book,mode));
    assert.equal(JSON.parse(result.context).book.key,'test');
    return {...context,label:result.label};
  };
  const first=await open('书/01/a.jpg'),second=await open('书/02/b.jpg');
  assert.notEqual(first.label,second.label);
  assert.deepEqual(first.book.inkTarget,{directory:'书/01'});
  assert.equal(first.storageKey,second.storageKey);
  assert.equal(first.label,(await open('书/01/c.jpg')).label);
  assert.equal(first.label,(await open('书/01/a.jpg')).label);
  assert.equal((await open('书/01/a.jpg','book')).label,(await open('书/02/b.jpg','book')).label);
  const archive=await open('书/01.cbz','ink',true);
  assert.deepEqual(archive.book.inkTarget,{archive:'书/01.cbz'});
  assert.equal(archive.label,(await open('书/01.cbz')).label);
  assert.notEqual(archive.label,(await open('书/02.cbz','ink',true)).label);
  assert.notEqual(archive.label,(await open('书/01.cbz/page.jpg')).label);
});

test('同步更新时旧窗口不保存错版进度，重载前的 pagehide 不覆盖新记录',async t=>{
  const saved=new Map(),nodes={};
  const context=minimalReadingContext({repo:{backendId:'A'},book:{key:'test',kind:'小说',
    pages:[{file:{path:'书/a.txt',name:'a.txt',ext:'txt',contentHash:'old'}}]}});
  const createElement=tag=>nodes[tag]=Object.assign(new EventTarget(),{
    append(){},replaceChildren(){},setAttribute(){},style:{setProperty(){}},
    classList:{add(){},toggle(){},remove(){}},scrollTop:0,clientHeight:100,scrollHeight:500,
  });
  const win=new EventTarget();
  let hash='old';
  win.__TAURI__={core:{async invoke(command,args){
    if(command==='reader_context')return JSON.stringify(context);
    if(command==='reading_page')return {content:hash,truncated:false};
    if(command==='reader_verify'){
      assert.deepEqual(args,{id:'A',path:'书/a.txt',expected:'old'});
      if(args.expected!==hash)throw Error('请刷新媒体库');
      return;
    }
    throw Error(command);
  }}};
  for(const [key,value] of Object.entries({window:win,document:{createElement,querySelector:createElement},
    localStorage:{getItem:k=>saved.get(k),setItem:(k,v)=>saved.set(k,v)}})){
    const previous=Object.getOwnPropertyDescriptor(globalThis,key);
    t.after(()=>previous?Object.defineProperty(globalThis,key,previous):delete globalThis[key]);
    Object.defineProperty(globalThis,key,{configurable:true,value});
  }
  await import('../desktop-ui/builtins/library/reading-window.mjs?refresh');
  await new Promise(resolve=>setImmediate(resolve));
  const mark=()=>JSON.parse(saved.get(context.storageKey));
  assert.equal(mark().hash,'old');
  nodes.main.scrollTop=55;
  win.dispatchEvent(new Event('pagehide'));
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(mark().y,55);
  hash='new';
  const before=new Map(saved);
  nodes.main.scrollTop=80;
  win.dispatchEvent(new Event('pagehide'));
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(saved,before);
  await nodes.input.onchange();
  assert.match(nodes['#readerNotice'].textContent,/请刷新媒体库/);
  assert.deepEqual(saved,before);

  hash='old';
  await nodes.input.onchange();
  const loading=nodes.input.onchange();
  saved.set(context.storageKey,JSON.stringify({hash:'new',page:4,time:Date.now()+1000}));
  const latest=new Map(saved);
  await loading;
  await nodes.main.onscroll();
  win.dispatchEvent(new Event('pagehide'));
  assert.deepEqual(saved,latest);
  win.dispatchEvent(new Event('rustsync-reader-retire'));
  nodes.main.onscroll();
  win.dispatchEvent(new Event('pagehide'));
  assert.deepEqual(saved,latest);
});

test('无论撤权通知是否送达，pagehide 和在途校验都不能再保存进度',async t=>{
  const saved=new Map(),nodes={};
  const context=minimalReadingContext({repo:{backendId:'A'},book:{key:'test',kind:'小说',
    pages:[{file:{path:'书/a.txt',name:'a.txt',ext:'txt',contentHash:'old'}}]}});
  const createElement=tag=>nodes[tag]=Object.assign(new EventTarget(),{
    append(){},replaceChildren(){},setAttribute(){},style:{setProperty(){}},
    classList:{add(){},toggle(){},remove(){}},scrollTop:0,clientHeight:100,scrollHeight:500,
  });
  const win=new EventTarget();
  let active=true, checks=0;
  win.__TAURI__={core:{async invoke(command){
    if(command==='reader_context')return JSON.stringify(context);
    if(command==='reading_page')return {content:'old',truncated:false};
    if(command==='reader_verify'){
      ++checks;
      await new Promise(resolve=>setImmediate(resolve));
      if(!active)throw Error('阅读数据不可用');
      return;
    }
    throw Error(command);
  }}};
  for(const [key,value] of Object.entries({window:win,document:{createElement,querySelector:createElement},
    localStorage:{getItem:k=>saved.get(k),setItem:(k,v)=>saved.set(k,v)}})){
    const previous=Object.getOwnPropertyDescriptor(globalThis,key);
    t.after(()=>previous?Object.defineProperty(globalThis,key,previous):delete globalThis[key]);
    Object.defineProperty(globalThis,key,{configurable:true,value});
  }
  await import('../desktop-ui/builtins/library/reading-window.mjs?retire');
  await new Promise(resolve=>setImmediate(resolve));
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(checks,1);
  assert.ok(saved.has(context.storageKey));
  const before=new Map(saved);
  nodes.main.scrollTop=50;
  const saving=nodes.main.onscroll();
  active=false;
  win.dispatchEvent(new Event('pagehide'));
  await saving;
  assert.equal(checks,2);
  assert.deepEqual(saved,before);
  win.dispatchEvent(new Event('pagehide'));
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(checks,3);
  assert.deepEqual(saved,before);
  win.dispatchEvent(new Event('rustsync-reader-retire'));
  nodes.main.scrollTop=99;
  win.dispatchEvent(new Event('pagehide'));
  assert.equal(checks,3);
  assert.deepEqual(saved,before);
});
