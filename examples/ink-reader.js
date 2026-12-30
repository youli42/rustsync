// @rustsync {"api_version":3,"id":"example.ink-reader","name":"墨页 · 漫画阅读器","version":"3.0.0","access":"comic","extensions":["cbz","cbr","zip","rar"],"description":"打开 CBZ、CBR 或图片目录，支持双页、右起、缩略图目录与自动续读。","settings":{"rtl":{"label":"从右向左","kind":"switch","default":false},"spread":{"label":"双页布局","kind":"switch","default":false},"wide":{"label":"适应宽度","kind":"switch","default":false},"background":{"label":"背景颜色","kind":"color","default":"#101721"},"remember":{"label":"自动续读","kind":"switch","default":true},"directory":{"label":"默认阅读目录","kind":"directory","default":""},"formats":{"label":"显示格式","kind":"multi","choices":["cbz","cbr","zip","rar","图片目录"],"default":["cbz","cbr","zip","rar","图片目录"]},"swipe":{"label":"滑动翻页","kind":"switch","default":true}}}
function createPlugin({files, saved, progress, folder, settings={}, configured=Object.keys(settings)}, sdk) {
  // All reader behavior and layout live in this file. No DOM or native commands.
  if(settings.remember===false) saved=null;
  const pages = files.slice().sort((a,b) => {
    const x=a.name.toLowerCase().match(/\d+|\D+/g), y=b.name.toLowerCase().match(/\d+|\D+/g);
    for (let i=0;i<Math.min(x.length,y.length);i++) {
      if (x[i]===y[i]) continue;
      const d=Number(x[i])-Number(y[i]);
      if (d) return d;
      return x[i]<y[i]?-1:1;
    }
    return x.length-y.length;
  });
  if(settings.remember!==false&&progress&&files[progress.index])saved={...saved,name:files[progress.index].name};
  let page=Math.max(0,pages.findIndex(f=>f.name===saved?.name));
  const preference=k=>configured.includes(k)?settings[k]:(saved?.[k]??settings[k]??false);
  let spread=preference('spread'), rtl=preference('rtl'), wide=preference('wide');
  let grid=false, start=0, tools=false;
  const n=pages.length, per=12;
  const h=sdk.h;
  const row=(children,style={})=>h('div',{style:{display:'flex',alignItems:'center',justifyContent:'center',gap:'8px',flexWrap:'wrap',...style}},children);
  const rgb=(settings.background||'#101721').slice(1).match(/../g).map(x=>parseInt(x,16));
  const light=rgb[0]*.299+rgb[1]*.587+rgb[2]*.114>145;
  const ink=light?'#202b3a':'#e2eaf4';
  const label=(text,style={})=>h('span',{text,style:{color:ink,fontSize:'12px',...style}});
  const Chip=sdk.define('Chip',({action,text,on,disabled})=>h('button',{action,text,disabled,style:{
    color:on?'#19271e':'#e3e9f1',backgroundColor:on?'#a6e8bd':'#253040',borderRadius:'8px',fontWeight:'600'
  }}));
  const btn=(action,text,on=false,disabled=false)=>Chip({action,text,on,disabled});
  const outer={backgroundColor:settings.background||'#101721',padding:'8px',borderRadius:'12px',display:'flex',flexDirection:'column',gap:'6px'};
  return function render(event) {
    const step=spread?2:1;
    let id=event.id;
    if(event.type==='swipe' && settings.swipe!==false) id=event.direction==='left'?'right':'left';
    if(event.type==='key') id=({ArrowRight:'right',ArrowLeft:'left',Home:'first',End:'last',PageUp:'prev',PageDown:'next'})[event.key];
    if(id==='left') id=rtl?'next':'prev';
    if(id==='right') id=rtl?'prev':'next';
    if(id==='grid'){grid=!grid;start=Math.floor(page/per)*per;}
    if(id==='tools') tools=!tools;
    if(id==='spread') spread=!spread;
    if(id==='direction') rtl=!rtl;
    if(id==='fit') wide=!wide;
    if(id==='jump'){page=event.value-1;grid=false;}
    if(id?.startsWith('open:')) {page=Number(id.slice(5));grid=false;}
    if(grid){
      if(id==='next') start=Math.min(start+per,Math.floor((n-1)/per)*per);
      if(id==='prev') start=Math.max(0,start-per);
      if(id==='first') start=0;
      if(id==='last') start=Math.floor((n-1)/per)*per;
    } else {
      if(id==='next' && page+step<n) page+=step;
      if(id==='prev') page=Math.max(0,page-step);
      if(id==='first') page=0;
      if(id==='last') page=n-1;
    }
    const count=spread && page+1<n?2:1;
    const title=row([
      btn('grid',grid?'阅读':'目录',grid),
      btn('prev','上页',false,grid?start===0:page===0),
      btn('next','下页',false,grid?start+per>=n:page+count>=n),
      btn('tools','版式',tools),
      ...(tools?[btn('spread',spread?'双页':'单页',spread),
        btn('direction',rtl?'右起':'左起',rtl),btn('fit',wide?'适宽':'整页',wide)]:[])
    ],{gap:'5px'});
    const status=grid?(start+1)+'–'+Math.min(n,start+per):(page+1)+(count===2?'–'+(page+2):'');
    const nav=row([
      label(status+' / '+n,{fontWeight:'600'}),
      h('range',{min:1,max:n,value:page+1,action:'jump',title:'跳转页码',style:{flex:'1 1 140px'}}),
    ]);
    let content;
    if(grid){
      content=h('div',{style:{display:'grid',gap:'10px',gridTemplateColumns:'repeat(auto-fit,minmax(120px,1fr))'}},
        pages.slice(start,start+per).map((f,i)=>h('button',{action:'open:'+(start+i),style:{
          display:'flex',flexDirection:'column',gap:'4px',alignItems:'center',backgroundColor:page===start+i?'#356249':'#202b3a'}},[
          h('img',{file:f.index,thumbnail:true,title:f.name,style:{width:'100%',height:'128px',objectFit:'contain'}}),
          label('第 '+(start+i+1)+' 页',{color:'#e2eaf4'})
        ])));
    }else{
      content=row(pages.slice(page,page+count).map((f,i)=>h('img',{file:f.index,title:f.name,
        action:count===1||i===1?'next':'prev',style:{width:count===2?'49.5%':'100%',height:wide?'auto':'100%',minHeight:'0',objectFit:'contain',cursor:'pointer'}})),
        {flexDirection:rtl?'row-reverse':'row',gap:'2px',flexWrap:'nowrap',flex:wide?'none':'1 1 0%',minHeight:'80px',backgroundColor:settings.background||'#080d14',alignItems:'flex-start'});
    }
    return {progress:settings.remember===false?undefined:{index:pages[page].index},save:settings.remember===false?undefined:{name:pages[page].name,spread,rtl,wide},ui:h('div',{style:{...outer,height:grid||wide?'auto':'100%'}},[
      title, nav, content,
      row([label(grid?'选择缩略图跳转':pages[page].name,{flex:'1',whiteSpace:'nowrap',overflow:'hidden',textAlign:'left'}),label(settings.remember===false?'本次不保存进度':'进度自动保存',{color:ink})],{justifyContent:'space-between'})
    ])};
  };
}
