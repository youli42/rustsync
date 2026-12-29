export const parent=p=>p.slice(0,Math.max(0,p.lastIndexOf('/')));
export const inside=(p,root)=>!root||p===root||p.startsWith(root+'/');
export const join=(root,name)=>root?root+'/'+name:name;
export const safe=p=>typeof p==='string'&&p&&!/[:\\\0]/.test(p)&&p.split('/').every(x=>x&&x!=='.'&&x!=='..');
export const split=s=>s.split(/[,，、]/).map(x=>x.trim()).filter(Boolean);
export const words=a=>Array.isArray(a)?a.filter(s=>typeof s==='string'):[];
export const lower=s=>String(s).toLocaleLowerCase();
export function rule(folder,rules){
  for(;;){
    if(Object.hasOwn(rules,folder))return rules[folder];
    if(!folder)return '自动';
    folder=parent(folder);
  }
}
export function identify(books,files){
  for(const b of books){
    const single=b.pages[0].archive||b.path===b.pages[0].file.path;
    b.root=single?parent(b.path):b.path;
    b.base=b.title;
    b.original=b.cover;
    b.pages.forEach(p=>p.original=p.art);
    b.single=single;
    b.modified=b.pages.reduce((time,p)=>Math.max(time,p.file.modifiedMs||0),0);
  }
  const counts=new Map();
  for(const b of books) counts.set(b.root,(counts.get(b.root)||0)+1);
  for(const b of books){
    const mixed=counts.get(b.root)>1;
    const directoryFile=join(b.root,'media.json');
    const typedFile=join(b.root,b.kind+'.media.json');
    b.side=b.single?b.path+'.media.json':mixed||files.has(typedFile)?typedFile:directoryFile;
    if(!b.single&&mixed&&!files.has(typedFile)&&files.has(directoryFile))b.fallback=directoryFile;
  }
}
export function matchBook(b,q,mark){
  const m=b.meta;
  const tags=[...words(m.tags),...words(mark.privateTags)];
  const selected=split(q.tags);
  const status=!mark.path?'未读':mark.done?'已读':'在读';
  if(q.status && q.status!==status)return false;
  if(selected.length&&!selected[q.all?'every':'some'](tag=>tags.some(t=>lower(t)===lower(tag))))return false;
  const scope=b.single?parent(b.path):b.path;
  if(q.direct?!b.pages.some(p=>parent(p.file.path)===q.folder):!inside(scope,q.folder)&&!b.pages.some(p=>inside(p.file.path,q.folder)))return false;
  const terms=lower(q.search).trim().split(/\s+/).filter(Boolean);
  const common=lower([b.title,b.path,...words(m.authors),...words(m.aliases),...tags].join(' '));
  const missing=terms.filter(t=>!common.includes(t));
  const nested=!inside(scope,q.folder);
  b.hit=missing.length||nested?b.pages.findIndex(p=>(q.direct?parent(p.file.path)===q.folder:inside(p.file.path,q.folder))&&missing.every(t=>lower(p.file.path).includes(t))):-1;
  return (!missing.length&&!nested)||b.hit>=0;
}

// No online providers are registered. Future adapters only receive explicitly selected fields.
/** @typedef {{id:string, lookup:(request:{title:string,identifier?:string},signal:AbortSignal)=>Promise<Array<{fields:object,source:string,fetchedAt:string}>>}} MetadataProvider */
/** @type {readonly MetadataProvider[]} */
export const providers=Object.freeze([]);
