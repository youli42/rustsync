import { mountShelf } from './shelf.mjs';
import { cachedInkCover } from '../ink-reader.mjs';
import { minimalReadingContext, openReadingWindow } from './reading.mjs';


export function mount({body,menu,canAccess,pick,repo,files,invoke,cardBlob,el,button,initialFolder,
  remount,download,createFolder,addRepo,locate,otherRepos,android,reader}) {
  menu.setAttribute('aria-label','媒体库导航');
  menu.setAttribute('aria-controls','libraryNavigation');
  function comicSettings(){
    const state=reader.state();
    const panel=el('section',null,'comic-settings');
    panel.append(el('h2','漫画阅读'),el('p','启用后可以在媒体库直接打开本机漫画包。普通 ZIP 和 RAR 仅在识别方式设为「漫画」的目录中显示。'));
    const global=el('input');
    global.type='checkbox';
    global.className='switch';
    global.setAttribute('role','switch');
    global.checked=state.enabled;
    global.onchange=()=>reader.setEnabled(global.checked,false);
    const label=el('label','默认启用漫画包与双页阅读');
    label.append(global);
    const select=el('select');
    select.setAttribute('aria-label','当前仓库漫画阅读');
    for(const [value,title] of [['inherit','继承默认'],['true','启用'],['false','停用']]){
      const option=el('option',title);option.value=value;select.append(option);
    }
    select.value=String(state.override??'inherit');
    select.onchange=()=>reader.setEnabled(select.value==='inherit'?null:select.value==='true',true);
    const local=el('label',repo.name+' · '+(state.settings?'已启用':'已停用'));
    local.append(select);
    panel.append(label,reader.options(false),local,reader.options(true));
    return panel;
  }

  const settings=reader?.state().settings;
  const openArchive=(file,subset=[file])=>reader.launch(subset);
  const shelf=mountShelf({menu,canAccess,download,createFolder,body,pick,repo,files,invoke,cardBlob,el,button,addRepo,
    openArchive,openWindow:android?null:context=>openReadingWindow(invoke,minimalReadingContext(context)),
    comicSettings:reader?comicSettings:null,
    cachedCover:cachedInkCover,archiveFormats:settings?.formats||[],
    inkPlugin:!!settings,initialFolder,remount,
    bridgeInk:!!settings&&settings.remember!==false,inkFolders:!!settings&&settings.formats?.includes('图片目录'),
    otherRepos,locate});
  return {...shelf,settingsChanged(){
    const panel=body.querySelector('.comic-settings');
    if(!reader||!panel)return false;
    panel.replaceWith(comicSettings());
    return true;
  }};
}
