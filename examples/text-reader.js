// @rustsync {"api_version":3,"id":"example.text-reader","name":"简阅 · 小说阅读器","version":"1.0.0","access":"file","extensions":["txt","md"],"description":"分块阅读 UTF-8 文本，自动保存字节位置。"}
function createPlugin({files,saved},sdk) {
  const {h}=sdk, size=files[0].size;
  let offset=saved?.offset<size?saved.offset:0, page;
  const history=[];
  return e=>{
    if (e.type==='data') page=e;
    if (page && e.id==='next' && !page.eof) {
      history.push(offset);
      offset=page.next;
      page=null;
    }
    if (e.id==='back') {offset=history.pop()||0; page=null;}
    if (!page) return {ui:h('p',{text:'正在读取…'}),read:sdk.readText(0,offset,4096)};
    return {save:{offset},ui:h('div',{style:{maxWidth:'720px',margin:'auto',padding:'20px'}},[
      h('strong',{text:files[0].name+' · '+Math.floor(page.next*100/Math.max(1,size))+'%'}),
      h('p',{text:page.data,style:{whiteSpace:'pre-wrap',lineHeight:'2',fontSize:'18px',wordBreak:'break-all'}}),
      h('button',{text:history.length?'上一页':'回到开头',action:'back',disabled:!offset}),
      h('button',{text:'下一页',action:'next',disabled:page.eof})
    ])};
  };
}
