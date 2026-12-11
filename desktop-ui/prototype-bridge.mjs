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

export function indexTree(records, repoId, identify, expanded, published = false, deviceName = '本机', publisherName = '发布端') {
  const root = { children: [] };
  const folders = new Map();
  for (const record of records) {
    const parts = record.path.split('/');
    const name = parts.pop();
    let parent = root;
    let path = '';
    for (const part of parts) {
      path = path ? `${path}/${part}` : part;
      if (!folders.has(path)) {
        const id = identify(repoId, `dir:${path}`);
        const folder = { id, name: part, type: 'folder', children: [], expanded: expanded.has(id), devices: [] };
        folders.set(path, folder);
        parent.children.push(folder);
      }
      parent = folders.get(path);
    }
    const local = record.local || published;
    parent.children.push({
      id: identify(repoId, `file:${record.path}`), name, path: record.path, type: 'file',
      ext: name.includes('.') ? name.split('.').at(-1).toLowerCase() : '',
      size: record.size, hasPreview: record.has_preview && !published, availability: local ? 'local' : 'cloud',
      devices: published ? [deviceName] : local ? [deviceName, publisherName] : [publisherName],
    });
  }
  return root.children;
}
