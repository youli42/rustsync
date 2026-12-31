// Host-side integration for the shipped Ink script. Its JS still runs in QuickJS.
const coversKey='rustsync.ink.covers.1';
const coverKey=(repoId,file)=>JSON.stringify([repoId,file.path,file.contentHash]);
function inkCovers(){
  const entries=JSON.parse(localStorage.getItem(coversKey)||'[]');
  return Array.isArray(entries)?entries:[];
}
export function cachedInkCover(repoId,file){
  if(!file?.contentHash)return null;
  try {
    const key=coverKey(repoId,file);
    const encoded=inkCovers().find(entry=>entry.key===key)?.jpeg;
    if(encoded)return new Blob([Uint8Array.from(atob(encoded),ch=>ch.charCodeAt(0))],{type:'image/jpeg'});
  } catch {}
  return null;
}
// The shelf itself never opens an archive. Reuse the reader's active grant
// and request only a host-generated JPEG of the first naturally sorted page.
async function cacheInkCover(invoke,repoId,file,opened,isCurrent){
  try {
    const key=coverKey(repoId,file);
    if(!file.contentHash||!opened.entries.length||inkCovers().some(entry=>entry.key===key))return;
    const order=new Intl.Collator('zh-CN',{numeric:true});
    const index=opened.entries.reduce((best,item,i,all)=>order.compare(item.name,all[best].name)<0?i:best,0);
    const bytes=new Uint8Array(await invoke('plugin_read',{token:opened.token,request:{kind:'page',index,thumbnail:true}}));
    if(!isCurrent()||bytes.length>256*1024||bytes[0]!==255||bytes[1]!==216||bytes[2]!==255)return;
    let binary='';
    for(let i=0;i<bytes.length;i+=8192)binary+=String.fromCharCode(...bytes.subarray(i,i+8192));
    const entries=inkCovers().filter(entry=>entry.key!==key);
    entries.unshift({key,jpeg:btoa(binary)});
    while(entries.length>12||JSON.stringify(entries).length>1024*1024)entries.pop();
    localStorage.setItem(coversKey,JSON.stringify(entries));
  } catch {} // Thumbnail failures must not interrupt reading.
}

function mount(stage,dispatch){
  let menuHidden=true, readingPages=false;
  bindComicTaps(stage,zone=>{
    if(zone==='menu'){
      menuHidden=!menuHidden;
      stage.classList.toggle('immersive',menuHidden);
    }else dispatch({type:'action',id:zone});
  },()=>readingPages);
  stage.addEventListener('keydown',e=>{
    if(e.key==='Escape' && readingPages){
      menuHidden=false;
      stage.classList.remove('immersive');
    }
  });
  return {
    reset(){
      readingPages=false;
      stage.classList?.remove('immersive');
    },
    paint(ui,tree){
      // Ink's third row is either the page spread or the thumbnail grid.
      readingPages=ui.children?.[2]?.children?.[0]?.tag==='img';
      if(readingPages && tree.children?.[2])tree.children[2].className='ink-pages';
      stage.classList?.toggle('immersive',readingPages && menuHidden);
    }
  };
}

export const inkReader={
  mount,
  acceptsSelection:app=>app.api_version===3 && app.access==='comic',
  cacheCover:cacheInkCover,
  forget(){try{localStorage.removeItem(coversKey);}catch{}},
  record(saved,settings,file,items){
    if(!saved?.name || settings.remember===false)return saved;
    const source=file||items.find(f=>f.name===saved.name);
    return source?{...saved,readAt:Date.now(),revision:source.contentHash}:saved;
  },
};

// Use the visible reading viewport, including letterboxing, even for a zoomed page.
export function bindComicTaps(stage, action, enabled=()=>true) {
  let down;
  stage.addEventListener('pointerdown', e=>{
    down=e.isPrimary===false ? false : {x:e.clientX,y:e.clientY};
  });
  stage.addEventListener('pointercancel',()=>{down=false;});
  stage.addEventListener('click', e=>{
    if(!enabled() || e.button!==0 || e.target.closest('button,input,select,a,textarea'))return;
    // Capture the old image's click before the plug-in can advance a second time.
    e.stopPropagation();
    const start=down;
    down=undefined;
    if(start===false || (start && Math.hypot(e.clientX-start.x,e.clientY-start.y)>10))return;
    const x=e.clientX-stage.getBoundingClientRect().left-stage.clientLeft;
    const width=stage.clientWidth;
    if(x<0 || x>=width)return;
    action(x<width/3?'left':x>=width*2/3?'right':'menu');
  },true);
}
