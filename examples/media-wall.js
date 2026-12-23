// @rustsync {"api_version":3,"id":"example.media-wall","name":"光影 · 资源墙","version":"1.0.0","access":"gallery","extensions":["png","jpg","jpeg","webp","gif","mp4","webm","wav"],"description":"按目录浏览可用的媒体预览，每页 18 项。"}
function createPlugin({files},sdk) {
  const {h}=sdk;
  let start=0, selected=-1;
  const button=(text,action,disabled)=>h('button',{text,action,disabled});
  return e=>{
    if(e.id==='next' && start+18<files.length) start+=18;
    if(e.id==='back' && start) start-=18;
    if(e.id?.startsWith('show:')) selected=Number(e.id.slice(5));
    if(e.id==='close') selected=-1;
    const item=files[selected];
    if(item) return {ui:h('div',{style:{textAlign:'center'}},[
      button('返回资源墙','close'),h('p',{text:item.name,style:{margin:'12px'}}),
      h('img',{file:item.index,thumbnail:true,title:item.name,style:{margin:'auto',maxHeight:'60vh',objectFit:'contain'}})
    ])};
    return {ui:h('div',{},[
      h('div',{style:{display:'flex',alignItems:'center',justifyContent:'center',gap:'12px',margin:'8px'}},[
        button('上一页','back',!start),h('small',{text:(start+1)+'–'+Math.min(files.length,start+18)+' / '+files.length}),
        button('下一页','next',start+18>=files.length)]),
      h('div',{style:{display:'grid',gridTemplateColumns:'repeat(auto-fill,minmax(130px,1fr))',gap:'10px'}},
        files.slice(start,start+18).map((f,i)=>h('button',{action:'show:'+(start+i),style:{minWidth:'0',textAlign:'left'}},[
          h('img',{file:f.index,thumbnail:true,title:f.name,style:{width:'100%',height:'140px',objectFit:'cover',borderRadius:'8px'}}),
          h('small',{text:f.name,style:{display:'block',margin:'6px 0',whiteSpace:'nowrap',overflow:'hidden'}})
        ])))
    ])};
  };
}
