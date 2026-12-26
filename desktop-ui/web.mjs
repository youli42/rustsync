import { serverStorage } from './server-storage.mjs';
// Browser adapter for the same commands as the native app. Keep the token
// entirely in memory, including for authenticated event streams.
export function webBridge(reload) {
  let selectedDisk;
  const byId = id => document.getElementById(id);
  const channels = new Map();
  let token = '';
  let passwordMode = false;
  let local = false;
  const session = password => fetch('/session', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ password })
  });
  const headers = () => ({ Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' });
  // Native modal dialogs make extension overlays outside the dialog inert.
  // Only hide application elements, leaving password-manager UI interactive.
  const shell = [...document.querySelectorAll('body > header, #workspace, #viewActions')];
  const previous = shell.map(element => element.style.display);
  shell.forEach(element => { element.style.display = 'none'; });
  const login = document.createElement('main');
  login.className = 'grid min-h-full place-items-center overflow-auto bg-slate-50 p-4 dark:bg-slate-950';
  login.innerHTML = `<form id="server-login" method="post" autocomplete="on"
    class="grid w-full max-w-sm gap-5 rounded-2xl border border-slate-200 bg-white p-6 text-slate-700 shadow-xl shadow-slate-900/5 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <strong class="text-sm text-orange-700 dark:text-orange-300">RustSync · 服务器管理</strong>
      <select id="loginTheme" aria-label="外观主题" data-on-change="toggleTheme(this.value)"
        class="rounded-lg border border-slate-200 bg-slate-50 p-2 text-xs dark:border-slate-600 dark:bg-slate-800">
        <option value="system">跟随系统</option><option value="light">亮色</option><option value="dark">暗色</option>
      </select>
    </div>
    <h1 class="text-xl font-semibold text-slate-900 dark:text-slate-50">连接同步服务</h1>
    <input type="hidden" name="username" autocomplete="username" value="rustsync">
    <label for="server-token" class="text-sm">管理令牌
    <input id="server-token" name="password" type="password" required autocomplete="current-password" autocapitalize="none" spellcheck="false" placeholder="输入服务器管理令牌"
      class="mt-2 block w-full rounded-lg border border-slate-300 bg-white p-3 pr-11 text-base placeholder:text-slate-500 focus:border-orange-500 focus:ring-2 focus:ring-orange-500/30 dark:border-slate-600 dark:bg-slate-950 dark:placeholder:text-slate-400"></label>
    <button type="submit" class="rounded-lg bg-orange-700 p-3 font-medium text-white hover:bg-orange-800 disabled:opacity-60 dark:bg-orange-400 dark:text-slate-950 dark:hover:bg-orange-300">登录</button>
    <small role="status" class="text-xs leading-relaxed text-slate-600 dark:text-slate-400">令牌仅在当前页面有效，刷新页面后需重新登录。</small>
  </form>`;
  document.body.append(login);
  const badge = document.createElement('button');
  badge.type = 'button';
  badge.className = 'text-xs whitespace-nowrap text-orange-700 dark:text-orange-300';
  badge.title = '查看服务器状态';
  badge.onclick = () => {
    const panel = document.createElement('dialog');
    panel.className = 'bg-white text-slate-700 dark:bg-slate-900 dark:text-slate-200 backdrop:bg-slate-950/60';
    panel.style.cssText = 'width:min(510px,94vw);max-height:85vh;margin:auto;padding:22px;border:none;border-radius:14px;box-shadow:0 16px 80px #0f172a30';
    panel.innerHTML = `<section style="display:flex;justify-content:space-between;align-items:center">
      <strong>服务器状态</strong><button type="button" style="padding:5px 10px">关闭</button>
      </section><div role="status" style="padding:16px 0;line-height:1.8;font-size:13px;overflow-wrap:anywhere">正在读取…</div>
      <button type="button" class="text-orange-700 dark:text-orange-300 text-[13px]">退出登录</button>`;
    panel.querySelector('button').onclick = () => panel.close();
    panel.lastElementChild.hidden = local;
    panel.lastElementChild.onclick = () => { token = ''; location.reload(); };
    document.body.append(panel);
    panel.showModal();
    const body = panel.querySelector('[role=status]');
    const gib = bytes => bytes == null ? '—' : (bytes / 2 ** 30).toFixed(1) + ' GiB';
    const line = (text, classes = '') => {
      const row = document.createElement('p');
      row.className = classes;
      row.textContent = text;
      body.append(row);
      return row;
    };
    let timer;
    async function refresh() {
      try {
        const { host, network, repositories, storage, issues } = await invoke('status');
        body.replaceChildren();
        line(network.name + ' · ' + network.actual, 'text-orange-700 dark:text-orange-300');
        line('CPU ' + (host.cpus ?? '—') + ' 核　最近一分钟负载 ' + (host.load_1m ?? '—'));
        line('可用内存 ' + gib(host.memory_available) + ' / ' + gib(host.memory_total));
        line('默认存储 · ' + storage.disk + (storage.online ? '' : '（离线）'));
        line('同步文件夹 · ' + repositories.length).style.cssText = 'margin-top:16px;font-weight:600';
        for (const repo of repositories) {
          const state = repo.offline ? "存储不可用" : repo.storage_error || (repo.paused ? '已暂停' : repo.pending ? repo.join_error || '等待仓库设备上线' : repo.busy ? '正在同步' : '等待下次同步');
          const time = repo.last_run ? ' · ' + new Date(repo.last_run.finished_at).toLocaleTimeString() : '';
          line(repo.directory.split('/').pop() + '　' + state + time);
          const peers = repo.last_run?.peers;
          if (peers && !repo.paused) {
            const summary = peers.attempted ? '上次索引查询成功 ' + peers.succeeded + '/' + peers.attempted + ' · 复用连接 ' + peers.reused : '暂无可查询的对端';
            line(summary + (!peers.succeeded ? ' · 仅使用本地索引' : peers.succeeded < peers.attempted ? ' · 部分对端未响应' : ''),
              peers.succeeded && peers.succeeded === peers.attempted ? 'text-slate-600 dark:text-slate-400' : 'text-amber-700 dark:text-amber-300');
          }
          if (repo.last_run?.error) line(repo.last_run.error, 'text-red-700 dark:text-red-300');
        }
        for (const issue of issues) line(issue, 'text-red-700 dark:text-red-300');
      } catch (error) { body.textContent = error.message; }
      if (panel.open) timer = setTimeout(refresh, 5000);
    }
    panel.onclose = () => { clearTimeout(timer); panel.remove(); };
    void refresh();
  };
  document.querySelector('header > div').append(badge);
  byId('configuredListenAddress').readOnly = true;
  const ready = new Promise(resolve => {
    async function connect(automatic) {
      const input = byId('server-token');
      const submit = login.querySelector('button');
      submit.disabled = true;
      try {
        if (!automatic && passwordMode) {
          const response = await session(input.value);
          if (!response.ok) throw Error(response.status === 429 ? '登录繁忙，请稍后重试。' : '管理密码错误，请重新输入。');
          token = await response.json();
        } else if (!automatic) token = input.value.trim();
        const res = await fetch('/api/status', { method: 'POST', headers: headers(), body: '{}' });
        if (!res.ok) throw Error(res.status === 401 ? '令牌无效，请重新输入。' : '无法读取服务器状态。');
        const status = await res.json();
        input.value = '';
        login.remove();
        shell.forEach((element, i) => { element.style.display = previous[i]; });
        if (status.storage) selectedDisk = serverStorage(status.storage, invoke, reload);
        for (const id of ['share-browse','receiveBrowse']) byId(id).hidden = !status.storage;
        badge.textContent = '服务已连接';
        resolve(status);
      } catch (error) {
        token = '';
        login.querySelector('small').textContent = error.message;
      } finally { submit.disabled = false; }
    }
    login.querySelector('form').onsubmit = event => {
      event.preventDefault();
      return connect(false);
    };
    if (globalThis.location?.protocol === 'https:') {
      login.style.visibility = 'hidden';
      login.querySelector('button').disabled = true;
      session().then(async response => {
        if (response.ok) {
          token = await response.json();
          local = true;
          await connect(true);
        } else if (response.status === 401) {
          passwordMode = true;
          login.querySelector('label').firstChild.textContent = '管理密码';
          byId('server-token').placeholder = '输入首次启动时设置的密码';
          login.querySelector('small').textContent = '使用服务器首次启用外部访问时设置的管理密码。';
        } else if (response.status !== 404) throw Error();
      }).catch(() => {
        login.querySelector('small').textContent = '无法识别登录方式，请检查访问地址并刷新页面。';
      }).finally(() => {
        login.style.visibility = '';
        login.querySelector('button').disabled = false;
      });
    }
  });

  async function stream() {
    while (true) {
      try {
        const response = await fetch('/events', { headers: headers() });
        if (response.status === 401) return location.reload();
        if (!response.ok) throw Error('连接中断');
        const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
        let buffer = '';
        badge.textContent = '服务在线 · 状态';
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += value;
          const lines = buffer.split('\n');
          buffer = lines.pop();
          for (const line of lines) if (line.startsWith('data:')) {
            const [name, data] = JSON.parse(line.slice(5));
            channels.get(name)?.onmessage(data);
          }
        }
      } catch { /* Retry after the tunnel reconnects. */ }
      badge.textContent = '连接中断 · 状态';
      await new Promise(resolve => setTimeout(resolve, 2500));
    }
  }

  async function invoke(command, args = {}) {
    const status = await ready;
    if (command.startsWith('watch_')) {
      channels.set(command, args.updates);
      if (channels.size === 2) void stream();
      return;
    }
    if (command === 'choose_folder') {
      if (selectedDisk) return selectedDisk.browse(args.receiving);
      return prompt('请输入 ' + status.root + ' 下的文件夹名');
    }
    if (command === 'reveal_entry') {
      const folders = await invoke('list_folders');
      const root = folders.find(repo => repo.id === args.id)?.directory;
      if (root) prompt('服务器路径', root + (args.path ? '/' + args.path : ''));
      return;
    }
    if (['export_snapshot','export_version','explorer_view'].includes(command)) {
      throw Error('此操作需要在桌面客户端完成。');
    }
    if (command === 'start_share' || command === 'join_share') {
      args = { ...args, disk: selectedDisk?.(command) };
    }
    const endpoint = command === 'image_blob' ? 'open_file' : command;
    const res = await fetch('/api/' + endpoint, { method: 'POST', headers: headers(), body: JSON.stringify(args) });
    if (res.status === 401) return location.reload();
    if (!res.ok) throw Error(await res.text());
    if (command === 'image_blob') return res.blob();
    if (['plugin_read','card_thumbnail','preview_file','preview_wav','preview_video'].includes(command)) return res.arrayBuffer();
    if (command === 'open_file') {
      const a = document.createElement('a');
      a.href = URL.createObjectURL(await res.blob());
      a.download = args.path.split('/').pop();
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 30000);
      return;
    }
    if (command === 'refresh_index_only') args.finished.onmessage(null);
    return res.json();
  }
  return { server: true, ready, Channel: class {}, invoke };
}
