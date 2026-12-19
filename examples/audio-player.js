// @rustsync {"api_version":3,"id":"example.audio-player","name":"随听 · 音频播放器","version":"1.0.0","access":"media","extensions":["mp3","flac","wav","ogg","m4a","aac","opus"],"description":"通过宿主的媒体控件播放本机音频，支持拖动进度。"}
function createPlugin({files},sdk) {
  const Track=sdk.define('Track',file=>sdk.h('div',{style:{padding:'24px',maxWidth:'640px',margin:'auto'}},[
    sdk.h('h3',{text:file.name}),sdk.media()
  ]));
  return ()=>({ui:Track(files[0])});
}
