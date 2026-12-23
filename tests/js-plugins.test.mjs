import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {runInNewContext} from 'node:vm';
import {readChunk,parseScript,drawTree,checkScript,launchScript} from '../desktop-ui/js-plugin.mjs';
import {pluginManager} from '../desktop-ui/plugins.mjs';

const bundle = readFileSync(new URL('../desktop-ui/assets/plugin-worker.js',import.meta.url),'utf8');
const source = readFileSync(new URL('../examples/ink-reader.js',import.meta.url),'utf8');

// Run the shipping browser bundle, including QuickJS WASM, with no Node globals.
function worker() {
  let response;
  const self={postMessage:data=>{response=structuredClone(data);},location:{href:'https://localhost/assets/plugin-worker.js'}};
  Object.assign(self,{self,location:self.location,importScripts(){},performance,TextDecoder,TextEncoder,atob,console,crypto:globalThis.crypto,setTimeout,clearTimeout});
  runInNewContext(bundle,self,{codeGeneration:{strings:false,wasm:true}});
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
