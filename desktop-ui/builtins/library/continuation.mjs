import {writeInk} from './reading.mjs';
import {uuid,exportPosition,resolvePosition,visitPositions,savePosition} from './progress.mjs';

const normalize=id=>typeof id==='string'?id.toLowerCase():undefined;
const keyOf=book=>normalize(book.shared?.id);
export const needsIdentity=book=>!uuid.test(book.shared?.id)||!!book.duplicate;

// Draft identifiers are private and cannot establish a shared identity.
export function refreshIdentities(books){
  const seen=new Map();
  for(const book of books){
    book.duplicate=false;
    const key=keyOf(book);
    if(!key)continue;
    const prior=seen.get(key);
    if(prior)prior.duplicate=book.duplicate=true;
    seen.set(key,book);
  }
}

export async function prepareWork({book,books,mark,repo,invoke,generate=()=>crypto.randomUUID()}){
  if(book.error)throw Error('请先下载或刷新作品资料');
  const args={id:repo.backendId,path:book.side};
  const expected=book.version??null;
  if(!needsIdentity(book)){
    const current=await invoke('media_record',args);
    if(current.version!==expected||current.data?.id!==book.shared.id)throw Error('作品资料已变化，请刷新');
    return null;
  }
  const taken=new Set(books.flatMap(b=>[keyOf(b),normalize(b.meta?.id)]));
  const duplicate=book.duplicate?books.find(b=>b!==book&&keyOf(b)===keyOf(book))?.side:null;
  let newId;
  do{newId=generate();}while(taken.has(newId.toLowerCase()));
  const result=await invoke('prepare_reading',{...args,kind:book.kind,expected,newId,duplicate});
  if(result.data?.id!==newId||!result.version)throw Error('请刷新后重试');
  const patch={sent:null};
  // Rebase only a matching draft. Never publish draft fields or private tags.
  if(mark.draft&&mark.basePath===book.side&&mark.baseVersion===expected){
    patch.draft={...mark.draft,id:newId};
    patch.baseVersion=result.version;
  }
  book.shared=result.data;
  book.version=result.version;
  refreshIdentities(books);
  return patch;
}

export function continuationPanel({book,mark,repo,otherRepos,canAccess,invoke,el,btn,row,choice,binding,stop,enable,save,read,bridgeInk,addRepo}){
  const panel=el('details',null,'reading-devices');
  const bound=binding(book);
  const summary=el('summary',bound?'跨设备续读':'开启跨设备续读');
  const badge=el('span',bound?'已开启':'','sync-badge');
  const devices=globalThis.lucide?.icons?.MonitorSmartphone;
  if(devices)summary.prepend(globalThis.lucide.createElement(devices));
  if(bound)summary.append(badge);
  panel.append(summary);
  let request=0,busy=false;
  summary.onclick=event=>{if(busy)event.preventDefault();};
  panel.ontoggle=()=>{
    ++request;
    if(!panel.open)return;
    panel.replaceChildren(summary);
    const options=otherRepos();
    const status=el('small',null,'sync-status');
    status.setAttribute('role','status');
    if(bound){
      panel.append(row(el('strong',options.find(r=>r.id===bound)?.name||'个人仓库不可用'),btn('关闭续读',()=>stop())));
    }
    if(!options.length){
      panel.append(row(el('small','需要另一个已启用媒体库、仅自己使用的同步仓库'),btn('添加仓库',addRepo)));
      return;
    }
    const targetFor=id=>otherRepos().find(r=>r.id===id&&r.id!==repo.backendId);
    const ready=!needsIdentity(book);
    const history=el('details',null,'sync-history');
    const list=el('div');
    const load=async id=>{
      const ticket=++request;
      list.replaceChildren();status.textContent='';
      const target=targetFor(id);
      if(!target||!ready)return;
      const work=book.shared.id;
      const active=()=>ticket===request&&panel.isConnected&&panel.open&&history.open&&
        book.shared?.id===work&&!needsIdentity(book)&&(canAccess?canAccess(id):!!targetFor(id));
      try{
        await visitPositions({invoke,sourceId:repo.backendId,target,book,active,includeLocal:true},(args,record,local)=>{
          const {data}=record;
          if(local){
            const send=btn('发送本机进度',async()=>{
              if(!active())return;
              send.disabled=true;
              try{
                const update=exportPosition(book,mark,args.device);
                await savePosition(invoke,{...args,sourcePath:mark.path},record,update,'manual');
                if(!active())return;
                if(binding(book)===id&&mark.time===update.time)save(book,{sent:update.time});
                status.textContent='已发送';
              }catch(e){if(active()){status.textContent=String(e);send.disabled=false;}}
            },!mark.path);
            list.append(row(send,el('small',mark.path?mark.path.split('/').pop():'暂无进度')));
          }
          if(!data)return;
          const index=resolvePosition(book,data);
          const label=(local?'本机':'其他设备')+' · '+new Date(data.time).toLocaleString()+' · '+(data.member||data.chapter+' · 第 '+(data.page+1)+' 页');
          list.append(row(el('span',label),btn(index<0?'文件版本不匹配':'接着读',()=>{
            if(!active())return;
            const p=book.pages[index];
            if(p.archive){
              if(!bridgeInk)return;
              const next={path:p.file.path,hash:data.hash,member:data.member,time:Date.now(),page:0,y:0,done:false};
              writeInk(localStorage,repo.backendId,p,next);save(book,next);
            }
            read(book,index,data.page,data.scroll,data.offset);
          },index<0||(book.pages[index]?.archive&&!bridgeInk))));
        },error=>list.append(el('p',String(error))));
      }catch(e){if(active())status.textContent=String(e);}
    };
    const select=choice([['','选择个人仓库'],...options.map(r=>[r.id,r.name])],
      bound||(options.length===1?options[0].id:''),()=>{
        if(bound){void load(select.value);return;}
        ++request;
        history.open=false;
        history.hidden=!ready||!select.value;
        confirm.disabled=!select.value;
        status.textContent='';
      },'个人仓库');
    const confirm=btn(ready?'确认开启':'保存并开启',async()=>{
      const id=select.value;
      if(!targetFor(id)||!panel.isConnected||binding(book))return;
      busy=select.disabled=confirm.disabled=true;
      history.open=false;
      status.textContent='正在开启…';
      try{
        await enable(id,()=>panel.isConnected&&panel.open&&!!targetFor(id));
      }catch(error){
        status.textContent=String(error.message||error);
        select.disabled=confirm.disabled=false;
      }finally{busy=false;}
    },!select.value);
    confirm.className='plugin-primary';
    if(!bound){
      panel.append(row(select,confirm));
      if(!ready)panel.append(el('small',book.duplicate?'仅更新本副本的作品资料，随作品同步。':'将保存作品资料，随作品同步。'));
      const privacy=el('details',null,'sync-privacy');
      privacy.append(el('summary','仅选个人仓库 · 成员可见进度'),el('small','包括章节文件名、作品与设备标识、版本、位置和时间。收藏和私密标签留在本机。'));
      panel.append(privacy);
    }else{
      history.append(select,el('small','所选仓库成员可见进度'));
    }
    history.prepend(el('summary','设备进度'));
    history.append(row(btn('刷新进度',()=>load(select.value))),list);
    history.hidden=!ready||(!bound&&!select.value);
    history.ontoggle=()=>{if(history.open)void load(select.value);else ++request;};
    panel.append(status,history);
  };
  return panel;
}
