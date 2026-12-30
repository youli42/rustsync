import {parent} from './media.mjs';

const leaf=path=>path.split('/').pop();

// One controller per mounted repository. Layout changes leave the current
// selection, search, scroll position and open reader untouched.
export function libraryShell({body,menu,pick,folders,collections,el,btn,row,navigate,openSettings,openCollection,removeCollection}){
  const compact=body.ownerDocument.defaultView.matchMedia('(max-width: 800px), (max-height: 480px) and (pointer: coarse)');
  const expanded=new Set(['']);
  let view,navY=0,collapsed=false,overlay=false;

  function layout(){
    if(!view)return;
    const {shell,nav,main,shade}=view;
    const visible=compact.matches?overlay:!collapsed;
    shell.classList.toggle('compact',compact.matches);
    shell.classList.toggle('collapsed',!visible);
    nav.hidden=!visible;
    shade.hidden=!overlay;
    main.inert=overlay;
    menu.setAttribute('aria-expanded',String(visible));
    menu.title=visible?'收起导航':'展开导航';
    if(visible)nav.scrollTop=navY;
  }
  function resize(){
    overlay=false;
    layout();
  }
  function dismiss(){
    if(!overlay)return false;
    resize();
    menu.focus({preventScroll:true});
    return true;
  }
  function toggle(){
    if(!view)return;
    if(compact.matches){
      if(dismiss())return;
      overlay=true;
    }else collapsed=!collapsed;
    layout();
    if(overlay)pick.focus({preventScroll:true});
  }
  function clear(){
    view=null;
    overlay=false;
    menu.hidden=true;
    menu.setAttribute('aria-expanded','false');
  }
  function render(q,filter){
    const shell=el('div',null,'library-shell');
    const main=el('main',null,'media-main');
    const nav=el('nav',null,'library-sidebar');
    nav.id='libraryNavigation';
    nav.setAttribute('aria-label','媒体库导航');
    const shade=el('div',null,'library-shade');
    shade.onclick=dismiss;
    const link=(label,active,action)=>{
      const node=btn(label,action);
      if(active)node.setAttribute('aria-current','page');
      return node;
    };
    nav.append(pick);
    for(const label of ['首页','全部','最近阅读','收藏','漫画','小说','图片']){
      if(label==='漫画')nav.append(el('h4','媒体类型'));
      nav.append(link(label==='全部'?'全部作品':label,!q.scope&&filter===label,()=>navigate(label)));
    }
    nav.append(el('h4','真实文件夹'));
    const go=folder=>navigate('目录',folder);
    for(let p=q.folder;p;p=parent(p))expanded.add(parent(p));
    function branch(path){
      const group=el('div',null,'folder-branch');
      const line=el('div',null,'folder-line');
      const children=folders.get(path);
      const label=leaf(path)||'根目录';
      if(children.length){
        const toggle=btn(expanded.has(path)?'▾':'▸',()=>{
          if(expanded.has(path))expanded.delete(path);else expanded.add(path);
          group.replaceWith(branch(path));
        });
        toggle.setAttribute('aria-label','展开或折叠 '+label);
        toggle.setAttribute('aria-expanded',String(expanded.has(path)));
        line.append(toggle);
      }else line.append(el('span'));
      const open=link(label,q.scope==='目录'&&q.folder===path,()=>{expanded.add(path);go(path);});
      open.title=path||label;
      line.append(open);group.append(line);
      if(expanded.has(path))for(const child of children)group.append(branch(child));
      return group;
    }
    nav.append(branch(''),el('h4','虚拟合集 · 仅本机'));
    if(!collections.length)nav.append(el('small','在筛选中保存当前条件'));
    for(const [i,c] of collections.entries()){
      const remove=btn('×',()=>removeCollection(i));
      remove.title='移除虚拟合集 '+c.name;
      nav.append(row(link('◇ '+c.name,q.collection===c.name,()=>openCollection(c)),remove));
    }
    if(openSettings)nav.append(el('h4','阅读设置'),btn('漫画阅读',openSettings));
    nav.onscroll=()=>{if(!nav.hidden)navY=nav.scrollTop;};
    body.append(shell);
    shell.append(shade,nav,main);
    view={shell,nav,main,shade};
    menu.hidden=false;
    layout();
    return main;
  }
  menu.addEventListener('click',toggle);
  compact.addEventListener('change',resize);
  return {render,clear,dismiss,stop(){
    clear();
    menu.removeEventListener('click',toggle);
    compact.removeEventListener('change',resize);
  }};
}
