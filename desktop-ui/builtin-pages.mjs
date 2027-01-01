import { bindLibrary } from './builtins/library/adapter.mjs';

// Only shipped modules run in the host. Never resolve URLs from plugin manifests.
const pages=new Map([
  ['org.rustsync.library',{
    icon:'Library',
    bind(host){
      const {repo,active,canAccess,invoke}=host;
      return {reader:bindLibrary(host),invoke:pageCommands(this,repo.backendId,active,canAccess,invoke)};
    },
    reader:'example.ink-reader',
    commands:['media_record','media_records','prepare_reading','comic_info','reading_page','preview_file','import_cover'],
    position:'reading_position',
    window:'open_reading_window',
    folder:{label:'作为媒体库浏览',icon:'library'},
    stylesheet:new URL('./builtins/library/library.css',import.meta.url).href,
    load:()=>import('./builtins/library/page.mjs'),
  }],
]);

export function builtinPage(app){
  if(app?.builtin && app.api_version===4)return pages.get(app.id);
}

// Only compiled entries supply these permissions. This is a narrow host interface,
// not a sandbox for arbitrary modules. External code always runs in QuickJS.
export function pageCommands(entry,sourceId,active,canAccess,invoke){
  return async (command,args)=>{
    if(command===entry.position){
      // Final progress may drain after navigation while both permissions remain valid.
      if(args.sourceId!==sourceId||args.id===sourceId||!canAccess(args.id))throw Error('续读权限已失效');
    }else{
      if(!active())throw Error('页面已关闭或停用');
      if(command===entry.window){
        if(JSON.parse(args.context)?.repo?.backendId!==sourceId)throw Error('阅读窗口仓库不匹配');
      }else if(!entry.commands.includes(command)||args.id!==sourceId){
        throw Error('页面未获此操作权限');
      }
    }
    return invoke(command,args);
  };
}
