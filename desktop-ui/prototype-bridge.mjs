export function parseAttribute(source, event, element) {
  return source.split(';').map((part) => {
    const match = /^\s*([a-zA-Z][\w.]*)\((.*)\)\s*$/.exec(part);
    if (!match) throw new Error(`Unsupported prototype action: ${part}`);
    const [, name, argumentsText] = match;
    const args = argumentsText === '' ? [] : argumentsText.split(',').map((argument) => {
      const value = argument.trim();
      if (value === 'event') return event;
      if (value === 'this.value') return element.value;
      if (value === 'this.checked') return element.checked;
      if (value === 'true' || value === 'false') return value === 'true';
      if (/^\d+$/.test(value)) return Number(value);
      if (/^'[^']*'$/.test(value)) return value.slice(1, -1);
      throw new Error(`Unsupported prototype argument: ${value}`);
    });
    return { name, args };
  });
}

const IMAGE_PREVIEWS = new Map([
  ['png', 'image/png'], ['jpg', 'image/jpeg'], ['jpeg', 'image/jpeg'],
  ['gif', 'image/gif'], ['webp', 'image/webp'], ['bmp', 'image/bmp'],
  ['avif', 'image/avif'], ['ico', 'image/x-icon'],
]);

function dateLabel(ms) {
  if (ms == null || !Number.isFinite(ms)) return undefined;
  const date = new Date(ms);
  return Number.isNaN(date.valueOf()) ? undefined : date.toLocaleString();
}

export function indexTree(records, repoId, identify, expanded, { localId, publisherId, directoryPaths = [] } = {}) {
  const root = { children: [] };
  const folders = new Map();
  function directory(parts) {
    let parent = root;
    let path = '';
    for (const part of parts) {
      path = path ? path + '/' + part : part;
      if (!folders.has(path)) {
        const id = identify(repoId, 'dir:' + path);
        const folder = { id, name: part, path, type: 'folder', children: [], expanded: expanded.has(id), devices: [] };
        folders.set(path, folder);
        parent.children.push(folder);
      }
      parent = folders.get(path);
    }
    return parent;
  }
  for (const path of directoryPaths) directory(path.split('/'));
  for (const record of records) {
    const parts = record.path.split('/');
    const name = parts.pop();
    const parent = directory(parts);
    const local = Boolean(record.local);
    const ext = name.includes('.') ? name.split('.').at(-1).toLowerCase() : '';
    const previewType = IMAGE_PREVIEWS.get(ext);
    const modified = dateLabel(record.modified_ms);
    const created = dateLabel(record.created_ms);
    parent.children.push({
      id: identify(repoId, `file:${record.path}`), name, path: record.path, type: 'file',
      ext, size: record.size, contentHash: record.content_hash, modified,
      meta: { ...(created ? { '创建时间': created } : {}), ...(record.dimensions ? { '图片分辨率': record.dimensions.join(' × ') } : {}) },
      receiving: Boolean(record.receiving), hasPreview: Boolean(record.has_preview),
      previewType: local && record.size <= 64 * 1024 * 1024 ? previewType : record.has_preview ? 'image/jpeg' : undefined,
      previewAfterDownload: !local && !record.has_preview && Boolean(previewType),
      availability: local ? 'local' : 'cloud', alwaysOffline: record.pinned, expiresMs: record.expires_ms,
      devices: [...new Set([
        ...(local && localId ? [localId] : []),
        ...(record.holders ?? (publisherId ? [publisherId] : [])),
      ])],
    });
  }
  for (const folder of [...folders.values()].reverse()) {
    folder.filesCount = folder.children.reduce((sum, item) => sum + (item.filesCount ?? 1), 0);
    folder.totalSize = folder.children.reduce((sum, item) => sum + (item.totalSize ?? item.size ?? 0), 0);
    folder.localCount = folder.children.reduce((sum, item) => sum + (item.localCount ?? Number(item.availability === 'local')), 0);
    // Only count devices that hold every file under the folder.
    const populated = folder.children.filter(item => item.filesCount !== 0);
    folder.devices = (populated[0]?.devices ?? []).filter(id => populated.every(item => item.devices.includes(id)));
    folder.alwaysOffline = folder.children.length > 0 && folder.children.every(item => item.alwaysOffline);
    const deadlines = folder.children.map(item => item.expiresMs).filter(Number.isFinite);
    folder.expiresMs = deadlines.length ? Math.min(...deadlines) : undefined;
  }
  return root.children;
}
