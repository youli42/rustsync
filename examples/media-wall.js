// @rustsync {"api_version":3,"id":"example.media-wall","name":"光影 · 资源墙","version":"1.0.0","access":"gallery","extensions":["png","jpg","jpeg","webp","gif","mp4","webm","wav"],"description":"按目录浏览可用的媒体预览，每页 18 项。"}
function createPlugin({files},sdk) {
  const {h}=sdk;
  sdk.define('Card',f=>h('div',{style:{width:'180px',wordBreak:'break-all'}},[
    h('img',{file:f.index,thumbnail:true,title:f.name,style:{width:'100%',height:'120px',objectFit:'cover',borderRadius:'8px'}}),
    h('small',{text:f.name})
  ]));
  let start=0;
  return e=>{
    if(e.id==='next' && start+18<files.length) start+=18;
    if(e.id==='back' && start) start-=18;
    return {ui:h('div',{},[
      h('button',{action:'back',text:'上一页',disabled:!start}),
      h('button',{action:'next',text:'下一页',disabled:start+18>=files.length}),
      h('div',{style:{display:'flex',gap:'14px',flexWrap:'wrap',padding:'16px'}},
        files.slice(start,start+18).map(f=>sdk.use('Card',f)))
    ])};
  };
}
