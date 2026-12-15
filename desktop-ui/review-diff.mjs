// Group edits in source coordinates. Display and comparison use different
// strings so that ignoring whitespace never alters the source shown to users.
function lines(text) {
  if (!text) return [];
  const values = text.split('\n', 100002);
  if (values.at(-1) === '') values.pop();
  if (values.length > 100000) throw new Error('超过 10 万行，无法完整比较，请导出后查看。');
  return values;
}

export function compareText(diffArrays, left, right, ignoreSpace = false) {
  const a = lines(left), b = lines(right);
  const keys = (values, text) => values.map((line, i) => {
    const key = ignoreSpace ? line.replace(/\s+/g, '') : line;
    return i === values.length - 1 && !text.endsWith('\n') ? key : key + '\n';
  });
  const changes = diffArrays(keys(a,left), keys(b,right), { timeout: 350, maxEditLength: 4000 });
  if (!changes) throw new Error('变化过多，无法在限定时间内完成比较。可导出版本后比较。');
  const groups = [];
  let i = 0, j = 0, plus = 0, minus = 0;
  for (const change of changes) {
    const edit = !!(change.added || change.removed);
    if (!groups.length || groups.at(-1).edit !== edit) {
      groups.push({ edit, i, j, old: 0, next: 0 });
    }
    const group = groups.at(-1);
    if (!change.added) { i += change.count; group.old += change.count; }
    if (!change.removed) { j += change.count; group.next += change.count; }
    if (change.removed) minus += change.count;
    if (change.added) plus += change.count;
  }
  // Expose end-of-line-only edits, including a missing final newline.
  const mixed = /(^|[^\r])\n/.test(left) || /(^|[^\r])\n/.test(right);
  for (const [values, text] of [[a,left], [b,right]]) {
    if (values.length && !text.endsWith('\n')) values[values.length-1] += '  ⟨无末尾换行⟩';
    for (let k = 0; k < values.length; k++) {
      if (values[k].endsWith('\r')) values[k] = values[k].slice(0,-1) + (mixed ? ' ␍' : '');
    }
  }
  return { a, b, groups, plus, minus };
}

export function displayRows(model, split, expanded) {
  const rows = [], jumps = [];
  for (const g of model.groups) {
    if (g.edit) jumps.push(rows.length);
    const count = g.edit && !split ? g.old + g.next : Math.max(g.old,g.next);
    for (let k = 0; k < count; k++) {
      if (!g.edit && count > 10 && k === 3 && !expanded.has(g)) {
        rows.push({ fold: g });
        k = count - 4;
        continue;
      }
      const n = g.edit && !split ? k - g.old : k;
      rows.push({
        edit: g.edit,
        i: k < g.old ? g.i + k : null,
        j: n >= 0 && n < g.next ? g.j + n : null,
        peerA: n >= 0 && n < g.old ? g.i + n : null,
        peerB: k < g.next ? g.j + k : null,
      });
    }
  }
  return { rows, jumps };
}

export function highlight(text, peer) {
  if (!peer || text.length + peer.length > 8192) return [text];
  const chars = Array.from(text), other = Array.from(peer);
  let start = 0, end = 0;
  const max = Math.min(chars.length, other.length);
  while (start < max && chars[start] === other[start]) start++;
  while (start + end < max && chars.at(-1-end) === other.at(-1-end)) end++;
  return [chars.slice(0,start).join(''), chars.slice(start,chars.length-end).join(''), chars.slice(chars.length-end).join('')];
}
