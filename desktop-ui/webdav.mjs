// Trusted settings panel. Only the host dispatches commands to the selected repository.
export function webdavPanel({ byId, document, navigator, notices, toasts, copySetting }) {
  let storageView;
  function clear() {
    storageView = null;
    byId('davRow').hidden = true;
    byId('davPanel').hidden = byId('davSecretRow').hidden = true;
    byId('davSecret').textContent = byId('davMessage').textContent = '';
    byId('davName').value = byId('davRoot').value = byId('davBind').value = '';
    byId('davStatus').textContent = byId('davFingerprint').textContent = '';
    byId('davRole').value = 'read';
    byId('davUsers').replaceChildren();
  }

  async function changeDav(change) {
    const view = storageView;
    if (!view || view.davBusy) return;
    view.davBusy = true;
    byId('davMessage').textContent = '';
    try {
      const result = await view.command(change);
      if (storageView !== view) return;
      const { enabled, running, bind, users, password, certificate, fingerprint } = result;
      view.davEnabled = enabled;
      view.davCert = certificate;
      byId('davPanel').hidden = false;
      if (change.action !== 'grant' || enabled) byId('davBind').value = bind;
      byId('davBind').disabled = enabled;
      byId('davToggle').textContent = enabled ? '关闭共享' : '开启共享';
      byId('davToggle').disabled = !users.length;
      byId('davStatus').textContent = running ? 'https://' + bind + '/' : enabled ? '已启用，当前未运行' : users.length ? '已关闭' : '请先添加账号';
      byId('davTls').hidden = !certificate;
      byId('davFingerprint').textContent = fingerprint;
      const roles = { read: '只读', write: '读写', manage: '读写和删除' };
      byId('davUsers').replaceChildren(...users.map(user => {
        const row = document.createElement('div');
        row.className = 'setting-row';
        const label = document.createElement('span');
        label.className = 'break-all';
        label.textContent = user.name + ' · ' + roles[user.role] + ' · /' + user.root;
        const revoke = document.createElement('button');
        revoke.type = 'button';
        revoke.className = 'settings-button';
        revoke.textContent = '撤销';
        revoke.addEventListener('click', () => changeDav({ action: 'revoke', name: user.name }));
        row.append(label, revoke);
        return row;
      }));
      byId('davSecretRow').hidden = !password;
      byId('davSecret').textContent = password || '';
      if (password) {
        byId('davName').value = '';
        byId('davRole').value = 'read';
      }
    } catch (error) {
      if (storageView === view) notices.error('WebDAV 设置失败', error);
    } finally {
      view.davBusy = false;
    }
  }
  byId('davOpen').addEventListener('click', () => changeDav({ action: 'status' }));
  byId('davToggle').addEventListener('click', () => changeDav(storageView.davEnabled ?
    { action: 'disable' } : { action: 'enable', bind: byId('davBind').value.trim() }));
  byId('davAdd').addEventListener('click', () => changeDav({
    action: 'grant', name: byId('davName').value.trim(), root: byId('davRoot').value.trim(), role: byId('davRole').value,
  }));
  byId('davCopy').addEventListener('click', () => copySetting('davSecret', '密码'));
  byId('davCert').addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(storageView.davCert);
      toasts.success('已复制证书');
    } catch (error) {
      notices.error('复制证书失败', error);
    }
  });

  return {
    id: 'org.rustsync.webdav',
    apiVersion: 1,
    description: '通过 HTTPS 访问仓库文件。启用插件后，仍需为每个仓库单独开启共享。',
    async configure() {
      if (storageView) {
        await changeDav({ action: 'status' });
        byId('davRow').scrollIntoView?.({ block: 'start' });
      }
    },
    clear,
    show(command) {
      storageView = { command };
      byId('davRow').hidden = false;
    },
  };
}
