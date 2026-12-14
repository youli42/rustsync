import test from 'node:test';
import assert from 'node:assert/strict';
import { diffArrays } from 'diff';
import { compareText, displayRows, highlight } from '../desktop-ui/review-diff.mjs';

test('并排与统一比较保持原始行号，区分插入和删除', () => {
  const diff = compareText(diffArrays,'1\n2\n3\n4\n','1\n二\n新\n3\n');
  assert.deepEqual([diff.plus,diff.minus],[2,2]);
  const split = displayRows(diff,true,new Set());
  assert.deepEqual(split.rows.map(r=>[r.i,r.j]),[[0,0],[1,1],[null,2],[2,3],[3,null]]);
  assert.deepEqual(split.jumps,[1,4]);
  assert.deepEqual(displayRows(diff,false,new Set()).rows.map(r=>[r.i,r.j]),
    [[0,0],[1,null],[null,1],[null,2],[2,3],[3,null]]);
  assert.deepEqual(highlight('前😀后','前😁后'),['前','😀','后']);
});

test('空文件、末尾换行和忽略空白', () => {
  assert.equal(compareText(diffArrays,'','\n').plus,1);
  assert.equal(compareText(diffArrays,'a','a\n').minus,1);
  assert.equal(compareText(diffArrays,'a\r\n','a\n').minus,1);
  const spaces = compareText(diffArrays,' a + b\n','a+b\n',true);
  assert.equal(spaces.minus,0);
  assert.equal(spaces.a[0],' a + b');
  assert.equal(spaces.b[0],'a+b');
});

test('展开折叠区后重算跳转位置，超限时不生成部分差异', () => {
  const body='same\n'.repeat(50);
  const diff=compareText(diffArrays,body+'a',body+'b');
  assert.deepEqual(displayRows(diff,true,new Set()).jumps,[7]);
  assert.deepEqual(displayRows(diff,true,new Set(diff.groups)).jumps,[50]);
  assert.throws(()=>compareText(diffArrays,'\n'.repeat(100001),''),/10 万/);
  assert.throws(()=>compareText(()=>undefined,'a','b'),/变化过多/);
});
