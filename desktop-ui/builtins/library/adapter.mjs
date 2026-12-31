export function bindLibrary({active,invoke,repo,body,cardBlob,message,repoSelect,launchScript,
  reader,configuredKeys,values,override,effective,options,load}){
  const source=repo.backendId;
  const currentReader=()=>{
    const script=reader();
    if(!active()||!script)throw Error('阅读器不可用');
    return script;
  };
  // Bind the integration to the one shipped script declared by this page.
  return reader() && {
    state(){
      const script=currentReader();
      return {enabled:script.enabled,override:override(script,repo)?.enabled,
        settings:effective(script,repo)?values(script,repo):null};
    },
    options:local=>options(currentReader(),local?repo:undefined,local?'当前仓库的阅读选项':'默认阅读选项'),
    setEnabled(enabled,local){
      const script=currentReader();
      return load({action:'set',plugin:script.id,repo:local?source:undefined,enabled});
    },
    launch(subset){
      const script=currentReader();
      if(!effective(script,repo))throw Error('阅读器已停用');
      const selected=repoSelect(null,[repo]);
      selected.disabled=true;
      const stop=launchScript({cardBlob,singleWork:true,app:{...script,
        configured:()=>configuredKeys(script),
        resolveSettings:()=>values(script,repo),
        authorize:()=>invoke('plugin_manager',{request:{action:'resolve',plugin:script.id,repo:source,version:script.version}})},
        body,repos:()=>[repo],pick:selected,files:()=>subset,invoke,message});
      return ()=>{stop();message();};
    }
  };
}
