export function sftpPanel({byId, notices}) {
  let view;
  const fields = ['sftpBind', 'sftpRoot', 'sftpClient'].map(byId);
  const toggle = byId('sftpToggle');
  function clear() {
    view = null;
    byId('sftpRow').hidden = byId('sftpPanel').hidden = true;
    byId('sftpStatus').textContent = byId('sftpFingerprint').textContent = '';
    for (const field of fields) field.value = '';
  }
  async function change(request) {
    const current = view;
    if (!current || current.busy) return;
    current.busy = toggle.disabled = true;
    try {
      const status = await current.command(request);
      if (view !== current) return;
      current.enabled = status.enabled;
      const [bind, root, client] = fields;
      bind.value = status.bind;
      root.value = status.root ?? '';
      client.value = status.client ?? '';
      for (const field of fields) field.disabled = status.enabled;
      byId('sftpPanel').hidden = false;
      toggle.textContent = status.enabled ? '关闭共享' : '开启共享';
      byId('sftpStatus').textContent = status.running ? 'sftp://rustsync@' + status.bind + '/'
        : status.enabled ? '已启用，当前未运行' : '已关闭';
      byId('sftpFingerprint').textContent = status.fingerprint ? '首次连接时请核对主机指纹 ' + status.fingerprint : '';
    } catch (error) {
      if (view === current) notices.error('SFTP 设置失败', error);
    } finally {
      if (view === current) current.busy = toggle.disabled = false;
    }
  }
  byId('sftpOpen').addEventListener('click', () => change({action:'status'}));
  toggle.addEventListener('click', () => {
    if (view?.enabled) return change({action:'disable'});
    const [bind, root, client] = fields.map(field => field.value.trim());
    if (!client.startsWith('ssh-ed25519 ') || /[\r\n]/.test(client))
      return notices.error('请提供一行 Ed25519 公钥', '请复制客户端 .pub 文件中的内容。');
    return change({action:'enable', bind, root, client});
  });
  return {
    id:'org.rustsync.sftp', apiVersion:1, clear,
    description:'允许一个 Ed25519 公钥以只读方式访问指定的仓库目录。',
    show(command) { view = {command}; byId('sftpRow').hidden = false; },
    async configure() {
      const current = view;
      await change({action:'status'});
      if (current && current === view) byId('sftpRow').scrollIntoView?.({block:'start'});
    }
  };
}
