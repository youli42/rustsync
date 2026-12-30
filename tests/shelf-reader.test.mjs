import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { exportPosition, pluginProgress, pluginResume, resolvePosition } from '../desktop-ui/reading.mjs';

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

test('Android shelf reader owns a full-screen mode and rotation recovery hook', async () => {
  const source = await readFile(new URL('../desktop-ui/shelf.mjs', import.meta.url), 'utf8');
  assert.match(source, /dialog\.classList\.add\('shelf-reader'\)/);
  assert.match(source, /orientationchange/);
  assert.match(source, /returnDetail\|\|wall/);
  assert.match(source, /returnDetail=\(\)=>detail\(b\)/);
  assert.match(source, /readerAnchor\?\.restore/);
});

import {directoryTree, homeShelves, readingState} from '../desktop-ui/library.mjs';
import {readerFor} from '../desktop-ui/reading.mjs';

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
