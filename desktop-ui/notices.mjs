export function createNotices(dialog) {
  const title = dialog.querySelector('#notice-title');
  const body = dialog.querySelector('#notice-body');
  const confirm = dialog.querySelector('#notice-confirm');

  function show({ heading, message, tone = 'info', button = '知道了' }) {
    title.textContent = heading;
    body.textContent = message;
    confirm.textContent = button;
    dialog.dataset.tone = tone;
    if (!dialog.open) dialog.showModal();
    confirm.focus();
  }

  return {
    show,
    pending(feature) {
      show({ heading: '正在实现中', message: `「${feature}」正在实现中。` });
    },
    error(heading, error) {
      show({ heading, message: String(error), tone: 'error' });
    },
  };
}
