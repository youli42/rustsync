import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {runInNewContext} from 'node:vm';
import {pathToFileURL} from 'node:url';
import {readChunk,parseScript,drawTree,checkScript,launchScript} from '../desktop-ui/js-plugin.mjs';
import {cachedInkCover} from '../desktop-ui/builtins/ink-reader.mjs';
import {pluginManager} from '../desktop-ui/plugins.mjs';
import {putPosition} from '../desktop-ui/plugin-progress.mjs';

const bundle = readFileSync(new URL('../desktop-ui/assets/plugin-worker.js',import.meta.url),'utf8');
const source = readFileSync(new URL('../examples/ink-reader.js',import.meta.url),'utf8');

// Run the shipping browser bundle, including QuickJS WASM, with no Node globals.
function worker(engine=bundle) {
  let response;
  const self={postMessage:data=>{response=structuredClone(data);},location:{href:'https://localhost/assets/plugin-worker.js'}};
  Object.assign(self,{self,location:self.location,importScripts(){},performance,TextDecoder,TextEncoder,atob,console,crypto:globalThis.crypto,setTimeout,clearTimeout});
  runInNewContext(engine,self,{codeGeneration:{strings:false,wasm:true}});
  return async data=>{
    response=null;
    await self.onmessage({data});
    assert.ok(response);
    return response;
  };
}

const files=['10.png','1.png','2.png'].map((name,index)=>({index,name}));
const start=(saved=null)=>({start:true,source,context:{folder:'测试',files,saved},event:{type:'start'}});
const action=id=>({event:{type:'action',id}});

test('仓库阅读设置覆盖旧进度',async()=>{
  const request=start({name:'2.png'});
  request.context.settings={spread:true,rtl:true,background:'#112233',remember:false};
  const {frame}=await worker()(request);
  assert.equal(frame.save,undefined);
  assert.match(JSON.stringify(frame.ui),/本次不保存进度/);
  assert.equal(frame.ui.style.backgroundColor,'#112233');
  assert.equal(frame.ui.children[2].children.length,2);
  assert.equal(frame.ui.children[2].style.flexDirection,'row-reverse');
});

test('未单独配置的版式沿用上次阅读设置，明确关闭的双页优先',async()=>{
  const request=start({name:'1.png',spread:true,rtl:true,wide:true});
  request.context.settings={spread:false,rtl:false,wide:false};
  request.context.configured=['spread'];
  const {frame}=await worker()(request);
  assert.deepEqual(frame.save,{name:'1.png',spread:false,rtl:true,wide:true});
});

test('JS 文件元数据兼容 CRLF 与 BOM',()=>{
  const sample=source;
  assert.equal(parseScript(sample).api_version,3);
  assert.equal(parseScript('\uFEFF'+sample.replace(/\r?\n/g,'\r\n')).id,'example.ink-reader');
  assert.throws(()=>parseScript('alert(1)'));
});

test('漫画插件通过 QuickJS 执行，自然排序、翻页、双页、右起、目录、恢复和跳页',async()=>{
  const send=worker();
  const first=await send(start());
  assert.equal(first.error,undefined);
  assert.equal(first.frame.save.name,'1.png');
  const second=await send({event:{type:'key',key:'ArrowRight'}});
  assert.equal(second.frame.save.name,'2.png');
  const spread=await send(action('spread'));
  assert.equal(spread.frame.ui.children[2].children.length,2);
  const right=await send(action('direction'));
  assert.equal(right.frame.ui.children[2].style.flexDirection,'row-reverse');
  const grid=await send(action('grid'));
  assert.equal(grid.frame.ui.children[2].children.length,3);
  const last=await send(action('open:2'));
  assert.equal(last.frame.save.name,'10.png');
  const next=worker();
  assert.equal((await next(start(last.frame.save))).frame.save.name,'10.png');
  assert.equal((await next({event:{type:'swipe',direction:'left'}})).frame.save.name,'1.png');
  assert.equal((await next({event:{type:'action',id:'jump',value:2}})).frame.save.name,'2.png');
});

test('没有 DOM、原生桥或网络，错误或无限循环只终止脚本',async()=>{
  const script='function createPlugin(){return ()=>({ui:{tag:"span",text:[typeof fetch,typeof document,typeof __TAURI__,typeof postMessage].join(",")}})}';
  assert.equal((await worker()({...start(),source:script})).frame.ui.text,'undefined,undefined,undefined,undefined');
  for (const source of ['function ???','while(true){}','function createPlugin(){return ()=>{while(true){}}}']) {
    assert.ok((await worker()({...start(),source})).error);
  }
  assert.equal((await worker()({start:true,source,check:true})).checked,true);
});

test('UI 桥只渲染受支持的控件，图片由宿主解析',()=>{
  const doc={createElement:()=>({style:{},setAttribute(){},append(){}})};
  assert.throws(()=>drawTree(doc,{tag:'script'}));
  const el=drawTree(doc,{tag:'img',file:7,src:'https://invalid',style:{position:'fixed',color:'red',backgroundColor:'url(x)'}},null,(_,file)=>assert.equal(file,7));
  assert.deepEqual(el.style,{color:'red'});
  assert.equal(el.src,undefined);
});

test('脚本安装检查和读图桥使用真实引擎，切换页面只读取选定目录的图片', async t=>{
  const old=globalThis.Worker;
  const saved=globalThis.localStorage;
  const records=new Map();
  globalThis.localStorage={getItem:k=>records.get(k),setItem:(k,v)=>records.set(k,v)};
  globalThis.Worker=class {
    handle=worker();
    postMessage(m){this.handle(m).then(data=>this.onmessage({data}));}
    terminate(){}
  };
  t.after(()=>{globalThis.Worker=old;globalThis.localStorage=saved;});
  await checkScript(source);
  await assert.rejects(checkScript('let = bad ?'));
  const doc={createElement:()=>({
    ownerDocument:doc,style:{},value:'0',children:[],events:{},setAttribute(){},focus(){},
    append(...nodes){this.children.push(...nodes);},
    replaceChildren(...nodes){this.children=nodes;},
    addEventListener(k,fn){this.events[k]=fn;},
  })};
  const body=doc.createElement(), pick=doc.createElement(), calls=[], errors=[];
  const app=parseScript(source);
  const items=['A/10.png','A/1.png','A/2.png','A/movie.mp4','B/1.png'].map(path=>({
    path,name:path.split('/').pop(),ext:path.split('.').pop(),previewType:'image/png',type:'file'
  }));
  const stop=launchScript({app,body,repos:()=>[{id:'0',backendId:'repo',files:items}],pick,
    files:f=>f,invoke:async(cmd,args)=>{calls.push({cmd,...args});return readFileSync(new URL('../docs/screenshots/dark-grid.png',import.meta.url));},
    message:e=>{if(e)errors.push(e);}});
  t.after(stop);
  async function wait(n) {
    for(let i=0;i<100&&calls.length<n&&!errors.length;i++) await new Promise(r=>setTimeout(r,10));
    assert.deepEqual(errors,[]);
    assert.equal(calls.length,n);
  }
  await wait(1);
  assert.deepEqual(calls[0],{cmd:'preview_file',id:'repo',path:'A/1.png'});
  const stage=body.children[1];
  stage.events.keydown({key:'ArrowRight',target:stage,preventDefault(){}});
  await wait(2);
  assert.equal(calls[1].path,'A/2.png');
  const selector=body.children[0].children[1];
  assert.match(selector.children[0].textContent,/3 张/);
  selector.value='1';selector.events.change();
  await wait(3);
  assert.equal(calls[2].path,'B/1.png');
  selector.value='0';selector.events.change();
  await wait(4);
  assert.equal(calls[3].path,'A/2.png');
  items.push({...items[0],name:'11.png',path:'A/11.png'});
  stop.refresh();
  await wait(5);
  assert.match(selector.children[0].textContent,/4 张/);
  assert.equal(calls[4].path,'A/2.png');
  stop();
  const archiveBody=doc.createElement(), archiveCalls=[];
  const files=[{type:'file',path:'Books/local.cbr',ext:'cbr',availability:'local'},
               {type:'file',path:'Books/remote.cbz',ext:'cbz',availability:'remote'}];
  const close=launchScript({app,body:archiveBody,repos:()=>[{id:'0',backendId:'repo',files}],pick:doc.createElement(),
    files:f=>f,invoke:async(cmd,args)=>{
      archiveCalls.push({cmd,...args});
      if(cmd==='plugin_open') return {token:'private',entries:[{name:'10.png'},{name:'1.png'}]};
      if(cmd==='plugin_read') return new Uint8Array([1]);
    },message:e=>{if(e)errors.push(e);}});
  const [bar,reader]=archiveBody.children;
  assert.equal(bar.children[1].children.length,1);
  assert.deepEqual(archiveCalls,[]);
  await bar.children[2].events.click();
  async function expectPage(count,index){
    for(let i=0;i<150&&archiveCalls.length<count&&!errors.length;i++) await new Promise(r=>setTimeout(r,10));
    assert.deepEqual(errors,[]);
    assert.deepEqual(archiveCalls[count-1],{cmd:'plugin_read',token:'private',request:{kind:'page',index,thumbnail:false}});
  }
  await expectPage(2,1);
  assert.deepEqual(archiveCalls[0],{cmd:'plugin_open',plugin:app.id,id:'repo',path:files[0].path});
  reader.events.keydown({key:'ArrowRight',target:reader,preventDefault(){}});
  await expectPage(3,0);
  close();
  assert.deepEqual(archiveCalls[3],{cmd:'plugin_close',token:'private'});
});

test('独立墨页窗口仅为单本授权，跨窗口恢复进度和版式，按仓库与版本缓存首图',async t=>{
  const oldWorker=globalThis.Worker, oldStorage=globalThis.localStorage;
  t.after(()=>{globalThis.Worker=oldWorker;globalThis.localStorage=oldStorage;});
  const records=new Map(), calls=[], errors=[], contexts=[];
  globalThis.localStorage={getItem:k=>records.get(k),setItem:(k,v)=>records.set(k,v)};
  globalThis.Worker=class {
    postMessage({context}){
      contexts.push(context);
      this.onmessage({data:{frame:{ui:{tag:'div'},progress:{index:0},save:{name:'10.png',wide:true}}}});
    }
    terminate(){}
  };
  const doc={createElement:tag=>({
    tag,ownerDocument:doc,style:{},value:'',children:[],setAttribute(){},focus(){},
    append(...nodes){this.children.push(...nodes);},replaceChildren(...nodes){this.children=nodes;},addEventListener(){},
  })};
  const file={type:'file',ext:'cbz',path:'星港.cbz',availability:'local',contentHash:'v1'};
  const app={...parseScript(source),builtin:true,authorize:async()=>{calls.push('resolve');return {remember:true};}};
  const opts={singleWork:true,app,pick:{...doc.createElement('select'),value:'r'},
    repos:()=>[{id:'r',backendId:'repo',files:[file]}],files:f=>f,message:m=>{if(m)errors.push(m);},
    invoke:async(cmd,args)=>{
      calls.push([cmd,args]);
      if(cmd==='plugin_open')return {token:'grant',entries:[{name:'10.png'},{name:'2.png'}]};
      if(cmd==='plugin_read')return new Uint8Array([255,216,255,217]);
    }};
  assert.equal(cachedInkCover('repo',file),null);
  for(let i=0;i<2;i++){
    const body=doc.createElement('div');
    const stop=launchScript({...opts,body});
    await new Promise(resolve=>setImmediate(resolve));
    assert.deepEqual(body.children.map(n=>n.tag),['button','div']);
    assert.equal(body.children[0].hidden,true);
    stop();
  }
  const open=['plugin_open',{id:'repo',path:file.path,plugin:app.id}], close=['plugin_close',{token:'grant'}];
  assert.deepEqual(calls,['resolve',open,['plugin_read',{token:'grant',request:{kind:'page',index:1,thumbnail:true}}],close,'resolve',open,close]);
  assert.deepEqual(errors,[]);
  assert.equal(contexts[1].progress.index,0);
  assert.equal(contexts[1].saved.wide,true);
  assert.equal(cachedInkCover('repo',file).type,'image/jpeg');
  assert.equal(cachedInkCover('other',file),null);
  assert.equal(cachedInkCover('repo',{...file,contentHash:'v2'}),null);
  launchScript({...opts,body:doc.createElement('div'),files:()=>[file,{...file,path:'2.cbz'}]})();
  assert.equal(calls.length,7);
  assert.equal(errors.length,1);
  const deny=launchScript({...opts,body:doc.createElement('div'),app:{...app,authorize:async()=>{throw Error('denied');}}});
  await new Promise(resolve=>setImmediate(resolve));
  assert.match(errors[1],/denied/);
  assert.equal(calls.length,7);
  deny();
});

test('管理页导入 JS 包，验证后才提交脚本，停用时从侧栏移除',async t=>{
  const old=globalThis.Worker;
  globalThis.Worker=class {
    handle=worker();
    postMessage(data){this.handle(data).then(data=>this.onmessage({data}));}
    terminate(){}
  };
  t.after(()=>{globalThis.Worker=old;});
  const nodes=new Map();
  const doc={createElement:()=>({
    dataset:{},children:[],events:{},setAttribute(){},showModal(){this.open=true;},
    append(...nodes){this.children.push(...nodes);},
    replaceChildren(...nodes){this.children=nodes;},
    addEventListener(k,fn){this.events[k]=fn;},
  })};
  const byId=k=>{if(!nodes.has(k))nodes.set(k,doc.createElement());return nodes.get(k);};
  const requests=[], registry={installed:{},disabled:[]};
  const manager=pluginManager({byId,document:doc,state:{repos:[]},panels:[],closeDrawers(){},
    invoke:async(cmd,{request})=>{
      assert.equal(cmd,'plugin_manager');
      requests.push(request);
      if(request.action==='install')registry.installed[request.manifest.id]=request.manifest;
      if(request.action==='toggle')registry.disabled=[request.plugin];
      return {registry,services:[],warnings:[]};
    }});
  await manager.open();
  const file=byId('pluginFile'), confirm=()=>byId('pluginBody').children[0].children[1].children[1].events.click();
  file.files=[{name:'ink-reader.js',size:source.length,text:async()=>source+'!!!'}];
  await file.events.change();
  await confirm();
  assert.equal(requests.length,1);
  assert.equal(byId('pluginNotice').className,'plugin-error');
  file.files=[{name:'ink-reader.js',size:source.length,text:async()=>source}];
  await file.events.change();
  await confirm();
  assert.equal(requests.at(-1).manifest.javascript,source);
  assert.equal(byId('pluginShortcuts').children[0].textContent,'墨页 · 漫画阅读器');
  await byId('pluginBody').children.find(n=>n.className==='plugin-card').children[0].children[2].events.click();
  assert.equal(byId('pluginShortcuts').hidden,true);
});

test('SDK 3 文本跨 UTF-8 边界续读，媒体和画廊不能读取字节',async()=>{
  const data=new TextEncoder().encode('a'.repeat(4095)+'中文😀');
  const grant={token:'only-host',entries:[{size:data.length}]};
  const invoke=async (cmd,{token,request:r})=>{
    assert.equal(cmd,'plugin_read');
    assert.equal(token,grant.token);
    return data.slice(r.offset,r.offset+r.length);
  };
  const send=worker();
  const source=readFileSync(new URL('../examples/text-reader.js',import.meta.url),'utf8');
  const {frame}=await send({...start(),source,context:{files:grant.entries}});
  for (const access of ['comic','media','gallery']) await assert.rejects(readChunk(invoke,grant,access,frame.read));
  await assert.rejects(readChunk(invoke,grant,'file',{...frame.read,length:65537}));
  const event=await readChunk(invoke,grant,'file',frame.read);
  assert.equal(event.next,4095);
  assert.equal(event.data,'a'.repeat(4095));
  assert.ok(!JSON.stringify(event).includes(grant.token));
  await send({event});
  const next=await send(action('next'));
  const end=await readChunk(invoke,grant,'file',next.frame.read);
  assert.equal(end.data,'中文😀');
  assert.equal(end.eof,true);
  assert.equal((await send({event:end})).frame.save.offset,4095);
  const raw=await readChunk(invoke,grant,'archive',{...frame.read,format:'bytes',length:1});
  assert.deepEqual(raw.data,[97]);
});

test('SDK 3 自定义组件只输出受控节点',async()=>{
  for(const [name,tag] of [['audio-player','media'],['media-wall','img']]){
    const source=readFileSync(new URL('../examples/'+name+'.js',import.meta.url),'utf8');
    assert.equal(parseScript(source).api_version,3);
    const result=await worker()({...start(),source});
    assert.equal(result.error,undefined);
    assert.ok(JSON.stringify(result.frame.ui).includes('"tag":"'+tag+'"'));
  }
  assert.throws(()=>drawTree({}, {tag:'media'}),/未授权/);
});

test('画廊同步后更新子目录，超大原图保留缩略图，仓库移除退出阅读', async()=>{
  const nodes=new Map();
  const doc={createElement:()=>({
    dataset:{},events:{},children:[],value:'',setAttribute(){},showModal(){this.open=true;},
    append(...children){this.children.push(...children);},
    replaceChildren(...children){this.children=children;},
    addEventListener(name,fn){this.events[name]=fn;}
  })};
  const byId=id=>{
    if(!nodes.has(id))nodes.set(id,doc.createElement());
    return nodes.get(id);
  };
  const [gallery]=JSON.parse(readFileSync(new URL('../src/bundled-views.json',import.meta.url)));
  const file=name=>({type:'file',path:'nested/'+name,name,ext:'jpg',size:70*1024*1024,
    availability:'local',previewType:'image/jpeg'});
  const repo=names=>({id:'a',backendId:'A',files:[{type:'folder',path:'nested',children:names.map(file)}]});
  const state={activeRepoId:'a',repos:[repo(['a.jpg'])]};
  const calls=[];
  const manager=pluginManager({state,document:doc,byId,panels:[],closeDrawers(){},
    files:items=>items[0].children,invoke:async cmd=>{
      if(cmd==='plugin_manager')return {services:[],warnings:[],bundled:[gallery],
        registry:{installed:{},disabled:[],enabled_builtins:[gallery.id]}};
      calls.push(cmd);
      return new Uint8Array([1]);
    }});
  await manager.open(gallery.id);
  const body=byId('pluginBody');
  const [picker,views]=body.children[0].children;
  picker.value='a';
  views.value='0';
  views.events.change();
  assert.equal(body.children[1].children.length,1);
  const cloud=repo(['a.jpg']);
  Object.assign(cloud.files[0].children[0],{availability:'cloud',previewType:null});
  state.repos=[cloud];
  manager.repositoriesChanged();
  const before=calls.length;
  state.repos=[structuredClone(cloud)];
  state.repos[0].files[0].children[0].contentPreview='thumbnail';
  manager.repositoriesChanged();
  assert.deepEqual(calls.slice(before),['card_thumbnail']);
  state.repos=[repo(['a.jpg','b.jpg'])];
  manager.repositoriesChanged();
  assert.equal(body.children[1].children.length,2);
  body.children[1].children[0].events.click();
  assert.match(body.children[1].children[1].textContent,/64 MiB/);
  assert.equal(calls.at(-1),'card_thumbnail');
  state.repos=[];
  manager.repositoriesChanged();
  assert.equal(byId('pluginDialog').dataset.page,'manager');
  assert.match(byId('pluginNotice').textContent,/移除/);
});

import {shelfBooks} from '../desktop-ui/builtins/library/shelf.mjs';

function shelfFiles(...paths) {
  return paths.map(path=>({path,type:'file',name:path.split('/').at(-1),ext:path.split('.').at(-1),availability:'local'}));
}

test('书架按完整目录区分同名作品，封面不混入页码，缺原件仍保留位置',()=>{
  const books=shelfBooks(shelfFiles('甲/书/第10话/1.png','甲/书/第2话/10.png','甲/书/第2话/2.png',
    '甲/书/cover.jpg','乙/书/01/01.png','相册/旅行.webp'));
  assert.equal(books.length,3);
  const comic=books.find(b=>b.path==='甲/书');
  assert.equal(comic.cover.name,'cover.jpg');
  assert.deepEqual(comic.pages.map(p=>p.file.name),['2.png','10.png','1.png']);
  assert.equal(books.find(b=>b.path==='相册').kind,'图片');
});

test('书架仅关联同目录唯一同名插图，不把歧义图片藏起来',()=>{
  const books=shelfBooks(shelfFiles('小说/第10章.md','小说/第2章.txt','小说/封面.jpg',
    '小说/第2章.png','小说/第10章.jpg','小说/第10章.png','另册/第2章.jpg','独立.txt'));
  const novel=books.find(b=>b.kind==='小说'&&b.path==='小说');
  assert.equal(novel.cover.name,'封面.jpg');
  assert.equal(novel.pages[0].art.path,'小说/第2章.png');
  assert.ok(!novel.pages[1].art);
  assert.equal(books.filter(b=>b.kind==='图片').flatMap(b=>b.pages).length,3);
  assert.ok(!books.find(b=>b.path==='独立.txt').cover);
});

import {queryShelf} from '../desktop-ui/builtins/library/library-index.mjs';

test('图片全部用作插图后可以重复筛选并再次显示',()=>{
  const file=shelfFiles('插图.png')[0];
  const pic={kind:'图片',path:'',title:'相册',meta:{},cover:file,pages:[{file,arts:[]}]};
  const text={kind:'小说',path:'书',title:'书',meta:{},pages:[{file:shelfFiles('书/1.txt')[0],arts:[file]}]};
  const marks=new Map([[pic,{}],[text,{}]]);
  const list=show=>queryShelf([pic,text],marks,{folder:'',tags:'',search:'',show},'图片');
  assert.deepEqual(list(false),[]);
  assert.deepEqual(list(false),[]);
  assert.deepEqual(list(true),[pic]);
  assert.equal(pic.cover,file);
  pic.cover=null;pic.meta.coverHidden=true;
  list(true);
  assert.equal(pic.cover,null);
});

import {archiveBlock} from '../desktop-ui/builtins/library/library.mjs';

test('漫画包独立入库，阅读前检查本机原件、阅读器和格式开关',()=>{
  const files=shelfFiles('书.cbz','书.cbr','备份.zip','照片.rar');
  files[1].availability='cloud';
  const books=shelfBooks(files);
  assert.deepEqual(books.map(b=>b.path).sort(),['书.cbr','书.cbz']);
  const local=books.find(b=>b.path==='书.cbz'), cloud=books.find(b=>b.path==='书.cbr');
  assert.match(archiveBlock(cloud,{},['cbr']),/下载/);
  assert.match(archiveBlock(local,null,[]),/启用墨页/);
  assert.match(archiveBlock(local,{},[]),/CBZ/);
  assert.equal(archiveBlock(local,{},['cbz']),'');
});

import {identify,matchBook,rule,safe,providers} from '../desktop-ui/builtins/library/media.mjs';

test('媒体目录按路径分层覆盖，年份相册不并入漫画，排除项不出现',()=>{
  const files=shelfFiles('旅行/2025/01.jpg','库/02/01.jpg','库/不显示/01.jpg','库/相册/02/01.jpg');
  const rules={'库':'漫画','库/不显示':'排除','库/相册':'相册'};
  const books=shelfBooks(files,rules);
  assert.equal(rule('库/相册/02',rules),'相册');
  assert.equal(books.length,3);
  assert.equal(books.find(b=>b.path==='旅行/2025').kind,'图片');
  assert.equal(books.find(b=>b.path==='库').kind,'漫画');
  assert.equal(books.find(b=>b.path==='库/相册/02').kind,'图片');
});

test('章节搜索叠加目录、状态、共享及私密标签；合集在新索引上重算',()=>{
  const q={folder:'书',direct:true,search:'笔名 第10章',tags:'春天,自用',all:true,status:'在读'};
  const make=paths=>{
    const books=shelfBooks(shelfFiles(...paths));
    identify(books,new Map());
    const b=books[0];b.meta={authors:['笔名'],tags:['春天']};return b;
  };
  const mark={path:'书/第2章.txt',privateTags:['自用']};
  assert.equal(matchBook(make(['书/第2章.txt']),q,mark),false);
  const b=make(['书/第2章.txt','书/第10章.txt']);
  assert.ok(matchBook(b,q,mark));assert.equal(b.hit,1);
  assert.ok(!matchBook(b,q,{...mark,done:true}));
  assert.ok(!matchBook(b,q,{path:mark.path}));
  assert.ok(matchBook(b,{...q,all:false},{path:mark.path}));
  assert.ok(!matchBook(b,{...q,folder:'书架'},mark));
});

test('同名异构文件的资料隔离且不接受外链或越界路径',()=>{
  const books=shelfBooks(shelfFiles('书/海风.txt','书/海风.cbz'));
  identify(books,new Map());
  assert.deepEqual(books.map(b=>b.side).sort(),['书/海风.cbz.media.json','书/海风.txt.media.json']);
  for(const path of ['../a','/a','x/../b','https://example.invalid','C:\\a','x//y'])assert.ok(!safe(path));
  assert.ok(safe('插图/01.jpg'));
  assert.equal(providers.length,0);
});

import {loadInk,writeInk,inkPosition,exportPosition,resolvePosition} from '../desktop-ui/builtins/library/reading.mjs';

test('Ink and shelf share the newest page in one repository without losing layout',()=>{
  let value=JSON.stringify({'["r","卷"]':{rtl:true,name:'1.jpg'}});
  const storage={getItem:()=>value,setItem:(_,s)=>{value=s;}};
  const page={file:{path:'卷/2.jpg',name:'2.jpg',contentHash:'hash'}};
  writeInk(storage,'r',page,{time:42});
  const records=loadInk(storage),book={kind:'漫画',pages:[page]};
  assert.equal(records['["r","卷"]'].rtl,true);
  assert.equal(inkPosition(records,'r',book,{}).path,page.file.path);
  assert.equal(inkPosition(records,'other',book,{}),undefined);
  assert.equal(inkPosition(records,'r',book,{time:44}),undefined);
  page.file.contentHash='changed';
  assert.equal(inkPosition(records,'r',book,{}),undefined);
});

test('personal positions survive a move and reject ambiguous IDs and mismatched versions',()=>{
  const file={path:'旧/章.txt',size:8200,contentHash:'hash'};
  const book={kind:'小说',root:'旧',shared:{id:'work'},pages:[{file}]};
  const mark={path:file.path,time:42,hash:'hash',page:2,y:12.3,privateTags:['secret'],star:true};
  const pos=exportPosition(book,mark,'device');
  assert.deepEqual(pos,{work:'work',device:'device',chapter:'章.txt',time:42,hash:'hash',page:2,scroll:12,member:null});
  file.path='新/章.txt';book.root='新';
  assert.equal(resolvePosition(book,pos),0);
  for(const change of [{work:'x'},{chapter:'../章.txt'},{page:3},{hash:'old'},{member:'x'}])
    assert.equal(resolvePosition(book,{...pos,...change}),-1);
  assert.equal(resolvePosition({...book,duplicate:true},pos),-1);
  assert.throws(()=>exportPosition(book,mark,'device'));
});

test('原生端和 Web 均保留独立阅读器，用户安装的同 ID 脚本仍可用',async()=>{
  const reader=parseScript(source);
  for(const [native,custom,expected] of [[true,false,[reader.name]],[false,false,[reader.name]],[true,true,['自定义阅读器']]]){
    const nodes=new Map();
    const doc={createElement:()=>({
      children:[],addEventListener(){},replaceChildren(...items){this.children=items;}
    })};
    const byId=id=>{if(!nodes.has(id))nodes.set(id,doc.createElement());return nodes.get(id);};
    const installed=custom?{[reader.id]:{...reader,name:'自定义阅读器'}}:{};
    const manager=pluginManager({native,byId,document:doc,state:{repos:[]},panels:[],
      invoke:async()=>({bundled:[reader],services:[],warnings:[],
        registry:{installed,enabled_builtins:[reader.id],disabled:[]}})});
    await manager.refresh();
    assert.deepEqual(byId('pluginShortcuts').children.map(n=>n.textContent),expected);
    assert.deepEqual(manager.folderActions({backendId:'A'}),[]);
  }
});

const library=JSON.parse(readFileSync(new URL('../desktop-ui/builtins/library/manifest.json',import.meta.url),'utf8'));

function nativeHost(t){
  const oldWindow=globalThis.window,oldStorage=globalThis.localStorage;
  t.after(()=>{globalThis.window=oldWindow;globalThis.localStorage=oldStorage;});
  const storage=new Map(),nodes=new Map();
  globalThis.window=new EventTarget();
  globalThis.localStorage={getItem:k=>storage.get(k),setItem:(k,v)=>storage.set(k,v)};
  const doc={defaultView:{matchMedia:()=>new EventTarget()},createElement:tag=>({
    tag,ownerDocument:doc,dataset:{},events:{},children:[],value:'',style:{},focus(){},
    classList:{toggle(){},add(){},remove(){}},setAttribute(k,v){this[k]=v;},
    append(...items){
      this.children.push(...items);
      if(tag==='select')for(const option of items)if(!this.value||option.selected)this.value=option.value;
    },
    replaceChildren(...items){this.children=items;},remove(){this.removed=true;},
    addEventListener(k,fn){this.events[k]=fn;},removeEventListener(k){delete this.events[k];},
    showModal(){this.open=true;},close(){this.open=false;this.events.close();},
    closest:()=>byId('pluginDialog'),querySelector(){},
  })};
  doc.head=doc.createElement('head');
  const byId=id=>{if(!nodes.has(id))nodes.set(id,doc.createElement('div'));return nodes.get(id);};
  return {doc,byId,storage};
}

test('第三方图片插件可独立保存任意 JSON，无需声明进度或图片名',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const oldWorker=globalThis.Worker;
  t.after(()=>{globalThis.Worker=oldWorker;});
  const save={page:5,options:{zoom:2}};
  globalThis.Worker=class {
    postMessage(){this.onmessage({data:{frame:{ui:{tag:'img',file:0},save}}});}
    terminate(){}
  };
  const file={type:'file',path:'书/1.png',name:'1.png',ext:'png',previewType:'image/png',
    availability:'local',contentHash:'hash',size:123};
  const repo={id:'one',backendId:'A',files:[file]};
  const create=doc.createElement;
  doc.createElement=tag=>tag==='select'?Object.assign(create(tag),{value:'0'}):create(tag);
  for(const app of [{id:'test.images',api_version:2},
    {id:'test.gallery',api_version:3,access:'gallery',extensions:['png']}]){
    const calls=[];
    const stop=launchScript({app,body:byId('pluginBody'),pick:Object.assign(create('select'),{value:'one'}),
      repos:()=>[repo],files:items=>items,invoke:async cmd=>{calls.push(cmd);return new Uint8Array([1]);},message(){}});
    await new Promise(resolve=>setImmediate(resolve));
    stop();
    assert.deepEqual(calls,[app.access==='gallery'?'card_thumbnail':'preview_file']);
    const records=JSON.parse(storage.get('rustsync-js-v2:'+app.id)||'{}');
    assert.deepEqual(records[JSON.stringify(['A','书'])],save);
    assert.equal(storage.has('rustsync.progress.1."A"'),false);
  }
});

test('独立墨页只在正文解码成功且来源版本仍有效时写进度',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const oldWorker=globalThis.Worker;
  t.after(()=>{globalThis.Worker=oldWorker;});
  const file={type:'file',path:'书/1.png',name:'1.png',ext:'png',previewType:'image/png',
    availability:'local',contentHash:'hash',size:123};
  const repo={id:'one',backendId:'A',name:'作品',files:[file]};
  const app={...parseScript(source),builtin:true,authorize:async()=>({formats:['图片目录'],remember:true})};
  const create=doc.createElement;
  for(const phase of ['thumbnail','decode','stale','ok']){
    const calls=[];
    doc.createElement=tag=>{
      const node=create(tag);
      if(tag==='img')node.decode=async()=>{calls.push('decode');if(phase==='decode')throw Error('解码失败');};
      return node;
    };
    globalThis.Worker=class {
      postMessage(){
        this.onmessage({data:{frame:{ui:{tag:'img',file:0,thumbnail:phase==='thumbnail'},
          progress:{index:0},save:{name:file.name}}}});
      }
      terminate(){}
    };
    const stop=launchScript({app,body:byId('pluginBody'),pick:Object.assign(doc.createElement('select'),{value:'one'}),
      singleWork:true,repos:()=>[repo],files:items=>items,invoke:async()=>new Uint8Array([1]),
      verifyFile:async selected=>{calls.push(selected.path);if(phase==='stale')throw Error('版本已变化');},message(){}});
    await new Promise(resolve=>setImmediate(resolve));
    assert.deepEqual(calls,phase==='thumbnail'?[]:phase==='decode'?['decode']:['decode',file.path]);
    assert.equal(storage.has('rustsync.progress.1."A"'),phase==='ok');
    assert.equal(storage.has('rustsync-js-v2:example.ink-reader'),phase==='ok');
    stop();
  }
});

test('图片读取失败时不保存墨页进度',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const oldWorker=globalThis.Worker;
  t.after(()=>{globalThis.Worker=oldWorker;});
  globalThis.Worker=class {
    postMessage(){
      this.onmessage({data:{frame:{ui:{tag:'div',children:[{tag:'img',file:1,title:'2.png'}]},
        progress:{index:1},save:{name:'2.png'}}}});
    }
    terminate(){}
  };
  const files=['1.png','2.png'].map((name,i)=>({type:'file',path:'书/'+name,name,ext:'png',
    previewType:'image/png',availability:'local',contentHash:'hash'+i,size:123}));
  const repo={id:'one',backendId:'A',name:'作品',files};
  const app={...parseScript(source),builtin:true,authorize:async()=>({formats:['图片目录'],remember:true})};
  const stop=launchScript({app,body:byId('pluginBody'),pick:Object.assign(doc.createElement('select'),{value:'one'}),
    singleWork:true,repos:()=>[repo],files:items=>items,invoke:async cmd=>{
      if(cmd==='preview_file')throw Error('读取失败');
      throw Error(cmd);
    },message:()=>{}});
  await new Promise(resolve=>setTimeout(resolve,20));
  assert.equal(storage.get('rustsync.progress.1."A"'),undefined);
  assert.equal(storage.get('rustsync-js-v2:example.ink-reader'),undefined);
  stop();
});

test('媒体库按仓库挂载，停用后撤销入口与样式并保留个人资料',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const scanned=[];
  const a={id:'one',backendId:'A',name:'甲',files:[{type:'folder',path:'书'},...shelfFiles('书/故事.cbz')]};
  const b={id:'two',backendId:'B',name:'乙',files:[]};
  a.files[1].availability='cloud';
  const downloads=[];
  const state={repos:[a,b],activeRepoId:a.id};
  const registry={installed:{},enabled_builtins:[],disabled:[],overrides:{B:{[library.id]:{enabled:false}}}};
  const manager=pluginManager({native:true,document:doc,byId,state,panels:[],closeDrawers(){},
    files:items=>{scanned.push(items);return items;},
    downloadFile:async(repo,file)=>{downloads.push([repo.id,file.path]);return false;},
    invoke:async(cmd,{request})=>{
      assert.equal(cmd,'plugin_manager');
      if(request.action==='set'){
        assert.equal(request.plugin,library.id);
        registry.enabled_builtins=request.enabled?[library.id]:[];
        return {patch:{enabled_builtins:registry.enabled_builtins}};
      }
      return {bundled:[library],registry,services:[],warnings:[]};
    }});
  await manager.open();
  const toggle=()=>byId('pluginBody').children.find(n=>n.className==='plugin-card').children[0].children[2].events.click();
  const side=byId('pluginShortcuts'),dialog=byId('pluginDialog');
  assert.equal(side.hidden,true);
  assert.deepEqual(manager.folderActions(a),[]);
  await toggle();
  assert.deepEqual(side.children.map(n=>n.textContent),['媒体库']);
  assert.deepEqual(manager.folderActions(a).map(a=>a.label),['作为媒体库浏览']);
  assert.deepEqual(manager.folderActions(b),[]);
  assert.deepEqual(scanned,[]);
  dialog.close();
  await manager.openFolder(library.id,a,a.files[0]);
  assert.equal(dialog.dataset.page,'extension');
  assert.equal(byId('pluginNotice').textContent,'');
  assert.equal(byId('pluginPageMenu').hidden,false);
  assert.deepEqual(scanned,[a.files]);
  const key='rustsync.shelf.1."A".library';
  assert.equal(JSON.parse(storage.get(key)).query.folder,'书');
  function find(node,predicate){
    if(predicate(node))return node;
    for(const child of node.children||[]){
      const found=find(child,predicate);
      if(found)return found;
    }
  }
  const body=byId('pluginBody');
  await find(body,n=>n.className==='poster-play').events.click();
  assert.deepEqual(downloads,[]);
  const button=find(body,n=>n.textContent==='下载到本机');
  button.isConnected=true;
  await button.events.click();
  assert.deepEqual(downloads,[[a.id,'书/故事.cbz']]);
  assert.ok(find(body,n=>n.textContent==='已加入下载队列，完成后请刷新列表'));
  dialog.close();
  assert.equal(doc.head.children[0].removed,true);
  assert.equal(byId('pluginPageMenu').hidden,true);
  await side.children[0].events.click();
  assert.equal(dialog.dataset.page,'extension');
  assert.deepEqual(scanned,[a.files,a.files]);
  dialog.close();
  const before=[...storage];
  await manager.open();
  await toggle();
  dialog.close();
  await manager.openFolder(library.id,a,a.files[0]);
  assert.equal(side.hidden,true);
  assert.deepEqual(manager.folderActions(a),[]);
  assert.equal(dialog.open,false);
  assert.deepEqual([...storage],before);
});

test('Web 和同名本地插件不能激活原生页面',async()=>{
  for(const native of [false,true]){
    const doc={createElement:()=>({addEventListener(){},replaceChildren(...items){this.children=items;}})};
    const nodes=new Map();
    const byId=id=>{if(!nodes.has(id))nodes.set(id,doc.createElement());return nodes.get(id);};
    const installed=native?{[library.id]:{...parseScript(source),id:library.id,name:'本地脚本'}}:{};
    const manager=pluginManager({native,document:doc,byId,state:{repos:[]},panels:[],
      invoke:async()=>({bundled:[library],services:[],warnings:[],
        registry:{installed,enabled_builtins:[library.id],disabled:[]}})});
    await manager.refresh();
    assert.deepEqual(manager.folderActions({backendId:'A'}),[]);
    assert.deepEqual(byId('pluginShortcuts').children.map(n=>n.textContent),native?['本地脚本']:[]);
  }
});

test('目录资料只在多部目录作品共用路径时分流，保留已存在的分类资料',()=>{
  for(const archive of [null,'cloud','local',null]){
    const files=shelfFiles('书/第1章.txt','书/media.json','书/说明.txt');
    if(archive)files.push({...shelfFiles('书/附录.cbz')[0],availability:archive});
    for(const typed of [false,true]){
      const index=new Map(files.map(f=>[f.path,f]));
      if(typed)index.set('书/小说.media.json',{});
      const books=shelfBooks(files);
      identify(books,index);
      const novel=books.find(b=>b.path==='书');
      assert.equal(novel.side,typed?'书/小说.media.json':'书/media.json');
      assert.equal(novel.fallback,undefined);
      if(archive)assert.equal(books.find(b=>b.kind==='漫画').side,'书/附录.cbz.media.json');
    }
  }
  const files=shelfFiles('书/第1章.txt','书/照片.png','书/media.json');
  const books=shelfBooks(files);
  identify(books,new Map(files.map(f=>[f.path,f])));
  assert.deepEqual(books.map(b=>b.side).sort(),['书/图片.media.json','书/小说.media.json'].sort());
  assert.ok(books.every(b=>b.fallback==='书/media.json'));
});

test('切换墨页、下载或移除漫画包时读取原有无 type 的小说资料，不进行写入',async t=>{
  const {doc,byId}=nativeHost(t);
  const reader=parseScript(source);
  const repo={id:'one',backendId:'A',name:'甲',files:[]};
  const registry={installed:{},enabled_builtins:[],disabled:[],overrides:{}};
  const calls=[];
  const manager=pluginManager({native:true,document:doc,byId,state:{repos:[repo],activeRepoId:repo.id},
    panels:[],closeDrawers(){},files:items=>items,
    invoke:async(cmd,args)=>{
      if(cmd==='plugin_manager')return {bundled:[library,reader],registry,services:[],warnings:[]};
      calls.push([cmd,args]);
      return [{data:{schemaVersion:1,title:'已有小说'},version:'v1'}];
    }});
  for(const archive of [null,'cloud','local',null])for(const enabled of [false,true]){
    repo.files=shelfFiles('书/第1章.txt','书/media.json');
    if(archive)repo.files.push({...shelfFiles('书/附录.cbz')[0],availability:archive});
    registry.enabled_builtins=enabled?[library.id,reader.id]:[library.id];
    await manager.open(library.id);
    await new Promise(resolve=>setImmediate(resolve));
    assert.deepEqual(calls.splice(0),[['media_records',{id:'A',paths:['书/media.json']}]]);
    assert.match(JSON.stringify(byId('pluginBody').children,(key,value)=>key==='ownerDocument'?undefined:value),/已有小说/);
    byId('pluginDialog').close();
  }
});

test('停留作品详情收到独立窗口进度或退出前收到内嵌墨页进度，均只发送一次',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const ink=parseScript(source);
  const repo={id:'one',backendId:'A',name:'作品',files:shelfFiles('书/1.png','书/media.json')};
  Object.assign(repo.files[0],{contentHash:'hash',previewType:'image/png'});
  const personal={id:'two',backendId:'B',name:'个人',files:[]};
  const work='aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',prefix='rustsync.shelf.1."A".';
  storage.set(prefix+'auto.'+work,'B');
  const registry={installed:{},enabled_builtins:[library.id,ink.id],disabled:[],overrides:{}};
  const writes=[];
  const manager=pluginManager({native:true,document:doc,byId,state:{repos:[repo,personal],activeRepoId:repo.id},
    panels:[],closeDrawers(){},files:items=>items,cardBlob:async()=>{throw Error('unused');},
    invoke:async(cmd,args)=>{
      if(cmd==='plugin_manager')return {bundled:[library,ink],registry,services:[],warnings:[]};
      if(cmd==='media_records')return [{data:{id:work},version:'meta'}];
      if(cmd==='reading_position'){if(args.update)writes.push(args.update.time);return {version:'old'};}
      throw Error(cmd);
    }});
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  const walk=node=>[node,...(node.children||[]).flatMap(walk)];
  for(const time of [100,200]){
    await manager.open(library.id);await tick();
    walk(byId('pluginBody')).find(n=>n.className==='poster-title').events.click();
    const progress='rustsync.progress.1."A"';
    storage.set(progress,JSON.stringify([{time,path:'书/1.png',hash:'hash',page:0}]));
    if(time===100){
      window.dispatchEvent(Object.assign(new Event('storage'),{key:progress}));
      await new Promise(resolve=>setTimeout(resolve,810));
      assert.deepEqual(writes,[100]);
    }
    byId('pluginDialog').close();
    await tick();
  }
  assert.deepEqual(writes,[100,200]);
});

test('独立窗口先写完整进度，书架未收到事件就关闭或先收到精简记录时保留滚动和已读状态',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const path='书/第1章.txt',repo={id:'one',backendId:'A',name:'作品',files:shelfFiles(path,'书/media.json')};
  Object.assign(repo.files[0],{contentHash:'hash',size:24000});
  const personal={id:'two',backendId:'B',name:'个人',files:[]};
  const work='aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',prefix='rustsync.shelf.1."A".';
  const key=prefix+JSON.stringify(['小说','书']);
  storage.set(prefix+'auto.'+work,'B');
  const registry={installed:{},enabled_builtins:[library.id],disabled:[],overrides:{}};
  const writes=[];
  const manager=pluginManager({native:true,document:doc,byId,state:{repos:[repo,personal],activeRepoId:repo.id},
    panels:[],closeDrawers(){},files:items=>items,
    invoke:async(cmd,args)=>{
      if(cmd==='plugin_manager')return {bundled:[library],registry,services:[],warnings:[]};
      if(cmd==='media_records')return [{data:{id:work},version:'meta'}];
      if(cmd==='reading_position'){if(args.update)writes.push(args.update);return {version:'old'};}
      throw Error(cmd);
    }});
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  for(const time of [100,200,300]){
    await manager.open(library.id);
    await tick();
    const full={time,path,hash:'hash',page:2,y:347+time,offset:8200,done:true,star:true,received:false};
    storage.set(key,JSON.stringify(full));
    if(time!==300)putPosition(localStorage,'A',full);
    if(time===200)window.dispatchEvent(Object.assign(new Event('storage'),{key:'rustsync.progress.1."A"'}));
    byId('pluginDialog').close();
    await tick();
    assert.deepEqual(JSON.parse(storage.get(key)),{...full,sent:time});
    assert.equal(writes.at(-1).scroll,full.y);
    assert.equal(writes.at(-1).offset,full.offset);
  }
  assert.deepEqual(writes.map(p=>p.time),[100,200,300]);
});

test('续读排队、关闭页面、异步读取期间撤销任一仓库权限都不会新写入，普通退出发送最后位置',async t=>{
  const {doc,byId,storage}=nativeHost(t);
  const repo={id:'one',backendId:'A',name:'作品',files:shelfFiles('书/第1章.txt','书/media.json')};
  repo.files[0].contentHash='hash';
  const personal={id:'two',backendId:'B',name:'个人',files:[]};
  const work='aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa',prefix='rustsync.shelf.1."A".';
  const key=prefix+JSON.stringify(['小说','书']);
  storage.set(prefix+'auto.'+work,'B');
  const registry={installed:{},enabled_builtins:[library.id],disabled:[],overrides:{}};
  let unblock;
  const calls=[];
  const manager=pluginManager({native:true,document:doc,byId,state:{repos:[repo,personal],activeRepoId:repo.id},
    panels:[],closeDrawers(){},files:items=>items,
    invoke:async(cmd,args)=>{
      if(cmd==='plugin_manager')return {bundled:[library],registry,services:[],warnings:[]};
      if(cmd==='media_records')return [{data:{id:work},version:'meta'}];
      assert.equal(cmd,'reading_position');
      assert.equal(args.sourceId,'A');
      assert.equal(args.id,'B');
      calls.push(args);
      if(!args.update)await new Promise(resolve=>{unblock=resolve;});
      return {version:'old'};
    }});
  const tick=()=>new Promise(resolve=>setImmediate(resolve));
  const dialog=byId('pluginDialog');
  for(const phase of ['queued','reading','closed','normal'])for(const id of ['A','B']){
    calls.length=0;
    registry.overrides={};
    storage.set(key,JSON.stringify({time:123,path:'书/第1章.txt',hash:'hash',page:7}));
    await manager.open(library.id);
    await tick();
    assert.deepEqual(calls,[]);
    if(phase==='reading')await new Promise(resolve=>setTimeout(resolve,810));
    if(phase==='closed'||phase==='normal'){dialog.close();await tick();}
    if(phase!=='normal'){
      registry.overrides={[id]:{[library.id]:{enabled:false}}};
      await manager.refresh();
      if(dialog.open)dialog.close();
      // Restoring access must not revive a request queued before revocation.
      registry.overrides={};
      await manager.refresh();
    }
    if(phase!=='queued'){
      assert.equal(calls.length,1);
      if(phase==='normal'&&id==='B')storage.set(key,JSON.stringify({time:456,page:9}));
      unblock();
    }
    await tick();
    assert.equal(calls.length,phase==='normal'?2:phase==='queued'?0:1);
    if(phase==='normal'){
      assert.equal(calls[1].update.page,7);
      assert.equal(calls[1].sourcePath,'书/第1章.txt');
      assert.equal(calls[1].update.chapter,'第1章.txt');
      assert.ok(!Object.hasOwn(calls[1].update,'sourcePath'));
      assert.equal(calls[1].expected,'old');
    }
    const latest=JSON.parse(storage.get(key));
    if(phase==='normal'&&id==='B')assert.deepEqual(latest,{time:456,page:9});
    else{
      assert.equal(latest.time,123);
      assert.equal(latest.sent,phase==='normal'?123:undefined);
    }
  }
});

import {builtinPage,pageCommands} from '../desktop-ui/builtin-pages.mjs';
test('内置页面只能在授权仓库调用登记命令，不能管理其他插件或伪造续读来源',async()=>{
  const entry=builtinPage({...library,builtin:true});
  const calls=[];
  let active=true;
  const invoke=pageCommands(entry,'A',()=>active,id=>id==='B',async(name,args)=>calls.push([name,args]));
  await invoke('media_record',{id:'A'});
  await invoke('reading_position',{sourceId:'A',id:'B'});
  for(const [cmd,args] of [
    ['plugin_manager',{request:{action:'set',plugin:'other'}}],
    ['plugin_open',{id:'A'}],['delete_repository',{id:'A'}],['media_record',{id:'B'}],
    ['reading_position',{sourceId:'C',id:'B'}],['reading_position',{sourceId:'A',id:'C'}],
    ['open_reading_window',{context:JSON.stringify({repo:{backendId:'B'}})}],
  ])await assert.rejects(invoke(cmd,args));
  active=false;
  await assert.rejects(invoke('media_record',{id:'A'}));
  assert.equal(calls.length,2);
});

test('独立墨页从已打包侧栏运行 QuickJS 并读取选中仓库图片',async t=>{
  const {doc,byId}=nativeHost(t);
  const old=globalThis.Worker;
  t.after(()=>{globalThis.Worker=old;});
  const base=process.env.RUSTSYNC_TEST_MINIMAL_UI
    ?pathToFileURL(process.env.RUSTSYNC_TEST_MINIMAL_UI+'/'):new URL('../desktop-ui/',import.meta.url);
  const {pluginManager}=await import(new URL('plugins.mjs',base));
  const {builtinPage}=await import(new URL('builtin-pages.mjs',base));
  if(process.env.RUSTSYNC_TEST_MINIMAL_UI)assert.equal(builtinPage({...library,builtin:true}),undefined);
  globalThis.Worker=class {
    constructor(url){
      assert.equal(url.href,new URL('assets/plugin-worker.js',base).href);
      this.handle=worker(readFileSync(url,'utf8'));
    }
    postMessage(m){this.handle(m).then(data=>this.onmessage({data}));}
    terminate(){}
  };
  const app=parseScript(source),calls=[];
  const repo={id:'one',backendId:'A',name:'甲',files:[{...shelfFiles('画集/1.png')[0],previewType:'image/png'}]};
  const manager=pluginManager({native:true,document:doc,byId,state:{repos:[repo],activeRepoId:repo.id},
    panels:[],closeDrawers(){},files:items=>items,invoke:async(cmd,args)=>{
      if(cmd==='plugin_manager'){
        if(args.request.action==='resolve')return {formats:['图片目录'],remember:false};
        return {bundled:[app],services:[],warnings:[],registry:{installed:{},enabled_builtins:[app.id],disabled:[],overrides:{}}};
      }
      calls.push([cmd,args]);
      return new Uint8Array([1]);
    }});
  await manager.refresh();
  assert.deepEqual(manager.folderActions(repo),[]);
  await byId('pluginShortcuts').children[0].events.click();
  for(let i=0;i<150&&!calls.length;i++)await new Promise(resolve=>setTimeout(resolve,10));
  assert.equal(byId('pluginNotice').textContent,'');
  assert.deepEqual(calls,[['preview_file',{id:'A',path:'画集/1.png'}]]);
  byId('pluginDialog').close();
});

test('页面获得的阅读器设置接口只可操作随包墨页及当前仓库',async()=>{
  const entry=builtinPage({...library,builtin:true});
  const repo={backendId:'A'},reader={...parseScript(source),builtin:true,enabled:true};
  const requests=[];
  const bridge=entry.bind({repo,active:()=>true,reader:()=>reader,
    load:request=>requests.push(request),options:(script,r)=>[script.id,r?.backendId]});
  assert.deepEqual(Object.keys(bridge).sort(),['invoke','reader']);
  assert.deepEqual(bridge.reader.options(true),[reader.id,'A']);
  bridge.reader.setEnabled(false,false);
  bridge.reader.setEnabled(true,'B');
  assert.deepEqual(requests,[
    {action:'set',plugin:'example.ink-reader',repo:undefined,enabled:false},
    {action:'set',plugin:'example.ink-reader',repo:'A',enabled:true},
  ]);
  assert.equal(entry.bind({repo,reader:()=>undefined}).reader,undefined);
});
