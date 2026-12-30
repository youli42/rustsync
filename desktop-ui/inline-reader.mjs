import {bindComicTaps,textAnchor} from './reading.mjs';

// The mobile reader and desktop fallback share one viewport per page.
// Disposing it also invalidates outstanding reads and scheduled scroll restores.
export function readerViewport(body){
  const dialog=body.closest('dialog');
  const window=body.ownerDocument.defaultView;
  const controller=new AbortController();
  const {signal}=controller;
  const options={signal,passive:true};
  const viewport={signal,anchor:null,flip:null,stop};
  let touch,frame;
  dialog.classList.add('shelf-reader');
  function measure(){
    const height=window.visualViewport?.height||window.innerHeight;
    if(height)dialog.style.setProperty('--reader-vh',Math.round(height)+'px');
  }
  function resize(){
    const {anchor}=viewport;
    const y=body.scrollTop,offset=anchor?.capture();
    measure();
    window.cancelAnimationFrame(frame);
    frame=window.requestAnimationFrame(()=>{
      if(!body.isConnected||viewport.anchor!==anchor)return;
      body.scrollTop=y;
      if(offset!=null)anchor.restore(offset);
    });
  }
  measure();
  window.addEventListener('resize',resize,options);
  window.addEventListener('orientationchange',resize,options);
  window.visualViewport?.addEventListener('resize',resize,options);
  dialog.addEventListener('keydown',event=>{
    if(!viewport.flip||event.target.tagName==='SELECT'||event.altKey||event.ctrlKey||event.metaKey)return;
    if(event.key==='ArrowRight'||event.key==='ArrowLeft'){
      event.preventDefault();
      viewport.flip(event.key==='ArrowRight');
    }
  },{signal});
  body.addEventListener('touchstart',e=>{touch=e.touches.length===1?e.touches[0]:null;},options);
  body.addEventListener('touchend',e=>{
    if(!touch||!viewport.flip||e.target.tagName==='SELECT')return;
    const dx=e.changedTouches[0].clientX-touch.clientX;
    const dy=e.changedTouches[0].clientY-touch.clientY;
    touch=null;
    if(Math.abs(dx)>60&&Math.abs(dx)>Math.abs(dy)*2)viewport.flip(dx<0);
  },options);
  function stop(){
    controller.abort();
    window.cancelAnimationFrame(frame);
    dialog.style.removeProperty('--reader-vh');
    dialog.classList.remove('shelf-reader');
  }
  return viewport;
}

// Rendering only. The shelf supplies repository access and progress storage.
export function inlineReader({body,el,btn,button,row,warning,image,readPage,read,showArt,launchInk}){
  let menuHidden=true,widePage=false,currentBook,select;
  return async function show({viewport,book,index,page,y,offset,novel,leave,leaveLabel,onPosition}){
    const {signal}=viewport;
    const {file}=book.pages[index];
    if (currentBook!==book) {
      currentBook=book;
      select=el('select');
      select.setAttribute('aria-label',novel?'章节':'页码');
      book.pages.forEach(({file:f},i)=>{
        const opt=el('option',f.path.slice(book.path && f.path.startsWith(book.path+'/')?book.path.length+1:0));
        opt.value=i;
        select.append(opt);
      });
    }
    select.value=String(index);
    select.onchange=()=>read(book,Number(select.value));
    const prev=()=>page?read(book,index,page-1):read(book,index-1,
      novel?Math.max(0,Math.ceil((book.pages[index-1]?.file.size||0)/4096)-1):0);
    const next=()=>read(book,index+1);
    const stage=el('div',null,'shelf-stage');
    const bar=row(btn(leaveLabel,leave),select,btn('上一页',prev,!index&&!page),btn('下一页',next,true));

    body.append(bar,warning,stage);
    let more=false,anchor;
    if (!novel && file.availability!=='local') stage.append(el('small','云端图片 · 仅预览'));
    if (!novel && file.size>64*1024*1024) stage.append(el('small','超过 64 MiB · 仅预览'));
    if (novel) {
      stage.textContent='正在读取…';
      try {
        const result=await readPage(file,page);
        if(signal.aborted) return;
        more=result.truncated;
        stage.replaceChildren();
        if(!page)for(const art of book.pages[index].arts){
          const thumb=button('',()=>{
            const scroll=body.scrollTop;
            showArt(art,()=>read(book,index,page,scroll));
          },'shelf-art');
          stage.append(thumb);
          void image(art,thumb);
        }
        const paragraph=el('p',result.content);
        stage.append(el('small',file.name+' · 第 '+(page+1)+' 页'),paragraph);
        anchor=textAnchor(body,paragraph,result.start);
        viewport.anchor=anchor;
      } catch(error) {stage.textContent='无法阅读，请检查本机 UTF-8 原件。'+error;return;}
    } else {
      const zoom=el('div',null,'shelf-page');
      const layout=()=>{
        zoom.classList.toggle('expanded',widePage);
        zoom.classList.toggle('immersive',menuHidden);
        bar.classList.toggle('immersive-bar',menuHidden);
      };
      bar.prepend(btn('整页 / 适宽',()=>{widePage=!widePage;layout();}));
      layout();
      bindComicTaps(zoom,zone=>{
        if(zone==='menu'){menuHidden=!menuHidden;layout();}
        else viewport.flip?.(zone==='right');
      });
      stage.append(zoom);
      await image(file,zoom,true);
      if(signal.aborted) return;
    }
    if(!novel&&launchInk)bar.prepend(btn('漫画模式',()=>launchInk(book,file)));
    const forward=more?()=>read(book,index,page+1):next;
    const disabled=!more&&index===book.pages.length-1;
    viewport.flip=right=>{
      if (right && !disabled) forward();
      if (!right && (index || page)) prev();
    };
    bar.lastChild.replaceWith(btn('下一页',forward,disabled));
    if(novel) stage.append(row(btn('上一页',prev,!index&&!page),btn('下一页',forward,disabled),btn(leaveLabel,leave)));
    body.scrollTop=y;
    if(anchor&&offset!=null)anchor.restore(offset);
    const initialY=body.scrollTop;
    const record=()=>onPosition({
      path:file.path,hash:file.contentHash,page,offset:anchor?.capture(),y:body.scrollTop,
      done:disabled&&body.scrollTop+body.clientHeight>=body.scrollHeight-10
    });
    record();
    let previous=initialY;
    body.addEventListener('scroll',()=>{
      if(body.scrollTop===previous)return;
      previous=body.scrollTop;
      record();
    },{signal});
  };
}
