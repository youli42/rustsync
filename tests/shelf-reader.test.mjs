import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { prepareWork, refreshIdentities } from '../desktop-ui/builtins/library/continuation.mjs';
import {pluginProgress,pluginResume} from '../desktop-ui/plugin-progress.mjs';
import { exportPosition, resolvePosition } from '../desktop-ui/builtins/library/reading.mjs';

const novelFile = { path: 'book/chapter.txt', size: 12000, contentHash: 'novel-v1' };
const comicFile = { path: 'comic/001.jpg', contentHash: 'comic-v1' };
const novelBook = {
  kind: '小说',
  root: 'book',
  shared: { id: 'work-1' },
  pages: [{ file: novelFile }],
};
const comicBook = {
  kind: '漫画',
  root: 'comic',
  shared: { id: 'work-2' },
  pages: [{ file: comicFile }],
};

test('novel progress keeps UTF-8 offset and scroll position in the shared format', () => {
  const mark = { path: novelFile.path, hash: novelFile.contentHash, page: 2, offset: 8197, y: 436, time: 10 };
  const exported = exportPosition(novelBook, mark, 'device-1');
  assert.equal(exported.offset, 8197);
  assert.equal(exported.scroll, 436);
  assert.equal(exported.page, 2);
  assert.equal(resolvePosition(novelBook, exported), 0);
});

test('comic progress keeps page and scroll while omitting novel-only byte offsets', () => {
  const mark = { path: comicFile.path, hash: comicFile.contentHash, page: 0, offset: 8197, y: 92, time: 11 };
  const exported = exportPosition(comicBook, mark, 'device-1');
  assert.equal('offset' in exported, false);
  assert.equal(exported.scroll, 92);
  assert.equal(resolvePosition(comicBook, exported), 0);
});

test('plugin resume accepts a validated UTF-8 offset and rejects an invalid one', () => {
  const file = { path: novelFile.path, size: novelFile.size, contentHash: novelFile.contentHash };
  const items = [{ name: 'chapter.txt', path: novelFile.path, contentHash: novelFile.contentHash }];
  const list = [{ path: novelFile.path, hash: novelFile.contentHash, offset: 4097, time: 20 }];
  assert.deepEqual(pluginResume({ file, items }, list), { index: 0, offset: 4097 });
  assert.equal(pluginProgress({ file, items }, { index: 0, offset: file.size }), undefined);
});

test('shelf reader can return to details or the library', async () => {
  const source = await readFile(new URL('../desktop-ui/builtins/library/shelf.mjs', import.meta.url), 'utf8');
  assert.match(source, /returnDetail\|\|wall/);
  assert.match(source, /returnDetail=\(\)=>detail\(b\)/);
});

import {directoryTree, homeShelves, readingState} from '../desktop-ui/builtins/library/library.mjs';
import {readerFor} from '../desktop-ui/builtins/library/reading.mjs';
import {inlineReader,readerViewport} from '../desktop-ui/builtins/library/inline-reader.mjs';
import {libraryShell} from '../desktop-ui/builtins/library/library-shell.mjs';

test('folder tree includes empty directories, inferred parents and no duplicate nodes', () => {
  const tree = directoryTree([{type:'folder',path:'库/空'}, {type:'file',path:'库/书/a.txt'},
    {type:'file',path:'库/书/b.jpg'}, {type:'folder',path:'库/书'}]);
  assert.deepEqual(tree.get(''), ['库']);
  assert.deepEqual(tree.get('库'), ['库/书','库/空']);
  assert.deepEqual(tree.get('库/空'), []);
});

test('home excludes finished works from resume, orders additions by first sight and keeps favorites', () => {
  const a={},b={},c={};
  const marks=new Map([[a,{seen:1,path:'a',star:true,time:9,done:true}],
    [b,{seen:3,path:'b',time:1}],[c,{seen:2,path:'c',time:2}]]);
  assert.deepEqual(homeShelves([a,b,c],marks),[
    ['继续阅读',[c,b]],['最近添加',[b,c,a]],['收藏',[a]]
  ]);
});

test('details and home use the same version-aware position and format units', () => {
  const mark={path:novelFile.path,hash:novelFile.contentHash,page:1,y:30,offset:4321};
  const state=readingState(novelBook,mark);
  assert.deepEqual(state.start,{index:0,page:1,y:30,offset:4321});
  assert.match(state.label,/第 2 \/ 3 页/);
  assert.deepEqual(readingState(novelBook,{...mark,hash:'old'}).start,{index:0,page:0,y:0,offset:undefined});
  const archive={kind:'漫画',pages:[{file:comicFile,archive:true}]};
  const position={path:comicFile.path,hash:comicFile.contentHash,member:'p002.png'};
  assert.match(readingState(archive,position).label,/p002.png/);
  assert.equal(readingState(archive,position).value,undefined);
  assert.equal(readingState(comicBook,{...position,done:true}).value,1);
  assert.equal(readerFor(archive.pages[0]),'ink');
  for(const ext of ['txt','md'])assert.equal(readerFor({file:{ext}}),'text');
  assert.equal(readerFor({file:{ext:'jpg'}}),'image');
});

function element(){
  const classes=new Set();
  return Object.assign(new EventTarget(),{
    children:[],append(...items){this.children.push(...items);},
    focus(){this.focused=true;},setAttribute(name,value){this[name]=value;},
    classList:{add:name=>classes.add(name),remove:name=>classes.delete(name),
      contains:name=>classes.has(name),toggle:(name,active)=>active?classes.add(name):classes.delete(name)},
    style:{setProperty(name,value){this[name]=value;},removeProperty(name){delete this[name];}}
  });
}

test('library layout retains the view on rotation and consumes back only for an overlay',()=>{
  const media=Object.assign(new EventTarget(),{matches:false});
  const body=element(),menu=element(),pick=element();
  body.ownerDocument={defaultView:{matchMedia:()=>media}};
  const shell=libraryShell({body,menu,pick,folders:new Map([['',[]]]),collections:[],el:element,btn:element});
  const main=shell.render({folder:''},'首页');
  const [,nav]=body.children[0].children;
  assert.equal(nav.hidden,false);
  menu.dispatchEvent(new Event('click'));
  assert.equal(nav.hidden,true);
  media.matches=true;
  media.dispatchEvent(new Event('change'));
  menu.dispatchEvent(new Event('click'));
  assert.equal(main.inert,true);
  assert.equal(pick.focused,true);
  assert.equal(shell.dismiss(),true);
  assert.equal(main.inert,false);
  assert.equal(shell.dismiss(),false);
  menu.dispatchEvent(new Event('click'));
  media.matches=false;
  media.dispatchEvent(new Event('change'));
  assert.equal(main.inert,false);
  assert.equal(nav.hidden,true);
  assert.equal(body.children[0].children[2],main);
  shell.stop();
  assert.equal(menu.hidden,true);
});

test('mobile viewport restores the text anchor and cancels pending work when leaving',()=>{
  const dialog=element(),body=element(),win=new EventTarget();
  let frame,restored;
  Object.assign(win,{innerHeight:840,requestAnimationFrame(fn){frame=fn;return 1;},cancelAnimationFrame(){frame=null;}});
  body.ownerDocument={defaultView:win};
  body.closest=()=>dialog;
  body.isConnected=true;
  const viewport=readerViewport(body);
  viewport.anchor={capture:()=>4321,restore:value=>{restored=value;}};
  assert.equal(dialog.classList.contains('shelf-reader'),true);
  win.innerHeight=390;
  win.dispatchEvent(new Event('orientationchange'));
  frame();
  assert.equal(restored,4321);
  assert.equal(dialog.style['--reader-vh'],'390px');
  win.dispatchEvent(new Event('resize'));
  viewport.stop();
  assert.equal(frame,null);
  assert.equal(viewport.signal.aborted,true);
  assert.equal(dialog.classList.contains('shelf-reader'),false);
  win.dispatchEvent(new Event('resize'));
  assert.equal(frame,null);
});

test('leaving an inline chapter before it loads cannot overwrite progress',async()=>{
  const controller=new AbortController();
  const body=element(),calls=[];
  let resolvePage;
  const show=inlineReader({
    body,el:element,btn:element,row:element,
    readPage:()=>new Promise(resolve=>{resolvePage=resolve;})
  });
  const pending=show({
    viewport:{signal:controller.signal},book:novelBook,index:0,page:0,novel:true,
    onPosition:p=>calls.push(p)
  });
  controller.abort();
  resolvePage({content:'旧章节',start:0,truncated:false});
  await pending;
  assert.deepEqual(calls,[]);
});

const workId='aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa';
const freshId='bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb';
const repoForSync={backendId:'media'};

test('enabling continuation creates minimal metadata without publishing a draft',async()=>{
  const book={kind:'小说',side:'a.txt.media.json',meta:{id:workId}};
  const mark={draft:{id:workId,title:'private'},basePath:book.side,baseVersion:null,privateTags:['secret']};
  const ids=[workId.toUpperCase(),freshId];
  const patch=await prepareWork({book,books:[book],mark,repo:repoForSync,generate:()=>ids.shift(),
    invoke:async(command,args)=>{
      assert.equal(command,'prepare_reading');
      assert.deepEqual(args,{id:'media',path:book.side,kind:'小说',expected:null,newId:freshId,duplicate:null});
      return {version:'1',data:{id:freshId}};
    }});
  assert.deepEqual(patch,{draft:{title:'private',id:freshId},baseVersion:'1',sent:null});
  assert.equal(mark.draft.id,workId);
});

test('split only the selected duplicate and keep stale drafts stale',async()=>{
  const books=['a','b','c'].map((p,i)=>({side:p+'/media.json',version:'v',kind:'图片',
    shared:{id:i?workId:workId.toUpperCase()},meta:{id:p}}));
  refreshIdentities(books);
  assert.ok(books.every(b=>b.duplicate));
  const book=books[1];
  const patch=await prepareWork({book,books,repo:repoForSync,generate:()=>freshId,
    mark:{draft:{title:'draft'},baseVersion:'old',basePath:book.side},
    invoke:async(command,args)=>{
      assert.equal(command,'prepare_reading');
      assert.equal(args.duplicate,books[0].side);
      assert.equal(args.expected,'v');
      return {version:'new',data:{id:freshId}};
    }});
  assert.deepEqual(patch,{sent:null});
  assert.deepEqual(books.map(b=>b.duplicate),[true,false,true]);
  assert.deepEqual(books.map(b=>b.shared.id),[workId.toUpperCase(),freshId,workId]);
});

test('existing identity is read only and changes block activation',async()=>{
  const book={side:'media.json',version:'v',shared:{id:workId}};
  const args={book,books:[book],mark:{},repo:repoForSync,invoke:async command=>{
    assert.equal(command,'media_record');
    return {version:'v',data:{id:workId}};
  }};
  assert.equal(await prepareWork(args),null);
  book.version='old';
  await assert.rejects(prepareWork(args),/刷新/);
  book.shared={id:'legacy'};
  await assert.rejects(prepareWork({...args,generate:()=>freshId,invoke:async()=>{throw Error('locked')}}),/locked/);
  assert.deepEqual(book.shared,{id:'legacy'});
});

test('shelf batches local metadata and isolates errors, cancellation and fallback kinds',async()=>{
  const {loadShelfMetadata}=await import('../desktop-ui/builtins/library/shelf.mjs');
  const books=Array.from({length:33},(_,i)=>({side:i+'.media.json',kind:'小说'}));
  books[1].fallback='series/media.json';
  const index=new Map(books.map(b=>[b.fallback||b.side,{availability:'local'}]));
  index.get(books[2].side).availability='online';
  const calls=[],applied=[];
  const invoke=async(cmd,{id,paths})=>{
    assert.equal(cmd,'media_records');
    assert.equal(id,'repo');
    calls.push(paths);
    return paths.map(path=>path==='3.media.json'?{error:'broken'}:{version:path,data:{type:'小说'}});
  };
  await loadShelfMetadata(books,index,'repo',invoke,()=>true,b=>applied.push(b));
  assert.deepEqual(calls.map(c=>c.length),[15,16,1]);
  assert.equal(applied.length,31);
  assert.equal(books[1].side,'series/media.json');
  assert.equal(books[1].version,'series/media.json');
  assert.match(books[2].error,/下载/);
  assert.match(books[3].error,/broken/);
  let active=true;
  await loadShelfMetadata(books,index,'repo',async(...args)=>{
    active=false;
    return invoke(...args);
  },()=>active,()=>assert.fail('closed shelf must discard the reply'));
  assert.equal(calls.length,4);
});
