// 通知路由：默认走右上角 toast（不阻塞）；
// 只有连接/文件操作失败、需要复制的关键结果才走全屏阻塞对话框。

const TONE_ICONS = { info: 'info', success: 'circle-check', warn: 'triangle-alert', error: 'circle-alert' };
const DEFAULT_BUTTON = '知道了';

function errorText(error) {
  if (error == null) return '未知错误';
  if (typeof error === 'string') return error;
  if (typeof error === 'object') {
    if (typeof error.message === 'string' && error.message) return error.message;
    try {
      return JSON.stringify(error);
    } catch {
      return String(error);
    }
  }
  return String(error);
}

// 单行放不下的内容才需要「详情」，避免 toast 被长文本撑开。
function detailOf(message) {
  const firstLine = message.split('\n')[0];
  return message.length > 90 || firstLine !== message ? message : '';
}

export function createNotices(dialog, toasts) {
  const queue = [];
  const parts = dialog ? {
    title: dialog.querySelector('#notice-title'),
    body: dialog.querySelector('#notice-body'),
    icon: dialog.querySelector('#notice-icon'),
    confirm: dialog.querySelector('#notice-confirm'),
    copy: dialog.querySelector('#notice-copy'),
  } : null;
  let current = null;
  let copyTimer = null;

  function selectBody() {
    const selection = globalThis.getSelection?.();
    const range = globalThis.document?.createRange?.();
    if (!selection || !range || !parts?.body) return;
    range.selectNodeContents(parts.body);
    selection.removeAllRanges();
    selection.addRange(range);
  }

  function paint(notice) {
    if (!parts || !notice) return;
    if (parts.title) parts.title.textContent = notice.heading ?? '';
    if (parts.body) parts.body.textContent = notice.message ?? '';
    if (parts.icon) parts.icon.innerHTML = `<i data-lucide="${TONE_ICONS[notice.tone] ?? TONE_ICONS.info}" class="w-4 h-4"></i>`;
    if (dialog && dialog.dataset) dialog.dataset.tone = notice.tone;

    const copyText = notice.copy ?? (notice.tone === 'error' ? (notice.message ?? '') : '');
    if (parts.copy) {
      parts.copy.hidden = !copyText;
      parts.copy.dataset.copy = copyText;
      parts.copy.textContent = '复制详情';
    }
    if (parts.confirm) {
      const more = queue.length ? `（还有 ${queue.length} 条）` : '';
      parts.confirm.textContent = `${notice.button ?? DEFAULT_BUTTON}${more}`;
    }
    const lucide = globalThis.lucide;
    if (lucide && typeof lucide.createIcons === 'function') lucide.createIcons();
  }

  function present(notice) {
    current = notice;
    paint(notice);
    if (!dialog.open) {
      dialog.showModal();
      toasts?.attachToModal?.(dialog);
    }
    const confirm = parts?.confirm;
    if (confirm && typeof confirm.focus === 'function') confirm.focus();
  }

  function request(notice) {
    const tone = TONE_ICONS[notice.tone] ? notice.tone : 'info';
    const normalized = { ...notice, tone };
    if (!dialog) {
      toasts?.error({ heading: normalized.heading, message: normalized.message, details: detailOf(normalized.message ?? '') });
      return;
    }
    if (dialog.open) {
      queue.push(normalized);
      paint(current);
      return;
    }
    present(normalized);
  }

  if (parts?.copy) {
    parts.copy.addEventListener('click', () => {
      const text = parts.copy.dataset.copy ?? '';
      const settle = (label) => {
        if (!parts.copy) return;
        parts.copy.textContent = label;
        globalThis.clearTimeout(copyTimer);
        copyTimer = globalThis.setTimeout(() => {
          if (parts.copy) parts.copy.textContent = '复制详情';
        }, 2000);
      };
      const clipboard = globalThis.navigator?.clipboard;
      if (clipboard && typeof clipboard.writeText === 'function') {
        clipboard.writeText(text).then(() => settle('已复制'), () => {
          selectBody();
          settle('已选中，按 Ctrl+C');
        });
      } else {
        selectBody();
        settle('已选中，按 Ctrl+C');
      }
    });
  }

  if (dialog && typeof dialog.addEventListener === 'function') {
    dialog.addEventListener('close', () => {
      current = null;
      const next = queue.shift();
      if (next) present(next);
    });
  }

  return {
    pending(feature) {
      toasts?.info({ message: `「${feature}」正在实现中` });
    },
    info(message, options) {
      toasts?.info({ message, ...options });
    },
    success(message, options) {
      toasts?.success({ message, ...options });
    },
    warn(heading, message, { blocking = true, copy } = {}) {
      const text = String(message ?? '');
      if (blocking) request({ heading, message: text, tone: 'warn', copy });
      else toasts?.warn({ heading, message: text.split('\n')[0], details: detailOf(text) });
    },
    // 只有连接/文件操作失败传 blocking: true；其余降级为可展开详情的 error toast。
    error(heading, error, { blocking = false } = {}) {
      const text = errorText(error);
      if (blocking) request({ heading, message: text, tone: 'error', copy: text });
      else toasts?.error({ heading, message: text.split('\n')[0], details: detailOf(text) });
    },
    // 需要用户逐字阅读/复制的结果（如配对地址）走阻塞对话框。
    dialog(notice) {
      request({ tone: 'info', button: DEFAULT_BUTTON, ...notice });
    },
    dismiss() {
      queue.length = 0;
      if (dialog?.open) dialog.close();
    },
  };
}
