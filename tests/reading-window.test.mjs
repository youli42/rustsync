import test from 'node:test';
import { readFile } from 'node:fs/promises';
import assert from 'node:assert/strict';
import { minimalReadingContext, readingWindowLabel, openReadingWindow } from '../desktop-ui/reading.mjs';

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
  assert.equal(await openReadingWindow(async () => { throw Error('window unavailable'); }, context), false);
});

test('reader window keeps the existing novel marker and page command', async () => {
  const source = await readFile(new URL('../desktop-ui/reading-window.mjs', import.meta.url), 'utf8');
  assert.match(source, /book\.kind === '小说'/);
  assert.match(source, /invoke\('reading_page'/);
});

import { comicBooks } from '../desktop-ui/comic-wall.mjs';

test('comic wall groups folders, honors exclusions and keeps archives distinct', () => {
  const files=['A/10.jpg','A/2.png','A/cover.jpg','A.cbz','B.zip','C/1.webp','C/private.zip','text.txt']
    .map(path=>({path,name:path.split('/').at(-1),ext:path.split('.').at(-1),type:'file',availability:'local'}));
  const books=comicBooks(files,['图片目录','cbz','zip'],{'C':'排除'});
  assert.deepEqual(books.map(b=>b.path).sort(),['A','A.cbz','B.zip']);
  assert.deepEqual(books.find(b=>b.path==='A').pages.map(p=>p.file.name),['2.png','10.jpg']);
  assert.equal(books.find(b=>b.path==='A.cbz').cover.name,'cover.jpg');
  assert.deepEqual(comicBooks(files,['cbz'],{}).map(b=>b.path),['A.cbz']);
});

test('empty walls can open independently of individual works, without manifest URLs',async()=>{
  const context=minimalReadingContext({mode:'wall',repo:{backendId:'repo'},book:{key:'comic-wall',pages:[]}});
  assert.equal(await openReadingWindow(async(_,args)=>{
    assert.match(args.label,/^reader-wall-/);
    assert.equal(args.url,undefined);
    assert.equal(JSON.parse(args.context).mode,'wall');
  },context),true);
});

import { bindComicTaps } from '../desktop-ui/reading.mjs';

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
