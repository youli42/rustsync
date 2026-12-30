import test from 'node:test';
import { readFile } from 'node:fs/promises';
import assert from 'node:assert/strict';
import { minimalReadingContext, readingWindowLabel, readingWindowURL, openReadingWindow } from '../desktop-ui/reading.mjs';

test('reader window context is stable and scoped to one work', () => {
  const repo = {id:'repo-id', backendId:'repo-backend', name:'Library'};
  const book = {key:'book-key', title:'A book', kind:'С˵', path:'Books/A', root:'Books/A', shared:{id:'work-id'}, pages:[
    {file:{path:'Books/A/01.txt',name:'01.txt',ext:'txt',type:'file',size:12,contentHash:'hash',availability:'local',secret:'drop-me'}, arts:[]}
  ]};
  const context = minimalReadingContext({repo, book, index:0, page:2, y:18});
  assert.equal(readingWindowLabel(repo, book), readingWindowLabel(repo, book));
  assert.notEqual(readingWindowLabel(repo, book), readingWindowLabel(repo, {...book, shared:{id:'other-work'}}));
  assert.equal(context.book.pages[0].file.secret, undefined);
  assert.equal(context.book.pages[0].file.path, 'Books/A/01.txt');
  assert.match(readingWindowURL(context), /^reading\.html\?context=/);
});

test('reader window opener reports native creation failures for embedded fallback', async () => {
  const context = minimalReadingContext({repo:{backendId:'repo'}, book:{key:'book', pages:[{file:{path:'a.txt'}}]}});
  const calls = [];
  assert.equal(await openReadingWindow(async (command, args) => { calls.push({command, args}); }, context), true);
  assert.equal(calls[0].command, 'open_reading_window');
  assert.equal(await openReadingWindow(async () => { throw Error('window unavailable'); }, context), false);
});

test('reader window keeps the existing novel marker and page command', async () => {
  const source = await readFile(new URL('../desktop-ui/reading-window.mjs', import.meta.url), 'utf8');
  assert.match(source, /book\.kind === 'С˵'/);
  assert.match(source, /invoke\('reading_page'/);
});
