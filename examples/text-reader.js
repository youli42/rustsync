// @rustsync {"api_version":3,"id":"example.text-reader","name":"简阅 · 小说阅读器","version":"1.0.0","access":"file","extensions":["txt","md"],"description":"分块阅读 UTF-8 文本，自动保存字节位置。"}
function createPlugin({files,saved,progress},sdk) {
  const {h}=sdk, size=files[0].size;
  let offset=progress?.offset??(saved?.offset<size?saved.offset:0), page;
  const history=[];
  let font=18;
  return e=>{
    if(e.id==='larger') font=Math.min(28,font+2);
    if(e.id==='smaller') font=Math.max(14,font-2);
    if (e.type==='data') page=e;
    if (page && e.id==='next' && !page.eof) {
      history.push(offset);
      offset=page.next;
      page=null;
    }
    if (e.id==='back') {offset=history.pop()||0; page=null;}
    if (!page) return {ui:h('p',{text:'正在读取…'}),read:sdk.readText(0,offset,4096)};
    return {progress:{index:0,offset},save:{offset},ui:h('div',{style:{maxWidth:'700px',margin:'auto',padding:'16px',borderRadius:'14px',backgroundColor:'#faf6ec',color:'#352c23'}},[
      h('strong',{text:files[0].name+' · '+Math.floor(page.next*100/Math.max(1,size))+'%'}),
      h('div',{style:{display:'flex',gap:'8px',margin:'12px 0'}},[
        h('button',{text:'小字',action:'smaller',disabled:font<=14}),
        h('button',{text:'大字',action:'larger',disabled:font>=28})]),
      h('p',{text:page.data,style:{whiteSpace:'pre-wrap',lineHeight:'1.95',fontSize:font+'px',margin:'16px 0'}}),
      h('button',{text:history.length?'上一页':'回到开头',action:'back',disabled:!offset}),
      h('button',{text:'下一页',action:'next',disabled:page.eof})
    ])};
  };
}
