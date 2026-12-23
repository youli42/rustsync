// @rustsync {"api_version":3,"id":"example.audio-player","name":"随听 · 音频播放器","version":"1.0.0","access":"media","extensions":["mp3","flac","wav","ogg","m4a","aac","opus"],"description":"通过宿主的媒体控件播放本机音频，支持拖动进度。"}
function createPlugin({files},sdk) {
  const {h}=sdk, file=files[0];
  const name=file.name.replace(/\.[^.]+$/,'');
  const format=file.name.split('.').pop().toUpperCase();
  return ()=>({ui:h('div',{style:{maxWidth:'520px',margin:'4vh auto',padding:'22px',
    backgroundColor:'#142637',color:'#f1f7fa',borderRadius:'20px',textAlign:'center'}},[
    h('small',{text:'随听   /   '+format,style:{color:'#93e4cc',letterSpacing:'2px'}}),
    h('div',{style:{display:'flex',alignItems:'center',justifyContent:'center',gap:'4px',height:'22vh'}},
      [2,4,6,3,7,5,9,4,3,7,6,5,8,4,6,3,2].map((v,i)=>h('span',{style:{
        width:'6px',height:v*8+'%',backgroundColor:i%3?'#79ceb8':'#f7ce91',borderRadius:'8px'}}))),
    h('h3',{text:name,style:{fontSize:'21px',fontWeight:'600',wordBreak:'break-all'}}),
    sdk.media()
  ])});
}
