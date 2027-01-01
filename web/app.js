'use strict';
const $ = (id) => document.getElementById(id);
const node = (tag, text, cls) => {
  const n = document.createElement(tag);
  if (text != null) n.textContent = text;
  if (cls) n.className = cls;
  return n;
};
const pending = new Map(),
  opened = new Map(),
  questions = new Map(),
  drafts = new Map();
let serial = 0,
  send,
  current,
  defaults,
  sessions = [],
  connecting = true,
  toastTimer,
  frame,
  sideScroll;
const desktop = window.__TAURI__?.core;

const paths = {
  model: 'M12 2L21 7V17L12 22L3 17V7ZM3 7L12 12L21 7M12 12V22',
  pin: 'M9 3H20L18 6V11L21 15H6L9 11V6ZM13 15V22',
  unpin: 'M2 2L22 22M10 3H19L17 6V11M8 8V11L5 15H15M12 15V22',
  trash: 'M3 6H21M9 6V3H15V6M5 6L6 21H18L19 6M10 10V17M14 10V17',
  clip: 'M20 11L11 20A6 6 0 0 1 3 12L13 2A4 4 0 0 1 19 8L9 18A2 2 0 0 1 6 15L15 6',

  stop: 'M6 5H18Q19 5 19 6V18Q19 19 18 19H6Q5 19 5 18V6Q5 5 6 5',
  close: 'M6 6L18 18M6 18L18 6',
  minimize: 'M2 12H22',
  maximize: 'M3 3H21V21H3Z',
  restore: 'M3 7H17V21H3ZM7 7V3H21V17H17',
  dismissWindow: 'M2 2L22 22M22 2L2 22',
  check: 'M4 12L10 18L20 6',
  // 侧栏开关：展开时竖线在 1/3 处通到上下（同 Lucide `panel-left`），折叠时回到左侧短竖线
  sidebar: 'M6 4H18Q21 4 21 7V17Q21 20 18 20H6Q3 20 3 17V7Q3 4 6 4ZM9 4V20',
  sidebarClosed: 'M6 4H18Q21 4 21 7V17Q21 20 18 20H6Q3 20 3 17V7Q3 4 6 4ZM8 8V16',
  fork: 'M8 5A2.5 2.5 0 1 1 3 5A2.5 2.5 0 1 1 8 5ZM21 5A2.5 2.5 0 1 1 16 5A2.5 2.5 0 1 1 21 5ZM14.5 19A2.5 2.5 0 1 1 9.5 19A2.5 2.5 0 1 1 14.5 19ZM5.5 7.5V9Q5.5 12 8.5 12H15.5Q18.5 12 18.5 9V7.5M12 12V16.5',
  write: 'M11 4H5Q3 4 3 6V19Q3 21 5 21H18Q20 21 20 19V12M11 15L8 16L9 13L19 3Q21 1 22 4Z',
  pencil: 'M14 5L19 10M4 15L16 3Q18 1 20 3L21 4Q23 6 21 8L9 20L3 21ZM14 21H21',
  search: 'M17 10A7 7 0 1 1 3 10A7 7 0 1 1 17 10M15 15L21 21',
  folder: 'M2 6Q2 4 4 4H9L11.5 6.5H20Q22 6.5 22 8V18Q22 20 20 20H4Q2 20 2 18ZM2 9H22',
  down: 'M5 9L12 16L19 9',
  right: 'M9 5L16 12L9 19',
  dots: 'M4 12H4.01M12 12H12.01M20 12H20.01',
  image:
    'M6 4H18Q21 4 21 7V17Q21 20 18 20H6Q3 20 3 17V7Q3 4 6 4ZM3 16L9 10L15 16L18 13L21 16M15 8A1.3 1.3 0 1 0 17.6 8A1.3 1.3 0 1 0 15 8',
  doc: 'M6 2H14L19 7V20Q19 22 17 22H6Q4 22 4 20V4Q4 2 6 2ZM14 2V7H19M8 12H15M8 16H14',
  tasks: 'M3 11A9 9 0 1 0 8 4M7 12L11 16L21 5',
  moon: 'M20.5 14A9 9 0 0 1 10 3.5 9 9 0 1 0 20.5 14Z',
  sun: 'M17 12A5 5 0 1 1 7 12A5 5 0 1 1 17 12ZM12 1V3M12 21V23M1 12H3M21 12H23M4 4L5.5 5.5M18.5 18.5L20 20M4 20L5.5 18.5M18.5 5.5L20 4',
  copy: 'M7 15H5Q3 15 3 13V4Q3 2 5 2H14Q16 2 16 4V6M10 8H19Q21 8 21 10V20Q21 22 19 22H10Q8 22 8 20V10Q8 8 10 8Z',
  retry: 'M5 9A8 8 0 1 1 5 16M5 3V9H11',
  terminal: 'M4 5L11 12L4 19M12 19H21',
  plus: 'M12 4V20M4 12H20',
  mic: 'M8 6a4 4 0 0 1 8 0v5a4 4 0 0 1-8 0ZM4.5 11a7.5 7.5 0 0 0 15 0M12 18.5V22',
  send: 'M12 20V4M5 11L12 4L19 11',
  // 新建会话：Lucide `message-circle-plus`（ISC）—— 带加号的对话气泡
  newchat:
    'M2.992 16.342a2 2 0 0 1 .094 1.167l-1.065 3.29a1 1 0 0 0 1.236 1.168l3.413-.998a2 2 0 0 1 1.099.092 10 10 0 1 0-4.777-4.719M8 12h8M12 8v8',
  spinner: 'M21 12A9 9 0 1 1 12 3',
};
function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  svg.classList.add(name);
  const path = document.createElementNS(svg.namespaceURI, 'path');
  path.setAttribute('d', paths[name]);
  if (name === 'dots') path.setAttribute('stroke-width', '3.6');
  svg.append(path);
  return svg;
}
for (const el of document.querySelectorAll('[data-icon]')) {
  const svg = icon(el.dataset.icon);
  if (el.tagName === 'BUTTON') {
    el.append(svg);
    el.title ||= el.getAttribute('aria-label');
  } else el.replaceWith(svg);
}
function iconButton(name, label, run) {
  const b = button('', run);
  b.className = 'icon';
  b.setAttribute('aria-label', label);
  b.title = label;
  b.append(icon(name));
  return b;
}

const systemDark = matchMedia('(prefers-color-scheme: dark)');
function applyTheme() {
  const pref = localStorage.getItem('appearance') || 'system';
  const dark = pref === 'dark' || (pref === 'system' && systemDark.matches);
  document.documentElement.classList.toggle('dark', dark);
  if (devices.ios && desktop && pref !== 'system')
    desktop.invoke('appearance', { dark }).catch(console.warn);
  const toggle = $('theme');
  toggle.replaceChildren(icon(dark ? 'sun' : 'moon'));
  toggle.title = dark ? '切换浅色模式' : '切换深色模式';
  toggle.setAttribute('aria-label', toggle.title);
}
$('theme').onclick = () => {
  localStorage.setItem(
    'appearance',
    document.documentElement.classList.contains('dark') ? 'light' : 'dark',
  );
  applyTheme();
};
systemDark.onchange = applyTheme;
applyTheme();
const ui = new Framework7({
  name: 'Pie',
  theme: devices.ios ? 'ios' : 'md',
  touch: { tapHold: devices.mobile, tapHoldDelay: 480, activeState: false, touchRipple: false },
});
const motion = matchMedia('(prefers-reduced-motion: reduce)');
document.addEventListener('taphold', (e) => {
  const row = e.target.closest('.session button:first-child, .device-item .device-row');
  if (row) row.dispatchEvent(new Event('contextmenu', { cancelable: true }));
});
if (devices.mobile) {
  document.body.classList.add('mobile');
  const ring = $('context');
  ring.removeAttribute('aria-haspopup');
  ring.onmousedown = (e) => e.preventDefault();
  // WKWebView dismisses the keyboard on a synthesized tap even with pointerdown cancelled.
  ring.ontouchend = (e) => {
    if (document.activeElement !== $('input') || !e.cancelable) return;
    e.preventDefault();
    const { clientX, clientY } = e.changedTouches[0];
    if (ring.contains(document.elementFromPoint(clientX, clientY))) ring.click();
  };
  // Move the toolbar with the conversation, including during interactive swipes.
  const main = document.querySelector('main');
  const conversation = node('div');
  conversation.id = 'conversation';
  main.before(conversation);
  conversation.append($('toolbar'), main);
  $('search').hidden = true;
  $('history-filter').hidden = false;
  const title = node('span', $('title').textContent);
  title.id = 'title';
  $('title').replaceWith(title);
  // The whole composer surface is a touch target, including the space below
  // the text. Leave the native textarea's own selection gestures alone.
  $('composer').addEventListener('click', (e) => {
    if (!e.target.closest('button, input, textarea, a, #files')) $('input').focus({ preventScroll: true });
  });
  paths.sidebar = paths.sidebarClosed = 'M3 7H21M3 15H15';
  const viewport = window.visualViewport;
  const scroll = $('scroll');
  // Keep the conversation pinned through every frame of a keyboard resize.
  new ResizeObserver(() => {
    if (!scroll.hidden && $('bottom').hidden) scroll.scrollTop = scroll.scrollHeight;
  }).observe(document.body);
  let fitting = false;
  let lastHeight, lastWidth;
  const fit = () => {
    if (!viewport || viewport.scale !== 1) return;
    // WKWebView may pan the whole page while revealing the keyboard.
    // Undo the pan before the next paint, not after resizing the composer.
    if (window.scrollY || window.scrollX) window.scrollTo(0, 0);
    if (fitting) return;
    fitting = true;
    requestAnimationFrame(() => {
      fitting = false;
      if (viewport.scale !== 1) return;
      const body = document.body;
      const follow = !scroll.hidden && nearBottom(scroll);
      // Some WebViews report the keyboard in one jump. Follow continuous
      // resize events directly instead of restarting a transition every frame.
      if (viewport.height !== lastHeight || viewport.width !== lastWidth) {
        body.classList.toggle('keyboard-step',
          viewport.width === lastWidth && Math.abs(viewport.height - lastHeight) > 100);
        lastHeight = viewport.height;
        lastWidth = viewport.width;
      }
      body.style.setProperty('--viewport-height', viewport.height + 'px');
      body.classList.toggle('keyboard', document.documentElement.clientHeight - viewport.height > 100);
      if (follow) scroll.scrollTop = scroll.scrollHeight;
      if (document.activeElement === $('rename')) $('rename').scrollIntoView({ block: 'nearest' });
    });
  };
  viewport?.addEventListener('resize', fit);
  viewport?.addEventListener('scroll', fit);
  window.addEventListener('scroll', fit);
  fit();
  // Reserve the actual composer height as the draft and attachment list grow.
  new ResizeObserver(([size]) => {
    document.body.style.setProperty('--dock-height', size.target.offsetHeight + 'px');
  }).observe($('dock'));
} else if (desktop && navigator.platform.startsWith('Mac')) {
  document.body.classList.add('mac');
  $('voice').hidden = false;
  for (const header of document.querySelectorAll('header, aside'))
    header.setAttribute('data-tauri-drag-region', '');
} else if (desktop && navigator.platform.startsWith('Win')) {
  document.body.classList.add('windows');
  $('search').title = '搜索会话 (Ctrl+K)';
  $('new').title = '新建会话 (Ctrl+N)';
  for (const header of document.querySelectorAll('header'))
    header.setAttribute('data-tauri-drag-region', '');
  const win = window.__TAURI__.window.getCurrentWindow();
  const caption = node('div');
  caption.id = 'window-controls';
  caption.setAttribute('role', 'group');
  caption.setAttribute('aria-label', '窗口控制');
  const maximize = iconButton('maximize', '最大化', () => win.toggleMaximize());
  caption.append(
    iconButton('minimize', '最小化', () => win.minimize()),
    maximize,
    iconButton('dismissWindow', '关闭窗口', () => win.close()),
  );
  document.body.append(caption);
  const syncMaximized = action(async () => {
    const maximized = await win.isMaximized();
    const label = maximized ? '还原' : '最大化';
    if (label === maximize.title) return;
    maximize.title = label;
    maximize.setAttribute('aria-label', label);
    maximize.replaceChildren(icon(maximized ? 'restore' : 'maximize'));
  });
  window.addEventListener('resize', syncMaximized);
  syncMaximized();

  // showModal makes everything outside the dialog inert, including the caption buttons.
  for (const dialog of document.querySelectorAll('dialog')) {
    dialog.addEventListener('close', () => {
      if (dialog.contains(caption) && !dialog.open)
        (document.querySelector('dialog:modal') || document.body).append(caption);
    });
  }
}

let connection = '正在连接…';
function toast(duration, ...content) {
  const el = $('toast');
  el.replaceChildren(...content);
  el.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (el.hidden = true), duration);
}
function warn(error) {
  toast(5500, error.message || String(error));
}
function action(fn) {
  return (...args) =>
    Promise.resolve()
      .then(() => fn(...args))
      .catch(warn);
}
function button(label, run) {
  const b = node('button', label);
  b.type = 'button';
  b.onclick = action(run);
  return b;
}
function rpc(method, params = {}) {
  const id = ++serial;
  return new Promise((resolve, reject) => {
    const control = method.startsWith('device/');
    const source = control ? '' : devices.selected;
    pending.set(id, { resolve, reject, source, control });
    Promise.resolve()
      .then(() => send({ jsonrpc: '2.0', method, params, id }, source))
      .catch((e) => {
        pending.delete(id);
        reject(e);
      });
  });
}
function disconnect() {
  cancelVoice(true);
  connecting = true;
  connection = '连接已断开';
  document.body.classList.remove('online');
  for (const { reject } of pending.values()) reject(new Error('连接已断开'));
  pending.clear();
  questions.clear();
  showQuestion();
  sidebar();
  controls();
  warn('服务已断开，请重新打开 Pie');
}
async function connect() {
  if (desktop) {
    const events = new desktop.Channel();
    events.onmessage = devices.receive;
    send = (message, device = devices.selected) =>
      desktop.invoke('send', {
        message: device
          ? { jsonrpc: '2.0', method: 'device/send', params: { device, message } }
          : message,
      });
    await desktop.invoke('connect', { events });
  } else {
    const token = location.hash.slice(1) || sessionStorage.getItem('pie');
    if (!token) throw new Error('请打开终端提供的完整链接');
    sessionStorage.setItem('pie', token);
    history.replaceState(null, '', '/');
    const socket = new WebSocket('ws://' + location.host + '/ws');
    socket.onmessage = (e) => receive(JSON.parse(e.data));
    socket.onclose = disconnect;
    await new Promise((resolve, reject) => {
      socket.onopen = () => {
        socket.send(token);
        resolve();
      };
      socket.onerror = () => reject(new Error('连接失败'));
    });
    send = (message) => socket.send(JSON.stringify(message));
  }
  await initialize();
  if (desktop) await devices.setup();
}
const initialized = new Map();
async function initialize() {
  const host = devices.selected;
  const init =
    initialized.get(host) ||
    (await rpc('initialize', {
      protocol_version: 1,
      capabilities: { ui: true, reasoning: true },
    }));
  initialized.set(host, init);
  defaults = init.defaults;
  loadModels(host, init);
  await commands.init();
  connecting = false;
  document.body.classList.add('online');
  await list();
  controls();
}

function loadModels(host, init) {
  // One request per connection. Opening a menu or completing /model never starts a fetch.
  modelLevels = new Map();
  init.catalog ??= rpc('model/list').catch(() => {
    if (init.catalog === request) delete init.catalog;
    return null;
  });
  const request = init.catalog;
  modelCatalog = request.then((catalog) => {
    if (!catalog) return null;
    if (devices.selected === host && init.catalog === request)
      modelLevels = new Map(Object.entries(catalog.thinking_levels || {}));
    return catalog.models;
  });
}

// 活动行只换文案。耗时按「整步」走（`s.stepSince`，在 `step/started` 打点）：
// `正在思考… 3.4s` → `正在调用 bash… 5.1s` 是累加的整步耗时，不随文案清零。
function setInfo(s, text) {
  if (s.info === text) return;
  s.info = text;
}
// 同一批调了多个工具（`parallel_tools` 默认开）时不点名：逐个工具名只会互相刷屏，
// 统一说「正在执行工具…」，配上整步累计的计时，就是这批工具的总耗时。
function toolLabel(s) {
  const calls = Object.values(s.calls || {});
  const running = calls.filter((c) => c.status === 'running');
  const pending = calls.filter((c) => c.status === 'pending');
  if (running.length > 1) return '正在执行工具…';
  if (running.length === 1) return '正在调用 ' + running[0].name;
  if (pending.length > 1) return '正在执行工具…';
  return pending.length === 1 ? '等待执行 ' + pending[0].name : '';
}
function receive(msg, source = '') {
  if (!msg.method) {
    const pair = pending.get(msg.id);
    if (!pair || pair.source !== source) return;
    pending.delete(msg.id);
    msg.error ? pair.reject(new Error(msg.error.message)) : pair.resolve(msg.result);
    return;
  }
  if (msg.method === 'server/disconnected' && !source) return disconnect();
  if (source !== devices.selected || !msg.params) return;
  const p = msg.params,
    s = opened.get(p.session_id);
  if (msg.id != null) {
    questions.set(msg.id, msg);
    showQuestion();
    return;
  }
  if (msg.method === 'ui/dismissed') {
    questions.delete(p.request_id);
    showQuestion();
    return;
  }
  if (!s || p.seq <= s.seq) return;
  s.seq = p.seq;
  const key = p.call_id;
  switch (msg.method) {
    case 'session/renamed':
      s.title = p.title;
      list().catch(warn);
      break;
    case 'input/queued':
      (s.outbox ??= []).push(p);
      s.outbox.sort(byDelivery);
      if (s.posting?.mode === p.mode && s.posting.text === p.text) s.posting = null;
      break;
    case 'input/consumed':
    case 'input/removed':
      s.outbox = s.outbox?.filter((item) => item.input_id !== p.input_id);
      if (p.error) {
        warn(p.error);
        if (!s.turn_id) sync(s).catch(warn);
      }
      break;
    case 'turn/started':
      s.unread = false;
      s.status = 'running';
      s.turn_id = p.turn_id;
      s.stepSince = Date.now();
      setInfo(s, '正在思考…');
      break;
    case 'step/started':
      s.step = p.step;
      s.stepSince = Date.now();
      setInfo(s, '正在思考…');
      break;
    case 'message/started':
      s.draft = { message_id: p.message_id };
      break;
    case 'reasoning/completed':
      // 使用服务端计时，避免合并增量和网络延时影响卡片上的数字。
      if (s.draft?.message_id === p.message_id) s.draft.thoughtMs ??= p.elapsed_ms;
      break;
    case 'message/delta':
    case 'reasoning/delta': {
      if (s.draft?.message_id !== p.message_id) return;
      const field = msg.method === 'message/delta' ? 'text' : 'reasoning';
      s.draft[field] = (s.draft[field] || '') + p.delta;
      setInfo(s, field === 'text' ? '正在回复…' : '正在思考…');
      break;
    }
    case 'message/completed':
      if (s.draft?.message_id === p.message_id) {
        // 结算和 session/state 可能在同一帧，快照会替换消息对象。让下一次 render
        // 直接从当前草稿卡接管展开状态，失败或后台会话的草稿不参与。
        const details = s === current && $('live').querySelector('details');
        if (p.message?.reasoning && details && details.dataset.id === p.message_id)
          details.dataset.completed = '';
        s.draft = null;
      }
      if (p.message) {
        if (p.message.role === 'user') {
          // 同一帧把占位气泡换成历史消息，避免重复播放入场动画。
          if (p.message.input_id) {
            s.outbox = s.outbox?.filter((item) => item.input_id !== p.message.input_id);
          } else if (!p.message.follow_up) s.newInput = p.message;
          if (!p.message.source && s.pendingInput) {
            commitInput(s);
            list(true).catch(warn);
          }
        }
        s.messages.push(p.message);
        if (p.message.role === 'tool') delete s.calls[p.message.call_id];
      }
      break;
    case 'tool/requested':
    case 'tool/started': {
      const waiting = msg.method === 'tool/requested';
      s.calls[key] = { ...p, status: waiting ? 'pending' : 'running' };
      setInfo(s, toolLabel(s));
      break;
    }
    case 'tool/delta': {
      const call = s.calls[key];
      if (call) call.text = ((call.text || '') + p.delta).slice(-65536);
      break;
    }
    case 'tool/completed':
      s.calls[key] = { ...s.calls[key], ...p };
      if (p.status === 'denied') s.denials.set(key, p.text);
      // 一批里还有工具在跑就继续点着，别因为一个完成就把文案清空。
      setInfo(s, toolLabel(s));
      break;
    case 'turn/completed':
      // Only a successful background turn creates an unread reply. A history
      // refresh or a tool's intermediate message must never recreate the dot.
      s.unread = p.status === 'completed' && s !== current;
      s.pendingInput = null;
      if (p.status !== 'completed') for (const item of s.outbox || []) item.mode = 'queue';
      s.status = 'idle';
      s.turn_id = null;
      s.draft = null;
      s.calls = Object.create(null);
      s.stepSince = null;
      setInfo(
        s,
        { failed: '请求失败', cancelled: '已停止', max_steps_reached: '已达到步数上限' }[
          p.status
        ] || '',
      );
      if (p.error) warn(p.error);
      sync(s).then(list).catch(warn);
      break;
    case 'session/closed':
    case 'session/deleted':
      opened.delete(p.session_id);
      if (current === s) select();
      list().catch(warn);
      break;
    case 'model/changed':
      s.model = p.current;
      break;
    case 'thinking/changed':
      s.thinking = p.current;
      break;
    case 'cwd/changed':
      s.cwd = p.current;
      break;
    case 'usage/updated':
      s.usage = p.usage;
      s.context_tokens = p.context_tokens;
      break;
    case 'context/compacted':
    case 'context/cleared':
      s.context_tokens = null;
      break;
    case 'history/changed':
      sync(s).catch(warn);
      break;
    case 'ui/notice':
      warn(p.text);
      break;
    case 'ui/progress':
      if (p.text) setInfo(s, p.text);
      break;
    case 'ui/status':
      s.statuses[p.key] = p.text;
      break;
    case 'tab/opened':
    case 'tab/updated':
      s.tabs[p.key] = p.tab;
      break;
    case 'tab/closed':
      delete s.tabs[p.key];
      break;
    case 'tab/focused':
      if (s === current && !commands.inAgent()) action(() => commands.tab(s, p.key))();
      break;
  }
  if (current === s) {
    if (msg.method.startsWith('task/') && taskSearchOpen()) refreshTaskSearch();
    if (!commands.inAgent() && msg.method.startsWith('turn/')) commands.hide();
    if (msg.method.startsWith('tab/')) commands.renderTab();
    if (['message/delta', 'reasoning/delta', 'tool/delta'].includes(msg.method)) updateStream();
    else if (msg.method.startsWith('ui/') || msg.method === 'step/started') updateActivity();
    else schedule();
  }
  if (msg.method.startsWith('turn/') || msg.method === 'session/closed') sidebar();
}
// showModal() normally selects the first control (often the close button).
// Keep focus inside the dialog, with no action selected until keyboard navigation.
function showDialog(dialog) {
  if (!dialog.open) {
    dialog.showModal();
    const caption = $('window-controls');
    if (caption) dialog.append(caption);
  }
  dialog.focus({ preventScroll: true });
}
function showQuestion() {
  const q = $('question'),
    next = questions.values().next().value;
  if (q.open && q.dataset.id === String(next?.id)) return;
  if (q.open) q.close();
  $('choices').replaceChildren();
  if (!next) return;
  q.dataset.id = next.id;
  const p = next.params;
  q.querySelector('small').textContent =
    p.from + ' · ' + (opened.get(p.session_id)?.title || p.session_id);
  q.querySelector('h2').textContent = p.prompt;
  q.querySelector('p').textContent = p.detail || '';
  function reply(value) {
    if (!questions.delete(next.id)) return;
    send({ jsonrpc: '2.0', id: next.id, result: value });
    showQuestion();
  }
  if (next.method === 'ui/input') {
    const field = node('input');
    field.type = p.secret ? 'password' : 'text';
    field.autocomplete = 'off';
    $('choices').append(field, node('button', '确定'));
    $('reply').onsubmit = (e) => {
      e.preventDefault();
      reply(field.value);
    };
  } else {
    $('reply').onsubmit = (e) => e.preventDefault();
    for (const c of p.options)
      $('choices').append(
        button(c.label + (c.description ? ' · ' + c.description : ''), () => reply(c.value)),
      );
  }
  $('dismiss').onclick = () => reply(null);
  q.oncancel = (e) => {
    e.preventDefault();
    reply(null);
  };
  showDialog(q);
}

async function pin(entry) {
  await rpc(entry.pinned ? 'session/unpin' : 'session/pin', { session_id: entry.session_id });
  await list(true);
}
async function removeSession(entry) {
  const session_id = entry.session_id;
  if (opened.get(session_id)?.sending) throw new Error('正在提交，请稍后再删除');
  try {
    await rpc('session/delete', { session_id });
  } catch (error) {
    if (error.message === 'busy') throw new Error('请先结束当前回合和子任务，再删除会话');
    throw error;
  }
  opened.delete(session_id);
  if (current?.session_id === session_id) select(null);
  await list(true);
}

async function list(animate = false, background = false) {
  const rows = (await rpc('session/list')).sessions;
  rows.sort((a, b) => Number(b.pinned) - Number(a.pinned));
  if (background && JSON.stringify(rows) === JSON.stringify(sessions)) return;
  sessions = rows;
  sidebar(animate === true);
}
let selectionTimer,
  sidebarPending = false;
// A second click on a title starts editing without navigating away from the current chat.
document.addEventListener('pointerdown', () => clearTimeout(selectionTimer), true);
function sidebar(animate = false) {
  const nav = $('sessions');
  const query = $('filter').value.trim().toLowerCase();
  // Keep the menu anchor and inline editor attached during background updates.
  sidebarPending = nav.contains($('rename')) || p.matches('.session-menu[open]');
  if (sidebarPending) return;
  const old = new Map();
  if (animate && !matchMedia('(prefers-reduced-motion: reduce)').matches)
    for (const el of nav.querySelectorAll('.session'))
      old.set(el.dataset.id, el.getBoundingClientRect().top);
  const content = document.createDocumentFragment();
  const midnight = new Date();
  midnight.setHours(0, 0, 0, 0);
  const yesterday = new Date(midnight);
  yesterday.setDate(midnight.getDate() - 1);
  const week = new Date(midnight);
  week.setDate(midnight.getDate() - 6);
  let group;
  for (const entry of sessions) {
    const id = entry.session_id,
      s = opened.get(id);
    const title = s?.title || entry.title || '新会话';
    if (query && !title.toLowerCase().includes(query) && !id.toLowerCase().includes(query)) continue;
    const time = new Date(entry.activity_at ?? entry.mtime * 1000);
    const label = entry.pinned
      ? '置顶'
      : time >= midnight
        ? '今天'
        : time >= yesterday
          ? '昨天'
          : time >= week
            ? '过去 7 天'
            : '更早';
    if (group !== label) {
      const heading = node('div', label, 'group row');
      if (!group) heading.append(iconButton('retry', '刷新会话', list));
      content.append(heading);
      group = label;
    }
    const row = node('div', null, 'session row');
    row.dataset.id = id;
    const busy = s ? !!(s.turn_id || s.sending || s.pendingInput) : entry.running;
    const b = button('', (e) => {
      if (p.open) return;
      if (devices.mobile || !e.detail || busy || e.pointerType === 'touch') return openSession(id);
      if (e.detail === 1) selectionTimer = setTimeout(() => openSession(id).catch(warn), 240);
    });
    b.append(node('span', title));
    b.title = title + ' · ' + time.toLocaleString() + (busy ? '' : ' · 双击重命名');
    b.ondblclick = () => rename(id, b);
    b.onkeydown = (e) => {
      if (e.key === 'F2') {
        e.preventDefault();
        rename(id, b);
      }
    };
    if (current?.session_id === id) {
      row.classList.add('selected');
      b.setAttribute('aria-current', 'true');
    }
    const running = !connecting && (s ? !!s.turn_id : !!entry.running);
    const unread = !running && s?.unread && s !== current;
    row.classList.toggle('busy', running);
    row.classList.toggle('unread', !!unread);
    if (running || unread)
      b.setAttribute('aria-label', title + (running ? '，正在回复' : '，有新回复'));
    const fork = forkButton(id);
    const del = iconButton('trash', '删除', () => removeSession(entry));
    del.disabled = busy;
    const actions = [
      iconButton(entry.pinned ? 'unpin' : 'pin', entry.pinned ? '取消置顶' : '置顶', () =>
        pin(entry),
      ),
      fork,
      del,
    ];
    row.append(b);
    if (devices.mobile) {
      const edit = iconButton('pencil', '重命名', () => rename(id, b));
      edit.disabled = busy;
      actions.unshift(edit);
      row.toggleAttribute('data-pinned', !!entry.pinned);
      b.removeAttribute('title');
      b.ondblclick = null;
      b.setAttribute('aria-haspopup', 'menu');
      const show = () => {
        if (p.open || !b.isConnected || nav.closest('[inert]')) return;
        sessionMenu(row, title, actions);
      };
      b.oncontextmenu = (e) => {
        e.preventDefault();
        show();
      };
      if (row.classList.contains('selected')) {
        const more = iconButton('dots', '会话操作', show);
        more.className = 'session-more';
        more.setAttribute('aria-haspopup', 'menu');
        row.append(more);
      }
    } else row.append(...actions);
    content.append(row);
  }
  if (!group) content.append(node('div', query ? '没有匹配的会话' : '暂无会话', 'group'));
  // Keep the spinner, focus and hover state of rows that did not change.
  reconcile(nav, content);
  if (old.size)
    for (const el of nav.querySelectorAll('.session')) {
      const dy = old.get(el.dataset.id) - el.getBoundingClientRect().top;
      if (dy)
        el.animate([{ transform: 'translateY(' + dy + 'px)' }, { transform: 'none' }], {
          duration: 190,
          easing: 'ease-out',
        });
    }
  updateSideThumb();
}
function sessionMenu(row, title, actions) {
  const rect = row.getBoundingClientRect();
  const box = panel(title, row);
  p.classList.add('session-menu');
  p.classList.toggle('selected', row.classList.contains('selected'));
  for (const item of actions) {
    const option = button(item.title, () => {
      p.close();
      item.click();
    });
    option.disabled = item.disabled;
    option.prepend(item.firstElementChild.cloneNode(true));
    box.append(option);
  }
  // Measure inside the safe area. Leave the row in place and scroll only
  // the actions if neither side can fit them all (e.g. landscape).
  const bounds = p.getBoundingClientRect();
  const top = Math.max(0, Math.min(rect.top - bounds.top, bounds.height - rect.height));
  const bottom = bounds.height - top - rect.height;
  const below = top < box.scrollHeight + 16 && bottom > top;
  p.style.setProperty('--row-top', top + 'px');
  p.style.setProperty('--row-height', rect.height + 'px');
  p.style.setProperty('--row-width', rect.width + 16 + 'px');
  p.classList.toggle('below', below);
  p.style.setProperty('--menu-room', Math.max(0, (below ? bottom : top) - 16) + 'px');
  row.classList.add('lifted');
  p.classList.add('shown');
  p.addEventListener('close', () => {
    row.classList.remove('lifted');
    if (sidebarPending) sidebar();
  }, { once: true });
}
async function sync(s) {
  const state = await rpc('session/state', { session_id: s.session_id, include_history: true });
  if (state.seq >= s.seq) {
    const turnChanged = s.turn_id !== state.turn_id;
    state.calls = Object.assign(Object.create(null), state.calls);
    Object.assign(s, state);
    for (const request of state.pending || []) questions.set(request.id, request);
    showQuestion();
    if (s.turn_id && !s.stepSince) {
      s.stepSince = Date.now();
      setInfo(s, toolLabel(s) || (s.draft?.text ? '正在回复…' : '正在思考…'));
    }
    if (turnChanged) sidebar();
  }
  if (s === current) schedule();
}
// 主会话保持订阅，切换子任务只替换正在显示的对话。
const conversationKey = () => commands.agentPath() || current?.session_id;
function saveConversation() {
  cancelVoice(true);
  if (frame) cancelAnimationFrame(frame);
  frame = null;
  endRename();
  const key = conversationKey();
  drafts.set(key, $('input').value);
  if (current && !$('scroll').hidden) {
    current.positions ??= new Map();
    current.positions.set(key, capturePosition(true));
  }
}
function showConversation(data) {
  resetPreviews();
  const path = commands.agentPath();
  const crumbs = $('breadcrumbs');
  crumbs.hidden = !path;
  $('title').hidden = !!path;
  crumbs.replaceChildren();
  if (path) {
    crumbs.append(button('主对话', commands.back));
    const parts = path.split('/');
    for (let i = 1; i < parts.length; i++) {
      const target = '/' + parts.slice(0, i + 1).join('/');
      const item =
        i === parts.length - 1
          ? node('strong', parts[i])
          : button(parts[i], () => commands.tab(current, target));
      crumbs.append(icon('right'), item);
    }
    crumbs.lastElementChild.setAttribute('aria-current', 'page');
  }
  for (const id of ['add', 'context', 'model', 'activity']) $(id).hidden = !!path;
  $('input').placeholder = path ? '给 ' + path.split('/').pop() + ' 发消息' : '给 Pie 发消息';
  $('input').value = drafts.get(conversationKey()) || '';
  renderFiles();
  resizeInput();
  $('live').replaceChildren();
  renderMessages(data, true);
  if (path) crumbs.scrollLeft = crumbs.scrollWidth;
}
function select(s, keepSidebar = false) {
  // A reconnect can restore a session underneath the iOS device picker.
  const picker = $('panel').open && $('panel').querySelector('.device-list');
  if (compact.matches && !keepSidebar && !picker) fold(true);
  if (current === s && !$('scroll').hidden && !commands.inAgent()) return;
  saveConversation();
  commands.reset();
  if ($('panel').open && !picker) $('panel').close();
  current = s;
  if (s) s.unread = false;
  sidebar();
  showConversation(s);
}
const forking = new Set();
function forkBusy(id) {
  const s = opened.get(id);
  return forking.has(id) || !!(s?.turn_id || s?.sending || s?.pendingInput);
}
function forkButton(id, afterMessage) {
  const label = afterMessage == null ? '派生新会话' : '从此处派生新会话';
  const b = iconButton('fork', label, async () => {
    if (forkBusy(id)) return;
    forking.add(id);
    b.disabled = true;
    controls();
    try {
      await openSession(id, { fork: { after_message: afterMessage } });
    } finally {
      forking.delete(id);
      b.disabled = forkBusy(id);
      controls();
      sidebar();
    }
  });
  b.classList.add('fork-session');
  b.disabled = forkBusy(id);
  return b;
}
async function openSession(id, { fork, keepSidebar } = {}) {
  clearTimeout(selectionTimer);
  if (!fork && opened.has(id)) {
    select(opened.get(id), keepSidebar);
    return;
  }
  const method = fork ? 'session/fork' : id ? 'session/resume' : 'session/new';
  const s = await rpc(method, { session_id: id, ...fork });
  s.messages = [];
  s.denials = new Map();
  s.calls = Object.assign(Object.create(null), s.calls);
  opened.set(s.session_id, s);
  await rpc('event/subscribe', { session_id: s.session_id, events: ['*'], coalesce_ms: 35 });
  await sync(s);
  // A setting can materialize the initial session while the user is composing.
  const initial = !current && !id;
  if (initial) {
    drafts.set(s.session_id, $('input').value);
    fileDrafts.set(s.session_id, staged());
    fileDrafts.delete(undefined);
  }
  select(s, keepSidebar);
  if (initial) drafts.delete(undefined);
  await list();
  return s;
}
let creating;
async function active() {
  if (current) return current;
  creating ??= openSession().finally(() => (creating = null));
  return creating;
}
// Selected files stay in the WebView until submit. Workspace entries only carry a path.
const fileDrafts = new Map();
const staged = () => (commands.inAgent() ? [] : fileDrafts.get(current?.session_id) || []);
const chunkSize = 384 * 1024;
const imageName = /\.(png|jpe?g|gif|webp|bmp)$/i;
function attach(items) {
  if (commands.inAgent()) return warn('请返回主对话添加附件');
  if (current?.sending || current?.pendingInput) return warn('请等当前消息提交完成');
  const files = staged();
  let size = files.reduce((sum, item) => sum + item.size, 0);
  for (const item of items) {
    if (files.length >= 12 || size + item.size > 32 * 1024 * 1024) {
      warn('每条消息最多 12 个附件，合计 32 MiB');
      break;
    }
    if (!item.workspace && !item.size) {
      warn(item.name + ' 是空文件');
      continue;
    }
    if (item.workspace && files.some((f) => f.workspace && f.name === item.name)) continue;
    files.push({
      ...item,
      url: item.file && imageName.test(item.name) ? URL.createObjectURL(item.file) : null,
    });
    size += item.size;
  }
  fileDrafts.set(current?.session_id, files);
  renderFiles();
  controls();
  $('input').focus();
}
function localFiles(files) {
  attach(Array.from(files, (file) => ({ file, name: file.name, size: file.size })));
}
$('browse').onclick = () => $('picker').click();
$('picker').onchange = () => {
  if (!$('picker').files.length) return;
  localFiles($('picker').files);
  $('picker').value = '';
};
$('input').onpaste = (e) => {
  if (e.clipboardData.files.length) {
    e.preventDefault();
    localFiles(e.clipboardData.files);
  }
};
document.ondragover = (e) => {
  if (!e.dataTransfer.types.includes('Files')) return;
  e.preventDefault();
  if (!document.querySelector('dialog[open]')) $('composer').classList.add('drag');
};
document.ondragleave = (e) => {
  if (!e.relatedTarget) $('composer').classList.remove('drag');
};
document.ondrop = (e) => {
  e.preventDefault();
  $('composer').classList.remove('drag');
  if (!document.querySelector('dialog[open]') && e.dataTransfer.files.length)
    localFiles(e.dataTransfer.files);
};
function clearFiles(id) {
  for (const f of fileDrafts.get(id) || []) if (f.url) URL.revokeObjectURL(f.url);
  fileDrafts.delete(id);
}
function sizeLabel(n) {
  if (n < 1024) return n + ' B';
  if (n < 1048576) return Math.ceil(n / 1024) + ' KB';
  return (n / 1048576).toFixed(1) + ' MB';
}
async function workspace() {
  const s = await active(),
    cwd = s.cwd;
  const box = panel('添加工作区文件');
  const input = node('input'),
    list = node('div', null, 'file-list');
  input.type = 'search';
  input.placeholder = '搜索文件';
  input.setAttribute('aria-label', '搜索文件');
  box.append(input, node('small', cwd), list);
  input.focus();
  list.textContent = '正在读取…';
  const result = await rpc('workspace/files', { session_id: s.session_id });
  if (!box.contains(input)) return;
  if (result.truncated) box.append(node('small', '仅显示前 20,000 个文件'));
  input.oninput = () => {
    list.replaceChildren();
    const query = input.value.trim().toLowerCase();
    for (const name of result.files
      .filter((path) => path.toLowerCase().includes(query))
      .slice(0, 100)) {
      const b = button(name, () => {
        if (s !== current || s.cwd !== cwd) throw new Error('工作目录已更改');
        $('panel').close();
        attach([{ name, workspace: true, cwd, size: 0 }]);
      });
      b.prepend(icon('doc'));
      list.append(b);
    }
    if (!list.childElementCount) list.textContent = '没有匹配的文件';
  };
  input.oninput();
}
async function historyImage(s, id) {
  const target = commands.agentPath();
  const chunks = [];
  let offset = 0,
    mime,
    size;
  do {
    const part = await rpc('attachment/preview', {
      session_id: s.session_id,
      attachment_id: id,
      target: target || undefined,
      offset,
    });
    if (part.offset <= offset || s !== current || target !== commands.agentPath())
      throw new Error('图片预览已中断');
    chunks.push(Uint8Array.from(atob(part.data), (c) => c.charCodeAt(0)));
    ({ offset, mime, size } = part);
  } while (offset < size);
  return URL.createObjectURL(new Blob(chunks, { type: mime }));
}
// Only load images near the viewport. Reuse their URLs across streamed updates.
const previews = new Map();
const observer = new IntersectionObserver(
  (entries) => {
    for (const { target: img, isIntersecting } of entries) {
      if (!isIntersecting || !img.isConnected) continue;
      observer.unobserve(img);
      const id = img.dataset.id;
      if (!previews.has(id)) previews.set(id, historyImage(current, id));
      previews
        .get(id)
        .then((url) => {
          img.src = url;
        })
        .catch(() => {
          img.alt = '图片不可用';
        });
    }
  },
  { root: $('scroll'), rootMargin: '120px' },
);
function resetPreviews() {
  observer.disconnect();
  for (const pending of previews.values())
    pending.then((url) => URL.revokeObjectURL(url)).catch(() => {});
  previews.clear();
}
function attachmentRow(items, editable) {
  const row = node('div', null, 'attachments');
  for (const item of items) {
    const tile = node('div', null, 'attachment');
    tile.title = item.name;
    if (item.url || (item.id && item.mime?.startsWith('image/'))) {
      tile.classList.add('picture');
      const img = node('img');
      img.alt = item.name;
      if (item.url) img.src = item.url;
      else {
        img.dataset.id = item.id;
        observer.observe(img);
      }
      const preview = button('', async () => {
        const url = img.src || (await previews.get(item.id));
        if (!img.isConnected) return;
        if (!url) throw new Error('暂时无法预览');
        const full = node('img');
        full.src = url;
        full.alt = item.name;
        const box = panel(item.name);
        box.append(full);
      });
      preview.setAttribute('aria-label', '预览 ' + item.name);
      preview.append(img);
      tile.append(preview);
    } else {
      const ref = item.workspace || item.mime === 'workspace';
      const label = node('div');
      label.append(
        node('span', item.name),
        node('small', ref ? '工作区引用' : sizeLabel(item.size)),
      );
      tile.append(icon(ref ? 'folder' : 'doc'), label);
    }
    if (editable) {
      const del = iconButton('close', '移除 ' + item.name, () => {
        if (current?.sending || current?.pendingInput) return;
        items.splice(items.indexOf(item), 1);
        if (item.url) URL.revokeObjectURL(item.url);
        renderFiles();
        controls();
      });
      tile.append(del);
    }
    row.append(tile);
  }
  return row;
}
function renderFiles() {
  $('files').replaceChildren();
  if (staged().length) $('files').append(attachmentRow(staged(), true));
}
function base64(blob) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result.split(',')[1]);
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(blob);
  });
}
function commitInput(s, input = s.pendingInput) {
  if (!input) return;
  const id = s.session_id;
  if (drafts.get(id) === input.text) drafts.delete(id);
  clearFiles(id);
  s.pendingInput = null;
  if (s === current && !commands.inAgent()) {
    if ($('input').value === input.text) $('input').value = '';
    renderFiles();
    resizeInput();
    controls();
  }
}
function followMode(s, opposite) {
  const mode = s?.follow_up || 'steer';
  return opposite ? (mode === 'steer' ? 'queue' : 'steer') : mode;
}
function cancelTurn(s) {
  return rpc('turn/cancel', { session_id: s.session_id, turn_id: s.turn_id });
}
async function submit(retry = false, message, opposite = false) {
  const text = message ?? $('input').value,
    items = retry || message != null ? [] : staged().slice();
  if (connecting || (!retry && !text.trim() && !items.length && !current?.turn_id)) return;
  const s = await active(),
    session_id = s.session_id;
  const turn_id = s.turn_id;
  if (s.sending || s.pendingInput || (turn_id && retry)) return;
  if (turn_id && !text.trim() && !items.length) return cancelTurn(s);
  const mode = turn_id && followMode(s, opposite);
  if (mode) {
    s.posting = { mode, text, files: items.map((f) => f.name) };
    if (current === s && !commands.inAgent()) {
      renderOutbox(s);
      $('scroll').scrollTop = $('scroll').scrollHeight;
    }
  }
  s.sending = true;
  const attachments = [],
    workspace_files = [];
  let accepted = false;
  try {
    if (!mode) setInfo(s, '正在提交…');
    controls();
    for (const f of items) {
      if (f.workspace) {
        if (f.cwd !== s.cwd) throw new Error('工作目录已更改，请重新添加 ' + f.name);
        workspace_files.push(f.name);
        continue;
      }
      let attachment_id;
      for (let offset = 0; offset < f.size;) {
        if (!mode)
          setInfo(s, '正在传输 ' + f.name + ' · ' + Math.floor((offset / f.size) * 100) + '%');
        controls();
        const data = await base64(f.file.slice(offset, offset + chunkSize));
        const part = await rpc('attachment/upload', {
          session_id,
          attachment_id,
          name: f.name,
          size: f.size,
          offset,
          data,
        });
        if (!attachment_id) {
          attachment_id = part.attachment_id;
          attachments.push(attachment_id);
        }
        offset = part.offset;
      }
    }
    // 子任务里的 /send main 只发送命令参数，不能清空主对话的草稿和附件。
    if (!mode && !retry && message == null) s.pendingInput = { text };
    if (!mode) setInfo(s, '正在提交…');
    controls();
    await rpc(mode ? 'turn/' + mode : retry ? 'turn/retry' : 'turn/start', {
      session_id,
      turn_id,
      input: text,
      attachments,
      workspace_files,
    });
    accepted = true;
    if (mode && message == null) commitInput(s, { text });
  } catch (error) {
    if (mode && error.message === '过期的 turn_id')
      throw new Error('回合已结束，消息未发送，请重新发送');
    throw error;
  } finally {
    if (mode) {
      s.posting = null;
      if (s === current) schedule();
    }
    if (!accepted) {
      s.pendingInput = null;
      if (!mode) setInfo(s, '');
      for (const attachment_id of attachments)
        rpc('attachment/remove', { session_id, attachment_id }).catch(() => {});
    }
    s.sending = false;
    if (!mode && s.info === '正在提交…') setInfo(s, '');
    controls();
  }
}

function copyButton(text, label = false) {
  const b = iconButton('copy', '复制', async () => {
    await navigator.clipboard.writeText(typeof text === 'function' ? text() : text);
    b.replaceChildren(icon('check'));
    if (label) b.append('已复制');
    setTimeout(() => {
      b.replaceChildren(icon('copy'));
      if (label) b.append('复制');
    }, 1600);
  });
  if (label) {
    b.className = '';
    b.append('复制');
  }
  return b;
}
// Inline spans inside a paragraph or a table cell: `code` and **bold**.
function inline(el, text) {
  for (const token of text.split(/(\x60[^\x60\n]+\x60|\*\*[^*]+\*\*)/g)) {
    if (token.startsWith('`') && token.endsWith('`'))
      el.append(node('code', token.slice(1, -1)));
    else if (token.startsWith('**') && token.endsWith('**'))
      el.append(node('strong', token.slice(2, -2)));
    else el.append(token);
  }
  return el;
}
// A markdown table starts at a `| a | b |` line followed by a `|---|:--:|` divider.
function tableAt(lines, j) {
  const divider = lines[j + 1];
  return (
    !!lines[j]?.includes('|') &&
    !!divider?.includes('|') &&
    /^\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?$/.test(divider.trim())
  );
}
// Split one row into cells; a `|` inside a `code` span is content, not a separator.
function cells(line) {
  const out = [];
  let cur = '',
    code = false;
  const row = line.trim().replace(/^\|/, '');
  for (let i = 0; i < row.length; i++) {
    const ch = row[i];
    if (ch === '\\' && (row[i + 1] === '|' || row[i + 1] === '\\')) {
      const next = row[++i];
      cur += next === '|' ? next : ch + next;
      continue;
    }
    if (ch === '`') code = !code;
    if (ch === '|' && !code) {
      out.push(cur.trim());
      cur = '';
      if (i === row.length - 1) return out;
    } else cur += ch;
  }
  out.push(cur.trim());
  return out;
}
function table(lines) {
  const wrap = node('div', null, 'table');
  const el = node('table');
  const align = cells(lines[1]).map((c) =>
    c.startsWith(':') && c.endsWith(':')
      ? 'center'
      : c.endsWith(':')
        ? 'right'
        : c.startsWith(':')
          ? 'left'
          : '',
  );
  const put = (tr, tag, i, text) => {
    const cell = node(tag);
    if (align[i]) cell.style.textAlign = align[i];
    tr.append(inline(cell, text ?? ''));
  };
  const head = cells(lines[0]);
  const thead = node('thead');
  const htr = node('tr');
  head.forEach((text, i) => put(htr, 'th', i, text));
  thead.append(htr);
  const tbody = node('tbody');
  for (const line of lines.slice(2)) {
    const row = cells(line);
    const tr = node('tr');
    for (let i = 0; i < head.length; i++) put(tr, 'td', i, row[i]);
    tbody.append(tr);
  }
  el.append(thead, tbody);
  wrap.append(el);
  return wrap;
}
// Appending to the text node preserves selections. The tool buffer can also
// drop old output at its size limit, in which case replace the text.
function streamText(el, text) {
  const first = el.firstChild;
  if (first?.nodeType === Node.TEXT_NODE && text.startsWith(first.data)) {
    if (first.length < text.length) first.appendData(text.slice(first.length));
  } else el.textContent = text;
}
// Session rows and Markdown blocks are flat lists with self-contained actions.
function reconcile(parent, content) {
  const children = Array.from(content.children);
  children.forEach((next, i) => {
    const old = parent.children[i];
    if (!old) return parent.append(next);
    if (old.isEqualNode(next)) return;
    if (old.matches('p') && next.matches('p') && !old.children.length && !next.children.length)
      streamText(old, next.textContent);
    else if (
      old.matches('.block') &&
      next.matches('.block') &&
      old.firstChild.isEqualNode(next.firstChild)
    )
      streamText(old.lastChild, next.lastChild.textContent);
    else old.replaceWith(next);
  });
  while (parent.childElementCount > children.length) parent.lastElementChild.remove();
}
function prose(text) {
  const el = node('article', null, 'assistant');
  // Model output stays text, including inside code blocks.
  for (const [i, part] of text.split('```').entries()) {
    if (i % 2) {
      const header = part.match(/^([^`\n]{0,48})\n/);
      const code = part.slice(header?.[0].length || 0).replace(/\n$/, '');
      const block = node('div', null, 'block');
      const row = node('div', header?.[1].trim() || '代码', 'row');
      const pre = node('pre', code);
      row.append(copyButton(() => pre.textContent, true));
      block.append(row, pre);
      el.append(block);
      continue;
    }
    for (const chunk of part
      .trim()
      .replace(/^(#{1,6} .+)$/gm, '$1\n')
      .split(/\n\s*\n|\n(?=#{1,6} )/)) {
      if (!chunk) continue;
      const lines = chunk.split('\n');
      let para = [];
      const flush = () => {
        if (!para.length) return;
        const body = para.join('\n');
        para = [];
        const heading = body.match(/^(#{1,6}) +/);
        const section = node(heading ? 'h' + Math.min(4, heading[1].length + 1) : 'p');
        inline(section, body.slice(heading?.[0].length || 0));
        el.append(section);
      };
      for (let j = 0; j < lines.length; j++) {
        if (!tableAt(lines, j)) {
          para.push(lines[j]);
          continue;
        }
        flush();
        let end = j + 2;
        while (end < lines.length && lines[end].includes('|')) end++;
        el.append(table(lines.slice(j, end)));
        j = end - 1;
      }
      flush();
    }
  }
  return el;
}
function card(title, text, status, symbol = 'doc') {
  const d = node('details', null, status);
  const summary = node('summary');
  summary.append(icon(symbol), node('span', title), icon('right'));
  d.append(summary, node('pre', text));
  return d;
}
// The TUI summary is flattened and capped at 240 characters. Only decode the
// original arguments when the user expands the call, including historical calls.
function toolArgument(args) {
  let value = args;
  if (typeof args === 'string') {
    try {
      value = JSON.parse(args);
    } catch {
      return args;
    }
  }
  for (const key of ['path', 'command', 'code']) {
    if (typeof value?.[key] === 'string') return value[key];
  }
  return typeof args === 'string' ? args : JSON.stringify(args ?? {});
}
function toolCard(c) {
  const status = c.status?.timeout != null ? 'timeout' : c.status || 'pending';
  const label = {
    pending: '等待执行',
    running: '执行中',
    success: '完成',
    failed: '失败',
    timeout: '超时',
    denied: '已拒绝',
    cancelled: '已停止',
  }[status];
  const symbol =
    {
      bash: 'terminal',
      safe_bash: 'terminal',
      read: 'doc',
      edit: 'write',
      writ: 'write',
      write: 'write',
      grep: 'search',
      find: 'search',
      ls: 'folder',
      task: 'tasks',
    }[c.name] || 'doc';
  const name = c.name || '工具';
  const prefix = name + ' · ';
  const brief = c.summary ?? toolArgument(c.arguments);
  const hasImage = c.attachments?.some((a) => a.mime?.startsWith('image/'));
  const d = card(prefix + brief, c.text || '', status, hasImage ? 'image' : symbol);
  if (c.attachments?.length) {
    d.classList.add('tool-attachments');
    d.append(attachmentRow(c.attachments, false));
    d.open = true;
  }
  const header = d.firstChild;
  header.title = label;
  header.setAttribute('aria-description', label);
  d.ontoggle = () => {
    const argument = d.open ? toolArgument(c.arguments) : brief;
    header.querySelector('span').textContent = prefix + (argument || brief);
  };
  return d;
}

// During token streaming only the current draft changes. Keep scroll and expanded cards intact.
// 离底多远以内算「贴底」：跟随新消息与「回到底部」按钮的显隐共用这一条阈值。
const nearBottom = (scroll) =>
  scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 90;
// 滚上去了就把那枚圆形按钮浮出来；轨迹视图里不显示。
function updateBottom() {
  const scroll = $('scroll');
  $('bottom').hidden = scroll.hidden || nearBottom(scroll);
}
const streamingTools = new Map();
function updateStream() {
  if (frame || commands.inAgent() || $('scroll').hidden) return;
  frame = requestAnimationFrame(() => {
    frame = null;
    const scroll = $('scroll');
    const follow = nearBottom(scroll);
    for (const [id, pre] of streamingTools) {
      const text = current?.calls?.[id]?.text;
      if (text != null) streamText(pre, text);
    }
    renderDraft();
    if (follow) scroll.scrollTop = scroll.scrollHeight;
    updateActivity();
    updateBottom();
  });
}
function renderDraft() {
  const draft = current?.draft;
  const live = $('live');
  // 正文流式更新时保留同一张思考卡，避免丢失滚动位置和选区。
  const details = live.querySelector('details');
  if (draft?.reasoning && draft.text) {
    if (details?.dataset.id !== draft.message_id) {
      const thought = card(thoughtTitle(draft.thoughtMs), draft.reasoning);
      thought.dataset.id = draft.message_id;
      live.replaceChildren(thought);
    } else if (details.lastChild.textContent !== draft.reasoning) {
      details.lastChild.textContent = draft.reasoning;
    }
  } else details?.remove();
  const body = live.querySelector('article');
  if (!draft?.text) body?.remove();
  else if (body) reconcile(body, prose(draft.text));
  else live.append(prose(draft.text));
  if (live.childElementCount) $('welcome').hidden = true;
}
function capturePosition(switching = false) {
  const scroll = $('scroll');
  const cards = switching ? 'details' : '#feed details, #live details[data-completed]';
  return {
    follow: nearBottom(scroll),
    top: scroll.scrollTop,
    expanded: Array.from(scroll.querySelectorAll(cards), (d) => {
      if (d.open) return d.querySelector('pre').scrollTop;
      // Only preserve an explicit fold once the preview has arrived.
      return d.classList.contains('tool-attachments') ? false : null;
    }),
  };
}
// 只在聊天流尾部显示未消费的输入，不参与 feed 的不可变前缀或 live 的增量更新。
const agentOutbox = new Map();
const byDelivery = (a, b) => Number(a.mode === 'queue') - Number(b.mode === 'queue');
let outboxKey;
function renderOutbox(s) {
  const agent = commands.agentPath();
  const items = agent ? agentOutbox.get(agent) || [] : [...(s?.outbox || [])];
  if (!agent && s?.posting) {
    items.push(s.posting);
    items.sort(byDelivery);
  }
  const paused = !agent && !s?.turn_id && s?.status !== 'running';
  const key = JSON.stringify([conversationKey(), paused, items]);
  if (key === outboxKey) return;
  outboxKey = key;
  const box = $('outbox');
  box.replaceChildren();
  for (const item of items) {
    const bubble = node('article', null, 'user');
    if (item.files?.length) bubble.append(node('small', item.files.join(' · ') + '\n'));
    bubble.append(item.text);
    const row = node('div', null, 'pending-message');
    if (!agent && item.input_id) {
      const session_id = s.session_id;
      if (paused && item === items[0])
        row.append(button('继续', () => rpc('turn/resume', { session_id })));
      row.append(
        iconButton('close', '撤回消息', () =>
          rpc('turn/dequeue', { session_id, input_id: item.input_id }),
        ),
      );
    }
    row.append(bubble);
    box.append(row);
  }
}

let renderedPrefix;
function renderMessages(s, force = false) {
  const main = !commands.inAgent(),
    scroll = $('scroll'),
    feed = $('feed');
  const position = force ? current?.positions?.get(conversationKey()) : capturePosition();
  // User inputs and completed tool batches are stable for this message list.
  // Preserve its DOM, image observers, scroll position and text selection.
  const messages = s?.messages || [];
  const keep = !force && renderedPrefix?.messages === messages ? renderedPrefix : null;
  let prefix = keep;
  if (!keep) observer.disconnect();
  let entered;

  const content = document.createDocumentFragment();
  const calls = new Map();
  streamingTools.clear();
  const last = messages.at(-1);
  for (let i = keep?.count || 0; i < messages.length; i++) {
    const m = messages[i];
    if (m.role === 'tool') {
      const prev = calls.get(m.call_id);
      // The persisted tool result folds denials into failures. Keep the more
      // specific completion event when we observed it in this session.
      const denied = m.status === 'failed' && s.denials?.get(m.call_id) === m.text;
      const view = toolCard({
        ...prev?.fn,
        text: m.text,
        attachments: m.attachments,
        status: denied ? 'denied' : m.status || 'success',
      });
      if (prev) prev.view.replaceWith(view);
      else content.append(view);
      calls.delete(m.call_id);
      if (!calls.size) prefix = { messages, count: i + 1, end: content.lastChild };
      continue;
    }
    if (m.reasoning) {
      content.append(card(thoughtTitle(m.thought_ms), m.reasoning));
    }
    if (m.text || m.attachments?.length) {
      if (m.role === 'user') {
        const bubble = node('article', null, 'user');
        if (m.attachments?.length) bubble.append(attachmentRow(m.attachments, false));
        bubble.append(m.text || '');
        content.append(bubble);
        prefix = { messages, count: i + 1, end: bubble };
        if (s.newInput === m) entered = bubble;
      } else content.append(prose(m.text));
      if (m.role === 'assistant' && !m.tool_calls?.length) {
        content.append(messageActions(m, main && last === m, main ? i : undefined));
      }
    }
    for (const c of m.tool_calls || []) {
      const fn = { ...c.function, summary: c.summary };
      const view = toolCard({ ...fn, ...s.calls?.[c.id] });
      content.append(view);
      calls.set(c.id, { view, fn });
    }
  }
  for (const [id, c] of Object.entries(s?.calls || {})) {
    const view = calls.get(id)?.view || toolCard(c);
    if (!calls.has(id)) content.append(view);
    streamingTools.set(id, view.querySelector('pre'));
  }
  if (
    main &&
    last &&
    (!last.text || last.role !== 'assistant' || last.tool_calls?.length) &&
    !s.turn_id
  ) {
    content.append(messageActions(null, true));
  }
  if (main && s) s.newInput = null;
  if (!main && !messages.length) content.append(node('p', '暂无消息', 'caption'));
  if (keep) {
    while (keep.end.nextSibling) {
      const old = keep.end.nextSibling;
      old.querySelectorAll('img[data-id]').forEach((img) => observer.unobserve(img));
      old.remove();
    }
    feed.append(content);
  } else feed.replaceChildren(content);
  renderedPrefix = prefix;
  $('welcome').hidden = !!feed.childElementCount;
  if (!force && entered && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
    entered.animate(
      [
        { opacity: 0, transform: 'translateY(5px)' },
        { opacity: 1, transform: 'none' },
      ],
      { duration: 170, easing: 'ease-out' },
    );
  }
  if (main) renderDraft();
  else {
    const key = commands.agentPath();
    const pending = agentOutbox.get(key);
    if (pending) {
      const remaining = pending.filter(
        (item) =>
          !messages.some((m) => m.role === 'user' && m.input_id && m.input_id === item.input_id),
      );
      if (remaining.length) agentOutbox.set(key, remaining);
      else agentOutbox.delete(key);
    }
  }
  renderOutbox(s);
  if (position) {
    scroll.querySelectorAll('details').forEach((d, i) => {
      const top = position.expanded[i];
      if (top == null) return;
      if (d.open !== (top !== false)) {
        d.open = top !== false;
        d.ontoggle?.();
      }
      if (d.open) d.querySelector('pre').scrollTop = top;
    });
  }
  controls();
  scroll.scrollTop = position && !position.follow ? position.top : scroll.scrollHeight;
  updateBottom();
}
function schedule() {
  if (commands.inAgent()) return;
  if ($('scroll').hidden) return controls();
  if (frame) cancelAnimationFrame(frame);
  frame = requestAnimationFrame(() => {
    frame = null;
    renderMessages(current);
  });
}
function messageActions(m, latest, afterMessage) {
  const row = node('div', null, 'actions');
  if (m) row.append(copyButton(m.text));
  if (afterMessage != null && m.text?.trim())
    row.append(forkButton(current.session_id, afterMessage));
  if (latest && !current.turn_id) {
    const retry = iconButton('retry', '重试', () => submit(true));
    retry.id = 'retry';
    row.append(retry);
  }
  if (m)
    row.append(
      iconButton('dots', '消息详情', () => {
        const box = panel('消息详情');
        if (m.model) box.append(node('small', modelName(m.model)));
        if (m.thought_ms != null)
          box.append(node('small', '思考用时 ' + (m.thought_ms / 1000).toFixed(1) + ' 秒'));
        box.append(node('pre', m.text), copyButton(m.text, true));
      }),
    );
  return row;
}
const effort = {
  none: '关闭',
  minimal: '最低',
  low: '低',
  medium: '中',
  high: '高',
  xhigh: '超高',
  max: '最高',
};
const effortLabel = (level) => effort[level || 'none'] || level;
// 耗时口径同 TUI：`3.4s` / `1m03s`。
function elapsed(ms) {
  const secs = ms / 1000;
  return secs < 60
    ? secs.toFixed(1) + 's'
    : Math.floor(secs / 60) + 'm' + String(Math.floor(secs % 60)).padStart(2, '0') + 's';
}
// 同 TUI 的思考行标题：`Thought for 3.4s`（拿不到耗时就不写数字）。
const thoughtTitle = (ms) => (ms == null ? 'Thought' : 'Thought for ' + elapsed(ms));
// 底部活动行：跑着就转起来并计时（`正在思考… 3.4s`，同 TUI 右下角）；空闲时只剩文字。
function updateActivity() {
  if (commands.inAgent()) return;
  const s = current || defaults,
    el = $('activity');
  const text = [connecting ? connection : s?.info, ...Object.values(s?.statuses || {})]
    .filter(Boolean)
    .join(' · ');
  if (connecting || !(s?.turn_id || s?.sending)) {
    el.classList.remove('running');
    if (el.textContent !== text) el.textContent = text;
    return;
  }
  if (!el.classList.contains('running')) {
    el.classList.add('running');
    el.replaceChildren(icon('spinner'), node('span', null, 'label'), node('span', null, 'elapsed'));
    el.querySelector('.elapsed').setAttribute('aria-hidden', 'true');
  }
  const label = el.querySelector('.label');
  if (label.textContent !== text) label.textContent = text;
  const since = (s.stepSince ||= Date.now());
  el.querySelector('.elapsed').textContent = elapsed(Date.now() - since);
}
// 上下文只取最近一次有效的输入用量，按模型总窗口计算。
function updateContext(s) {
  const ring = $('context');
  const used = s?.context_tokens,
    limit = s?.context_window;
  const known = used != null && used >= 0 && limit > 0;
  const pct = known ? Math.min(100, (used / limit) * 100) : 0;
  const key = known ? used + '/' + limit : 'unknown';
  if (ring.dataset.usage === key) return;
  ring.dataset.usage = key;
  const percent = (Math.floor(pct * 10) / 10).toFixed(1);
  const label = known
    ? `上下文用量 ${percent}% · ${used.toLocaleString('en-US')} / ${limit.toLocaleString('en-US')} tokens`
    : '上下文用量 · 暂无上报';
  ring.title = label;
  ring.setAttribute('aria-label', label);
  ring.classList.toggle('warning', pct >= 75);
  ring.querySelector('circle:last-child').setAttribute('stroke-dashoffset', 100 - pct);
  if (!devices.mobile) return;
  ring.onclick = () => {
    if ($('toast').matches(':not([hidden]):has(.usage)')) {
      $('toast').hidden = true;
      return;
    }
    if (!known) return toast(2500, node('strong', '暂无上下文用量', 'usage'));
    const { format } = new Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1 });
    toast(2500,
      node('strong', `上下文 ${Number(percent)}%`, 'usage'),
      node('span', `${format(used)} / ${format(limit)} tokens`),
    );
  };
}
if (!devices.mobile) $('context').onclick = action(() => {
  if (current && !current.turn_id && !current.sending) return commands.status(current);
  // 回合进行中 session/usage 会返回 busy，显示最近一次上报的快照。
  const box = panel('上下文与用量');
  box.append(node('p', $('context').title));
  if (current?.turn_id || current?.sending) box.append(node('small', '回合结束后可查看完整报告'));
});
function controls() {
  const s = current || defaults,
    busy = !!s?.turn_id;
  // Earlier rows survive streaming updates, so their disabled state must follow the session.
  if (current) {
    const disabled = forkBusy(current.session_id);
    const feed = $('feed');
    if (feed.hasAttribute('data-fork-busy') !== disabled) {
      feed.toggleAttribute('data-fork-busy', disabled);
      for (const b of feed.querySelectorAll('.fork-session')) b.disabled = disabled;
    }
  }
  const title = s?.title || sessions.find((e) => e.session_id === s?.session_id)?.title || '新对话';
  if ($('title').textContent !== title) $('title').textContent = title;
  if (!devices.mobile)
    $('title').title = title + ' · 单击查找子任务' + (current && !busy ? ' · 双击重命名' : '');
  const path = commands.agentPath();
  if (path) {
    const root = $('breadcrumbs').firstElementChild;
    if (root.textContent !== title) root.textContent = title;
    root.title = '返回主对话 · ' + title;
  }
  document.title = (path ? path.split('/').pop() + ' · ' : '') + title + ' · Pie';
  updateActivity();
  if (!path) updateContext(s);
  $('model').firstElementChild.textContent = modelName(s?.model) || '默认模型';
  $('thinking').textContent = effortLabel(s?.thinking);
  $('model').title = (s?.model || '选择模型') + ' · 思考强度 ' + effortLabel(s?.thinking);
  const folder = s?.cwd?.split(/[\\/]/).filter(Boolean).pop() || s?.cwd || '工作目录';
  $('cwd').querySelector('span').textContent = folder;
  $('cwd').title = s?.cwd || '工作目录';
  $('cwd').hidden = !!path || devices.mobile;
  $('browse').hidden = !!path || !devices.mobile;
  const follow = busy && !commands.isCommand() && !path;
  const running = follow && !staged().length && !$('input').value.trim();
  const steer = followMode(s) === 'steer';
  const shortcut = /Mac/.test(navigator.platform) ? '⌘' : 'Ctrl+';
  $('send').title = running
    ? '停止 (Esc)'
    : !follow
      ? '发送'
      : (steer ? '引导 (↩) · 排队 (' : '排队 (↩) · 引导 (') + shortcut + '↩)';
  $('send').classList.toggle('stop', running);
  $('send').setAttribute('aria-label', running ? '停止' : '发送');

  $('input').required = !!path || (!busy && !staged().length);
  $('voice').disabled = voice ? voice.state !== 'listening' : connecting || !!(s?.sending || s?.pendingInput);
  $('send').disabled =
    !!voice || connecting ||
    (!path && (s?.sending || s?.pendingInput)) ||
    (!running && !staged().length && !$('input').value.trim());
  for (const key of ['cwd', 'model'])
    $(key).disabled = busy || !!s?.sending || connecting || commands.inAgent();
  for (const key of ['new', 'search', 'tasks']) $(key).disabled = connecting;
  $('add').disabled = connecting || commands.inAgent();
  $('browse').disabled = $('add').disabled || !!(s?.sending || s?.pendingInput);
}
function resizeInput() {
  const el = $('input');
  el.style.height = 'auto';
  el.style.height = el.scrollHeight + 'px';
}
function panel(label, anchor) {
  const p = $('panel');
  commands.hide();
  $('toast').hidden = true;
  release(p);
  p.className = 'no-swipe-panel';
  p.style.left = p.style.top = p.style.maxHeight = p.style.width = '';
  p.classList.toggle('menu', !!anchor);
  p.setAttribute('aria-label', label);
  p.querySelector('h2').textContent = label;
  $('details').replaceChildren();
  showDialog(p);
  return $('details');
}
function menu(anchor, items, heading = '') {
  const box = panel(anchor.getAttribute('aria-label'), anchor);
  if (heading) box.append(node('small', heading, 'caption'));
  for (const [label, run, symbol, description, selected] of items) {
    if (!label) {
      box.append(node('hr'));
      continue;
    }
    const b = button('', () => {
      $('panel').close();
      return run();
    });
    if (symbol) b.append(icon(symbol));
    const name = node('span');
    name.append(node('strong', label));
    if (description) name.append(node('small', description));
    b.append(name);
    if (selected) {
      b.setAttribute('aria-pressed', 'true');
      b.append(icon('check'));
    }
    box.append(b);
  }
  placeMenu(anchor);
}
let modelCatalog,
  modelLevels = new Map();
function modelName(id) {
  if (!/^deepseek-/i.test(id)) return id;
  return [
    'DeepSeek',
    ...id
      .split('-')
      .slice(1)
      .map((word) => word.charAt(0).toUpperCase() + word.slice(1)),
  ].join(' ');
}
// Native dialog keeps modal focus and Escape semantics. Framework7 positions
// menus and owns the sheet gesture. The same panel is reused across commands.
function release(el) {
  const modal = el.f7Modal;
  if (!modal) return;
  // A reused dialog must not finish an interrupted animation on its next open.
  modal.$el.off('transitionend animationend');
  modal.destroy();
  el.classList.remove('sheet-modal', 'popover', 'modal-in', 'modal-out', 'not-animated');
  el.style.display = el.style.transform = el.style.transitionDuration = '';
}
function placeMenu(anchor, el = $('panel')) {
  if (el.f7Modal) return el.f7Modal.resize();
  el.classList.add('popover');
  const rect = anchor.getBoundingClientRect();
  el.style.maxHeight = Math.min(innerHeight * 0.8, Math.max(innerHeight - rect.bottom, rect.top) - 14) + 'px';
  const popover = ui.popover.create({
    el, targetEl: anchor, backdrop: false, closeByOutsideClick: false,
    animate: !motion.matches && !document.body.classList.contains('windows'),
  });
  popover.open();
}
function levelsFor(s) {
  return [
    ...new Set([
      'none',
      ...(modelLevels.get(s.model) ||
        s.thinking_levels ||
        defaults.thinking_levels || ['low', 'high', 'max']),
    ]),
  ];
}
async function setModel(s, model) {
  await change(s, 'model/set', { model });
  if (!levelsFor(s).includes(s.thinking || 'none')) {
    const level = levelsFor(s).includes(defaults.thinking) ? defaults.thinking : 'none';
    await change(s, 'thinking/set', { thinking: level });
  }
}
function modelMenu() {
  const s = current || defaults,
    anchor = $('model'),
    box = panel('模型与思考强度', anchor);
  $('panel').classList.add('reasoning');
  const list = node('div', null, 'model-list');
  let levels;
  const heading = node('div', '思考强度', 'effort'),
    caption = node('strong');
  heading.append(caption);
  const slider = node('input'),
    rail = node('div', null, 'rail');
  slider.type = 'range';
  slider.min = 0;
  slider.step = 1;
  slider.setAttribute('aria-label', '思考强度');
  const ticks = node('div', null, 'ticks');
  rail.append(ticks, slider);
  function configureLevels() {
    levels = levelsFor(s);
    slider.max = levels.length - 1;
    slider.value = Math.max(0, levels.indexOf(s.thinking || 'none'));
    slider.disabled = levels.length < 2;
    ticks.replaceChildren(...levels.map(() => node('i')));
    preview();
  }
  function preview() {
    const level = levels[slider.value];
    caption.textContent = effortLabel(level);
    slider.setAttribute('aria-valuetext', caption.textContent);
    Array.from(ticks.children).forEach((tick, i) =>
      tick.classList.toggle('filled', i < slider.valueAsNumber),
    );
    rail.style.setProperty(
      '--percent',
      (slider.value / Math.max(1, levels.length - 1)) * 100 + '%',
    );
  }
  async function save(thinking) {
    slider.disabled = true;
    $('panel').close();
    const session = await active();
    await change(session, 'thinking/set', { thinking });
  }
  slider.oninput = preview;
  slider.onchange = action(() => save(levels[slider.value]));
  configureLevels();
  async function pick(id) {
    $('panel').close();
    if (s.model !== id) await setModel(await active(), id);
  }
  function addModel(id) {
    const item = button('', () => pick(id));
    item.append(node('span', modelName(id)));
    item.title = id;
    item.setAttribute('aria-pressed', String(id === s.model));
    if (id === s.model) item.append(icon('check'));
    list.append(item);
  }
  // Show the configured model if the startup request is still pending.
  addModel(s.model);
  box.append(list, node('hr'), heading, rail);
  placeMenu(anchor);
  modelCatalog.then((ids) => {
    if (!list.isConnected || !$('panel').open) return;
    // Preserve catalog order. A manually entered ID only needs a fallback row when absent.
    list.replaceChildren();
    for (const id of new Set([...(ids || []), s.model])) addModel(id);
    if (modelLevels.has(s.model) && !slider.matches(':active')) configureLevels();
    if (!ids) {
      list.append(node('small', '模型列表不可用，可用 /model <id> 切换', 'caption'));
    }
    placeMenu(anchor);
  });
}
$('model').onclick = modelMenu;
const dirKey = () => devices.selected ? 'recent-dirs/' + devices.selected : 'recent-dirs';
function recentDirs() {
  return JSON.parse(localStorage.getItem(dirKey()) || '[]');
}
async function setDirectory(s, cwd) {
  if (staged().some((f) => f.workspace) && cwd !== s.cwd)
    throw new Error('请先移除草稿中的工作区文件，再切换目录');
  const old = s.cwd;
  await change(s, 'cwd/set', { cwd });
  localStorage.setItem(
    dirKey(),
    JSON.stringify([...new Set([s.cwd, old, ...recentDirs()])].slice(0, 6)),
  );
  commands.invalidateFiles();
}
async function chooseDirectory() {
  const session = current,
    cwd = (session || defaults).cwd;
  async function pick(dir) {
    if (dir && session === current && dir !== cwd) await setDirectory(await active(), dir);
  }
  if (desktop && !devices.selected && !devices.mobile)
    return pick(await desktop.invoke('choose_directory', { cwd }));
  const anchor = devices.mobile ? $('add') : $('cwd'),
    box = panel('工作目录', anchor);
  const field = node('input');
  field.value = cwd;
  field.setAttribute('aria-label', '工作目录');
  field.onkeydown = action((e) => {
    if (!imeBusy(e) && e.key === 'Enter' && field.value.trim()) {
      $('panel').close();
      return pick(field.value.trim());
    }
  });
  box.append(field, node('small', '输入服务器路径，按回车切换', 'caption'));
  for (const path of recentDirs().filter((d) => d !== cwd)) {
    const b = button(path, () => pick(path));
    b.prepend(icon('folder'));
    box.append(b);
  }
  placeMenu(anchor);
}
$('cwd').onclick = action(chooseDirectory);
async function change(s, method, data = {}) {
  const result = await rpc(method, { session_id: s.session_id, ...data });
  await sync(s);
  $('panel').close();
  return result;
}
function endRename() {
  const field = $('rename');
  if (field.hidden) return;
  field.onblur = null;
  field.hidden = true;
  field.previousElementSibling.hidden = false;
  $('title').after(field);
  if (sidebarPending)
    requestAnimationFrame(() => {
      if (sidebarPending) sidebar();
    });
}
function rename(id, label) {
  clearTimeout(selectionTimer);
  const s = opened.get(id);
  if (!id || s?.turn_id || s?.sending || s?.pendingInput) return;
  endRename();
  const field = $('rename');
  field.value = label.textContent;
  label.after(field);
  label.hidden = true;
  field.hidden = false;
  field.focus({ preventScroll: true });
  field.select();
  if (devices.mobile) field.scrollIntoView({ block: 'nearest' });
  field.onblur = endRename;
  field.onkeydown = action(async (e) => {
    if (imeBusy(e)) return;
    if (e.key === 'Escape') return endRename();
    if (e.key !== 'Enter' || !field.value.trim()) return;
    const title = field.value.trim();
    endRename();
    if (title === label.textContent) return;
    if (s) await change(s, 'session/rename', { title });
    else {
      await rpc('session/rename', { session_id: id, title });
      await list();
    }
  });
}
async function closeSession(s) {
  await rpc('session/close', { session_id: s.session_id });
  opened.delete(s.session_id);
  if (current === s) select(null);
  await list();
}
async function sessionAction(s, method, data) {
  const result = await change(s, method, data);
  if (result?.folded === 0) return warn('没有可处理的历史消息');
  warn(
    {
      'session/save': '已保存',
      'context/clear': '已归档较早的消息',
      'context/compact': '已生成上下文摘要',
    }[method],
  );
}
const p = $('panel');
for (const el of [p, $('device-menu')])
  el.addEventListener('close', () => { if (!el.open) release(el); });
$('device-menu').onclick = (e) => {
  if (e.target === e.currentTarget) e.currentTarget.close();
};
p.querySelector('button').onclick = devices.dismiss;
p.onclick = (e) => {
  if (e.target !== p) return;
  if (p.classList.contains('session-menu')) {
    p.classList.remove('shown');
    const fades = $('details').getAnimations().map(a => a.finished);
    Promise.allSettled(fades).then(() => {
      if (p.matches('.session-menu:not(.shown)')) p.close();
    });
    return;
  }
  const rect = p.getBoundingClientRect();
  if (
    e.clientX < rect.left ||
    e.clientX > rect.right ||
    e.clientY < rect.top ||
    e.clientY > rect.bottom
  )
    devices.dismiss();
};

const taskStates = {
  running: '运行中',
  queued: '排队中',
  idle: '等待消息',
  ended: '已结束',
  done: '已完成',
  failed: '失败',
  cancelled: '已取消',
};
let refreshTaskSearch;
function taskSearchOpen() {
  return p.open && p.classList.contains('task-search');
}
function searchPanel(label, placeholder = label) {
  const anchor = commands.inAgent() ? $('breadcrumbs') : $('title');
  const box = panel(label, anchor),
    field = node('input'),
    results = node('div', null, 'search-results');
  p.classList.add('session-search');
  field.type = 'search';
  field.placeholder = placeholder;
  field.setAttribute('aria-label', placeholder);
  const search = node('div', null, 'search-query');
  search.append(icon('search'), field);
  box.append(search, results);

  const composer = $('composer').getBoundingClientRect(),
    top = anchor.getBoundingClientRect().bottom + 8;
  p.style.width = composer.width + 'px';
  p.style.left = composer.left + 'px';
  p.style.top = top + 'px';
  p.style.maxHeight = Math.min(innerHeight * 0.8, innerHeight - top - 16) + 'px';
  p.style.transformOrigin = 'top center';
  field.focus({ preventScroll: true });
  return { field, results };
}
function agentSearch(all = true) {
  const s = current;
  const { field, results } = searchPanel('查找子任务', all ? '查找子任务' : '查找运行中的子任务');
  p.classList.add('task-search');
  let list = [],
    selected,
    request = 0;
  function selectRow(row) {
    if (row === selected) return;
    selected?.classList.remove('selected');
    selected = row;
    selected?.classList.add('selected');
  }
  function render(reset = false) {
    const query = field.value.trim().toLowerCase();
    const previous = reset ? null : selected?.dataset.full;
    const rows = document.createDocumentFragment();
    let match;
    for (const task of list) {
      const state = taskStates[task.state] || task.state;
      const what = (task.what || '').replace(/\s+/g, ' ').trim();
      const fields = [task.full, task.id, state, task.state, what];
      if (!fields.some((v) => v.toLowerCase().includes(query))) continue;
      const target = task.full.startsWith(s.session_id + '/') ? '/' + task.full : task.id;
      const row = node('div', null, 'task-row');
      row.dataset.full = task.full;
      row.dataset.state = task.state;
      if (previous === task.full) match = row;
      const open = button('', () => {
        p.close();
        if (compact.matches) fold(true);
        return commands.tab(s, target);
      });
      open.className = 'task-open';
      const text = node('span');
      text.append(node('strong', task.id));
      if (what) text.append(node('small', what));
      open.append(text, node('small', state, 'task-state'));
      open.title = task.full;
      row.append(open);
      row.onpointermove = () => selectRow(row);
      row.addEventListener('focusin', () => selectRow(row));
      if (['running', 'queued', 'idle'].includes(task.state)) {
        const actions = node('div', null, 'task-actions');
        for (const [method, label] of [
          ['cancel', '打断'],
          ['exit', '结束'],
        ]) {
          const control = button(label, async () => {
            const res = await rpc('task/' + method, {
              session_id: s.session_id,
              ...(task.source === 'mem' ? { task_id: task.full.split('/').pop() } : { target }),
            });
            if (res.status !== 'success') throw new Error(res.text);
            if (results.isConnected && p.open) await refresh();
          });
          control.setAttribute('aria-label', label + ' ' + task.id);
          actions.append(control);
        }
        row.append(actions);
      }
      rows.append(row);
    }
    const first = rows.firstElementChild;
    if (!first) {
      const empty = all ? '当前会话暂无子任务' : '暂无运行中的子任务';
      rows.append(node('small', query ? '没有匹配的子任务' : empty, 'caption'));
    }
    results.replaceChildren(rows);
    selectRow(match || first);
    if (reset) results.scrollTop = 0;
  }
  const refresh = action(async () => {
    const version = ++request;
    const data = s ? await rpc('task/list', { session_id: s.session_id }) : { tasks: [] };
    if (version !== request || current !== s || !p.open || !results.isConnected) return;
    list = data.tasks.filter((task) => all || task.state === 'running');
    list.sort((a, b) => Number(b.state === 'running') - Number(a.state === 'running'));
    render();
  });
  refreshTaskSearch = refresh;
  p.addEventListener(
    'close',
    () => {
      if (!p.open && refreshTaskSearch === refresh) refreshTaskSearch = null;
    },
    { once: true },
  );
  field.oninput = () => render(true);
  field.onkeydown = (e) => {
    if (imeBusy(e)) return;
    if (e.key === 'ArrowUp' || e.key === 'ArrowDown') {
      e.preventDefault();
      if (!selected) return;
      const next =
        e.key === 'ArrowDown'
          ? selected.nextElementSibling || results.firstElementChild
          : selected.previousElementSibling || results.lastElementChild;
      selectRow(next);
      next.scrollIntoView({ block: 'nearest' });
    } else if (e.key === 'Enter') {
      e.preventDefault();
      selected?.querySelector('.task-open').click();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      p.close();
    }
  };
  return refresh();
}
$('filter').oninput = () => {
  sidebar();
  $('sessions').scrollTop = 0;
};
$('filter').onkeydown = (e) => {
  if (imeBusy(e)) return;
  if (e.key === 'Enter') {
    e.preventDefault();
    $('sessions').querySelector('.session button')?.click();
  } else if (e.key === 'Escape' && $('filter').value) {
    e.preventDefault();
    $('filter').value = '';
    $('filter').oninput();
  }
};
$('search').onclick = () => {
  if (devices.mobile) {
    fold(false);
    $('filter').focus({ preventScroll: true });
    return;
  }
  const { field, results } = searchPanel('搜索会话');
  field.oninput = () => {
    const query = field.value.trim().toLowerCase();
    const rows = document.createDocumentFragment();
    for (const entry of sessions) {
      const id = entry.session_id;
      const title = opened.get(id)?.title || entry.title || '新会话';
      if (!title.toLowerCase().includes(query) && !id.toLowerCase().includes(query)) continue;
      const row = button('', () => {
        p.close();
        return openSession(id);
      });
      row.title = title;
      row.append(node('span', title));
      if (entry.pinned) row.append(icon('pin'));
      rows.append(row);
    }
    if (!rows.childElementCount)
      rows.append(node('small', query ? '没有匹配的会话' : '暂无会话', 'caption'));
    results.replaceChildren(rows);
    results.scrollTop = 0;
  };
  field.onkeydown = (e) => {
    if (imeBusy(e)) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      results.querySelector('button')?.click();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      p.close();
    }
  };
  field.oninput();
};
$('tasks').onclick = () => agentSearch();
if (!devices.mobile) {
  $('title').onclick = action((e) => {
    if (!e.detail || e.pointerType === 'touch') return agentSearch();
    if (e.detail === 1) selectionTimer = setTimeout(() => agentSearch().catch(warn), 240);
  });
  $('title').ondblclick = () => rename(current?.session_id, $('title'));
  $('title').onkeydown = (e) => {
    if (e.key === 'F2') rename(current?.session_id, $('title'));
  };
}
$('add').onclick = () =>
  menu($('add'), [
    ...(!devices.mobile ? [['添加文件或图片', () => $('picker').click(), 'clip']] : []),
    ['添加工作区文件', workspace, 'doc'],
    ...(devices.mobile && (!desktop || devices.selected) && !$('cwd').disabled
      ? [['切换工作目录', chooseDirectory, 'folder', $('cwd').title]]
      : []),
    [
      '插入代码块',
      () => {
        const input = $('input');
        const start = input.selectionStart;
        const selected = input.value.slice(start, input.selectionEnd);
        input.setRangeText('```\n' + selected + '\n```', start, input.selectionEnd);
        input.setSelectionRange(start + 4, start + 4 + selected.length);
        input.focus();
        input.oninput();
      },
      'doc',
    ],
  ]);
$('new').onclick = action(() => openSession());
$('scroll').onscroll = updateBottom;
// 展开卡片、图片加载和输入框增高都可能改变距底部的距离，却不触发 scroll。
const bottomObserver = new ResizeObserver(updateBottom);
for (const id of ['scroll', 'feed', 'live']) bottomObserver.observe($(id));
// 侧栏滚动条自己画（原生那条藏了）：滚动时淡入，停下淡出；`sidebar()` 重排后也要重算高度。
const sideThumb = node('div');
sideThumb.id = 'side-thumb';
$('history').append(sideThumb);
function updateSideThumb() {
  const nav = $('sessions');
  const box = nav.getBoundingClientRect();
  const host = $('history').getBoundingClientRect();
  const max = nav.scrollHeight - nav.clientHeight;
  sideThumb.hidden = max <= 0;
  if (max <= 0) return;
  const h = Math.min(nav.clientHeight, Math.max(28, nav.clientHeight ** 2 / nav.scrollHeight));
  const top = box.top - host.top + ((nav.clientHeight - h) * nav.scrollTop) / max;
  sideThumb.style.height = h + 'px';
  sideThumb.style.transform = 'translateY(' + top + 'px)';
}
sideThumb.onpointerdown = (event) => {
  if (event.button !== 0 || !event.isPrimary) return;
  const nav = $('sessions');
  const travel = nav.clientHeight - sideThumb.getBoundingClientRect().height;
  if (travel <= 0) return;
  event.preventDefault();
  sideThumb.setPointerCapture(event.pointerId);
  sideThumb.classList.add('dragging');
  const start = nav.scrollTop;
  const scale = (nav.scrollHeight - nav.clientHeight) / travel;
  sideThumb.onpointermove = (move) => {
    if (move.pointerId === event.pointerId)
      nav.scrollTop = start + (move.clientY - event.clientY) * scale;
  };
};
sideThumb.onlostpointercapture = () => {
  sideThumb.onpointermove = null;
  sideThumb.classList.remove('dragging');
};
$('sessions').onscroll = () => {
  updateSideThumb();
  sideThumb.classList.add('visible');
  clearTimeout(sideScroll);
  sideScroll = setTimeout(() => sideThumb.classList.remove('visible'), 700);
};
// 侧栏宽度：拖右边界调整，结果记住；窄窗口的浮层侧栏不出拖拽条。
const SIDE_WIDTH = { min: 190, max: 460, gap: 320, fallback: 245 };
let sideWidth = Number(localStorage.getItem('sidebar-width')) || SIDE_WIDTH.fallback;
function applySideWidth(width, save = false) {
  // 窄窗口的侧栏是浮层，不用给主区留位置。
  const room = innerWidth <= 740 ? innerWidth - 40 : innerWidth - SIDE_WIDTH.gap;
  const limit = Math.max(SIDE_WIDTH.min, Math.min(SIDE_WIDTH.max, room));
  const clamped = Math.round(Math.min(limit, Math.max(SIDE_WIDTH.min, width)));
  document.body.style.setProperty('--side-width', clamped + 'px');
  if (save) localStorage.setItem('sidebar-width', (sideWidth = clamped));
  updateSideThumb();
  return clamped;
}
applySideWidth(sideWidth);
const resizer = $('resizer');
resizer.onpointerdown = (event) => {
  if (event.button !== 0 || !event.isPrimary) return;
  event.preventDefault();
  resizer.setPointerCapture(event.pointerId);
  document.body.classList.add('resizing');
  const startX = event.clientX;
  const start = $('history').getBoundingClientRect().width;
  let width = applySideWidth(start);
  resizer.onpointermove = (move) => {
    if (move.pointerId === event.pointerId)
      width = applySideWidth(start + move.clientX - startX);
  };
  resizer.onlostpointercapture = () => {
    resizer.onpointermove = resizer.onlostpointercapture = null;
    document.body.classList.remove('resizing');
    applySideWidth(width, true);
  };
};
$('bottom').onclick = () => {
  const scroll = $('scroll');
  const behavior = matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth';
  scroll.scrollTo({ top: scroll.scrollHeight, behavior });
};
// 活动行的耗时：转圈是 CSS 动画，这里只每 200ms 刷一次秒数。
setInterval(() => {
  if ($('activity').classList.contains('running')) updateActivity();
}, 200);
const compact = matchMedia('(max-width:740px)');
let sidebarPanel;
function fold(hidden) {
  if (sidebarPanel && sidebarPanel.opened === hidden) {
    if (hidden) sidebarPanel.close(!motion.matches);
    else if (!sidebarPanel.open(!motion.matches)) {
      // The last swipe is still settling. Reopen after Framework7 unlocks the panel.
      sidebarPanel.once('closed', () => queueMicrotask(() => sidebarPanel?.open(!motion.matches)));
    }
    return;
  }
  reflectFold(hidden);
}
function reflectFold(hidden) {
  if (hidden && $('filter').value) {
    $('filter').value = '';
    $('filter').oninput();
  }
  document.body.classList.toggle('fold', hidden);
  $('history').inert = hidden;
  const toggle = $('sidebar');
  toggle.title = hidden ? '展开侧栏' : '收起侧栏';
  toggle.setAttribute('aria-label', toggle.title);
  toggle.setAttribute('aria-expanded', String(!hidden));
  toggle.replaceChildren(icon(hidden ? 'sidebarClosed' : 'sidebar'));
  document.querySelector('main').inert = compact.matches && !hidden;
  if (devices.mobile) $('new').inert = compact.matches && !hidden;
  devices.header();
}
function layoutSidebar() {
  const history = $('history');
  const view = $('conversation') || document.querySelector('main');
  if (compact.matches) {
    history.classList.add('panel', 'panel-left', 'panel-push');
    $('shade').classList.add('panel-backdrop');
    view.classList.add('view');
    sidebarPanel = ui.panel.create({
      el: history, backdropEl: $('shade'), swipe: true, swipeActiveArea: 32,
      on: { open: () => reflectFold(false), close: () => reflectFold(true) },
    });
  } else if (sidebarPanel) {
    // Rotation can cancel transitionend while the same aside becomes a desktop sidebar.
    sidebarPanel.$el.off('transitionstart transitionend');
    if (history.classList.contains('panel-out')) sidebarPanel.onClosed();
    else sidebarPanel.close(false);
    sidebarPanel.destroy();
    sidebarPanel = null;
    history.className = '';
    $('shade').className = '';
    view.classList.remove('view');
  }
  reflectFold(compact.matches);
}
compact.onchange = layoutSidebar;
$('sidebar').onclick = () => fold(!document.body.classList.contains('fold'));
$('shade').onclick = () => fold(true);
$('input').oninput = (event) => {
  commands.suggest(event);
  resizeInput();
  controls();
};
window.addEventListener('resize', () => {
  resizeInput();
  updateBottom();
  applySideWidth(sideWidth);
  if (p.classList.contains('menu')) p.close();
});
// 输入法合成期间不响应快捷键。Safari 与部分 IME 先发 compositionend 再发提交键的 keydown
// （那时 isComposing 已经是 false），所以还要看“刚刚结束合成”。
let composedAt = 0;
document.addEventListener('compositionstart', () => (composedAt = Infinity));
document.addEventListener('compositionend', () => (composedAt = Date.now()));
const imeBusy = (e) => e.isComposing || e.keyCode === 229 || Date.now() - composedAt < 50;
// Dictation only edits the draft. Recognition replaces the same selection
// on each update, since the system revises words as it hears more audio.
let voice;
// Read-only textareas hide the native caret. Keep the indicator outside the
// draft, including the suffix in its layout so mid-draft words wrap correctly.
const voiceMirror = $('voice-mirror');
function alignVoiceCaret() {
  if (voiceMirror.hidden) return;
  const field = $('input');
  voiceMirror.style.width = field.clientWidth + 'px';
  const caret = $('voice-caret');
  const top = caret.offsetTop;
  const bottom = top + caret.offsetHeight;
  if (top < field.scrollTop) field.scrollTop = top;
  else if (bottom > field.scrollTop + field.clientHeight)
    field.scrollTop = bottom - field.clientHeight + 3;
  voiceMirror.scrollTop = field.scrollTop;
}
$('input').addEventListener('scroll', () => {
  if (!voiceMirror.hidden) voiceMirror.scrollTop = $('input').scrollTop;
});
new ResizeObserver(alignVoiceCaret).observe($('input'));

function voiceControls() {
  const state = voice?.state;
  const waiting = state === 'starting' || state === 'finishing';
  const mic = $('voice');
  mic.replaceChildren(icon(waiting ? 'spinner' : voice ? 'check' : 'mic'));
  mic.title = voice ? '完成听写' : '语音输入';
  mic.setAttribute('aria-label', mic.title);
  $('voice-status').hidden = $('voice-cancel').hidden = !voice;
  $('voice-status').textContent = !voice ? '' : state === 'starting' ? '准备听写…'
    : state === 'finishing' ? '正在转写…' : '正在听写';
  $('composer').classList.toggle('dictating', !!voice);
  $('input').readOnly = !!voice;
  resizeInput();
  controls();
}

function endVoice(v, restore = false, focus = true) {
  if (v !== voice) return;
  voice = null;
  voiceMirror.hidden = true;
  voiceMirror.firstElementChild.textContent = voiceMirror.lastElementChild.textContent = '';
  const field = $('input');
  if (restore) {
    field.value = v.original;
    field.setSelectionRange(v.start, v.end);
  }
  voiceControls();
  if (focus && !document.querySelector('dialog[open]')) field.focus();
}

function cancelVoice(keepDraft = false) {
  if (!voice) return;
  const v = voice;
  endVoice(v, !keepDraft, !keepDraft);
  desktop.invoke('dictation_stop', { id: v.id, cancel: true }).catch(warn);
}

function finishVoice() {
  const v = voice;
  if (v?.state !== 'listening') return;
  v.state = 'finishing';
  voiceControls();
  desktop.invoke('dictation_stop', { id: v.id, cancel: false }).catch((error) => {
    if (v === voice) {
      cancelVoice(true);
      warn(error);
    }
  });
}

$('voice-cancel').onclick = () => cancelVoice();
$('voice').onclick = () => {
  if (voice) return finishVoice();
  const field = $('input');
  const v = {
    id: ++serial, state: 'starting', original: field.value,
    start: field.selectionStart, end: field.selectionEnd,
  };
  voice = v;
  commands.hide();
  voiceControls();
  const events = new desktop.Channel();
  events.onmessage = ({ state, text }) => {
    if (voice !== v) return;
    if (state === 'error') {
      endVoice(v, true);
      warn(text);
    } else if (state === 'listening' || state === 'finishing') {
      v.state = state;
      voiceControls();
    } else if (state === 'partial' || state === 'final') {
      if (text) {
        const before = v.original.slice(0, v.start) + text;
        const after = v.original.slice(v.end);
        field.value = before + after;
        field.setSelectionRange(before.length, before.length);
        resizeInput();
        voiceMirror.firstElementChild.textContent = before;
        voiceMirror.lastElementChild.textContent = after;
        voiceMirror.hidden = false;
        alignVoiceCaret();
      }
      if (state === 'final') {
        endVoice(v);
        if (!text) warn('没有听清，请再试一次');
      }
    }
  };
  desktop.invoke('dictation_start', { id: v.id, events }).catch((error) => {
    if (voice === v) {
      endVoice(v, true);
      warn(error);
    }
  });
};
window.addEventListener('pagehide', () => cancelVoice(true));

$('composer').onsubmit = (e) => {
  e.preventDefault();
  if (voice) return;
  if (commands.isCommand() || commands.inAgent()) action(commands.run)();
  else action(submit)();
};
$('input').onkeydown = (e) => {
  if (voice && e.key === 'Enter') {
    e.preventDefault();
    if (!imeBusy(e)) finishVoice();
    return;
  }
  if (imeBusy(e) || commands.key(e)) return;
  if (e.key === 'Enter' && !e.shiftKey) {
    e.preventDefault();
    if (current?.turn_id && !commands.isCommand() && !commands.inAgent()) {
      if ($('input').value.trim() || staged().length)
        action(submit)(false, undefined, e.metaKey || e.ctrlKey);
    } else $('composer').requestSubmit();
  }
};
document.onkeydown = (e) => {
  if (e.defaultPrevented || e.target === $('rename')) return;
  if (
    p.open &&
    e.target.type !== 'range' &&
    !imeBusy(e) &&
    p.classList.contains('menu') &&
    ['ArrowDown', 'ArrowUp'].includes(e.key)
  ) {
    e.preventDefault();
    const buttons = Array.from(
      $('details').querySelectorAll(taskSearchOpen() ? '.task-open' : 'button:enabled'),
    );
    if (!buttons.length) return;
    const active = buttons.indexOf(document.activeElement);
    const step = e.key === 'ArrowDown' ? 1 : -1;
    const start = active === -1 && step < 0 ? 0 : active;
    buttons[(start + step + buttons.length) % buttons.length].focus();
    return;
  }
  if (imeBusy(e) || document.querySelector('dialog[open]')) return;
  if (e.key === 'Escape' && voice) {
    e.preventDefault();
    return cancelVoice();
  }
  if (e.key === 'Escape' && commands.back()) return;
  if (e.key === 'Escape' && compact.matches && !document.body.classList.contains('fold'))
    return fold(true);
  if (e.key === 'Escape' && current?.turn_id) action(cancelTurn)(current);
  if ((e.metaKey || e.ctrlKey) && ['k', 'n'].includes(e.key.toLowerCase())) {
    e.preventDefault();
    $(e.key.toLowerCase() === 'k' ? 'search' : 'new').click();
  }
};
for (const b of document.querySelectorAll('.suggestions button')) {
  b.onclick = () => {
    if (voice) return;
    $('input').value = b.textContent;
    $('input').oninput();
    $('input').focus();
  };
}
layoutSidebar();
controls();
connect().catch((e) => {
  connection = '连接失败';
  controls();
  warn(e);
});
