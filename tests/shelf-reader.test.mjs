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
