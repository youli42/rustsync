export const parent=p=>p.slice(0,Math.max(0,p.lastIndexOf('/')));
export const inside=(p,root)=>!root||p===root||p.startsWith(root+'/');
export const join=(root,name)=>root?root+'/'+name:name;
export const safe=p=>typeof p==='string'&&p&&!/[:\\\0]/.test(p)&&p.split('/').every(x=>x&&x!=='.'&&x!=='..');
