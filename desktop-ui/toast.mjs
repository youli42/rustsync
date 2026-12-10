// 右上角非阻塞通知：默认通道，不抢焦点、不锁界面。
// 阻塞对话框只保留给连接/文件操作失败与需要复制的关键结果（见 notices.mjs）。

const TONE_META = {
  info: { icon: 'info', role: 'status', duration: 4200 },
  success: { icon: 'circle-check', role: 'status', duration: 3200 },
  warn: { icon: 'triangle-alert', role: 'status', duration: 6000 },
  error: { icon: 'circle-alert', role: 'alert', duration: 7200 },
};

const MAX_VISIBLE = 3;
const EXIT_MS = 180;

function createNode(tag, className, text) {
  const el = document.createElement(tag);
  if (className) el.className = className;
  if (text != null) el.textContent = text;
  return el;
}

export function createToasts(host, { max = MAX_VISIBLE, exitMs = EXIT_MS } = {}) {
  if (!host) {
    const noop = () => null;
    return { show: noop, info: noop, success: noop, warn: noop, error: noop, attachToModal: noop, dismissAll: noop, dispose: noop };
  }

  const home = host.parentNode;
  const modals = [];
  const live = [];
  const waiting = [];

  const reduceMotion = () => typeof globalThis.matchMedia === 'function'
    && globalThis.matchMedia('(prefers-reduced-motion: reduce)').matches;

  function refreshIcons() {
    const lucide = globalThis.lucide;
    if (lucide && typeof lucide.createIcons === 'function') lucide.createIcons();
  }

  function build(item) {
    const meta = TONE_META[item.tone];
    const el = createNode('div', `rs-toast rs-toast--${item.tone}`);
    el.dataset.tone = item.tone;
    el.setAttribute('role', meta.role);

    const iconWrap = createNode('span', 'rs-toast__icon');
    const icon = document.createElement('i');
    icon.setAttribute('data-lucide', meta.icon);
    iconWrap.append(icon);

    const content = createNode('div', 'rs-toast__content');
    const head = createNode('div', 'rs-toast__head');
    const heading = createNode('span', 'rs-toast__heading', item.heading);
    const count = createNode('span', 'rs-toast__count', '');
    heading.hidden = !item.heading;
    count.hidden = item.count < 2;
    count.textContent = `×${item.count}`;
    head.hidden = !item.heading && item.count < 2;
    head.append(heading, count);

    const message = createNode('p', 'rs-toast__message', item.message);
    message.hidden = !item.message;

    content.append(head, message);

    if (item.details) {
      const details = createNode('pre', 'rs-toast__details', item.details);
      details.hidden = true;
      const toggle = createNode('button', 'rs-toast__toggle', '详情');
      toggle.type = 'button';
      toggle.setAttribute('aria-expanded', 'false');
      toggle.addEventListener('click', () => {
        const expand = details.hidden;
        details.hidden = !expand;
        toggle.textContent = expand ? '收起' : '详情';
        toggle.setAttribute('aria-expanded', String(expand));
        el.classList.toggle('is-expanded', expand);
        item.hold = expand;
        if (expand) pause(item);
        else resume(item);
      });
      content.append(details, toggle);
    }

    const close = createNode('button', 'rs-toast__close');
    close.type = 'button';
    close.setAttribute('aria-label', '关闭通知');
    const cross = document.createElement('i');
    cross.setAttribute('data-lucide', 'x');
    close.append(cross);
    close.addEventListener('click', () => dismiss(item));

    el.append(iconWrap, content, close);
    item.el = el;
    item.headEl = head;
    item.countEl = count;
    return el;
  }

  function openHost() {
    if (!host || typeof host.showPopover !== 'function') return;
    try {
      if (!host.matches?.(':popover-open')) host.showPopover();
    } catch {
      // 浏览器不支持 popover 时退回普通层叠。
    }
  }

  function closeHost() {
    if (!host || typeof host.hidePopover !== 'function') return;
    try {
      if (host.matches?.(':popover-open')) host.hidePopover();
    } catch {
      // 忽略关闭失败。
    }
  }

  function placeHost() {
    const parent = modals.findLast((dialog) => dialog.open) ?? home;
    if (!parent || parent === host.parentNode) return;
    closeHost();
    parent.append(host);
    if (live.length) openHost();
  }

  function modalClosed(event) {
    const dialog = event.currentTarget;
    // 关闭事件中可能已经打开了队列里的下一条阻塞通知。
    if (dialog.open) return;
    modals.splice(modals.indexOf(dialog), 1);
    dialog.removeEventListener('close', modalClosed);
    placeHost();
  }

  function attachToModal(dialog) {
    const index = modals.indexOf(dialog);
    if (index >= 0) modals.splice(index, 1);
    modals.push(dialog);
    dialog.addEventListener('close', modalClosed);
    placeHost();
  }

  function schedule(item) {
    if (item.hold || item.paused || item.timer || item.duration <= 0) return;
    item.startedAt = Date.now();
    item.timer = globalThis.setTimeout(() => {
      item.timer = null;
      dismiss(item);
    }, item.remaining);
  }

  function pause(item) {
    item.paused = true;
    if (!item.timer) return;
    globalThis.clearTimeout(item.timer);
    item.timer = null;
    item.remaining = Math.max(600, item.remaining - (Date.now() - item.startedAt));
  }

  function resume(item) {
    item.paused = false;
    if (item.timer) return;
    schedule(item);
  }

  function reset(item) {
    if (item.timer) {
      globalThis.clearTimeout(item.timer);
      item.timer = null;
    }
    item.remaining = item.duration;
    if (!item.hold && !item.paused) schedule(item);
  }

  function pump() {
    while (live.length < max && waiting.length) mount(waiting.shift());
  }

  function dismiss(item) {
    const index = live.indexOf(item);
    if (index === -1) return;
    live.splice(index, 1);
    if (item.timer) {
      globalThis.clearTimeout(item.timer);
      item.timer = null;
    }
    item.el.classList.remove('is-visible');
    item.el.classList.add('is-leaving');
    const drop = () => item.el.remove?.();
    if (exitMs <= 0 || reduceMotion()) drop();
    else globalThis.setTimeout(drop, exitMs);
    pump();
    if (!live.length && !waiting.length) closeHost();
  }

  function mount(item) {
    openHost();
    build(item);
    host.append(item.el);
    live.push(item);
    const reveal = () => item.el.classList.add('is-visible');
    if (typeof globalThis.requestAnimationFrame === 'function') globalThis.requestAnimationFrame(reveal);
    else reveal();

    item.el.addEventListener('pointerenter', () => pause(item));
    item.el.addEventListener('pointerleave', () => resume(item));
    item.el.addEventListener('focusin', () => pause(item));
    item.el.addEventListener('focusout', () => resume(item));
    refreshIcons();
    schedule(item);
  }

  function show(input) {
    const source = typeof input === 'string' ? { message: input } : (input ?? {});
    const message = source.message == null ? '' : String(source.message);
    const heading = source.heading == null ? '' : String(source.heading);
    if (!message && !heading) return null;

    const tone = TONE_META[source.tone] ? source.tone : 'info';
    const key = `${tone}|${heading}|${message}`;
    const duplicate = live.find((item) => item.key === key) ?? waiting.find((item) => item.key === key);
    if (duplicate) {
      duplicate.count += 1;
      if (duplicate.countEl) {
        duplicate.countEl.hidden = false;
        duplicate.countEl.textContent = `×${duplicate.count}`;
        if (duplicate.headEl) duplicate.headEl.hidden = false;
        duplicate.el.classList.remove('rs-toast--bumped');
        duplicate.el.classList.add('rs-toast--bumped');
      }
      reset(duplicate);
      return duplicate.el ?? null;
    }

    const duration = Number.isFinite(source.duration) ? source.duration : TONE_META[tone].duration;
    const item = {
      tone, key, heading, message,
      details: source.details ? String(source.details) : '',
      duration, remaining: duration, hold: false, paused: false, count: 1, timer: null, startedAt: 0,
    };

    if (waiting.length || live.length >= max) {
      waiting.push(item);
      return null;
    }
    mount(item);
    return item.el;
  }

  function dismissAll() {
    waiting.length = 0;
    for (const item of [...live]) dismiss(item);
  }

  function dispose() {
    waiting.length = 0;
    for (const item of live) {
      if (item.timer) globalThis.clearTimeout(item.timer);
      item.el.remove?.();
    }
    live.length = 0;
    closeHost();
    for (const dialog of modals) dialog.removeEventListener('close', modalClosed);
    modals.length = 0;
    placeHost();
  }

  const api = { show, attachToModal, dismissAll, dispose };
  for (const tone of Object.keys(TONE_META)) {
    api[tone] = (input, options) => show(typeof input === 'string'
      ? { message: input, tone, ...options }
      : { tone, ...(input ?? {}), ...options });
  }
  return api;
}
