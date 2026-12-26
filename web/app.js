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
  sessions = [],
  connecting = true,
  toastTimer,
  frame;
const desktop = window.__TAURI__?.core;

function warn(error) {
  $('toast').textContent = error.message || String(error);
  $('toast').hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => ($('toast').hidden = true), 5500);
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
    pending.set(id, { resolve, reject });
    Promise.resolve()
      .then(() => send({ jsonrpc: '2.0', method, params, id }))
      .catch((e) => {
        pending.delete(id);
        reject(e);
      });
  });
}
function disconnect() {
  connecting = true;
  $('connection').textContent = '连接已断开';
  document.body.classList.remove('online');
  for (const { reject } of pending.values()) reject(new Error('连接已断开'));
  pending.clear();
  questions.clear();
  showQuestion();
  controls();
  warn('服务已断开，请重新打开 Pie');
}
async function connect() {
  $('transport').textContent = desktop ? 'STDIO' : 'WEB';
  if (desktop) {
    const events = new desktop.Channel();
    events.onmessage = receive;
    send = (message) => desktop.invoke('send', { message });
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
  await rpc('initialize', { protocol_version: 1, capabilities: { ui: true, reasoning: true } });
  connecting = false;
  document.body.classList.add('online');
  $('connection').textContent = '本地已连接';
  await list();
  controls();
  $('input').focus();
}

function receive(msg) {
  if (!msg.method) {
    const pair = pending.get(msg.id);
    pending.delete(msg.id);
    if (pair) msg.error ? pair.reject(new Error(msg.error.message)) : pair.resolve(msg.result);
    return;
  }
  if (msg.method === 'server/disconnected') return disconnect();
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
    case 'turn/started':
      s.status = 'running';
      s.turn_id = p.turn_id;
      s.info = '正在思考…';
      break;
    case 'step/started':
      s.step = p.step;
      s.info = '正在思考…';
      break;
    case 'message/started':
      s.draft = { message_id: p.message_id };
      break;
    case 'message/delta':
    case 'reasoning/delta': {
      if (s.draft?.message_id !== p.message_id) return;
      const field = msg.method === 'message/delta' ? 'text' : 'reasoning';
      s.draft[field] = (s.draft[field] || '') + p.delta;
      s.info = field === 'text' ? '正在回复…' : '正在思考…';
      break;
    }
    case 'message/completed':
      if (s.draft?.message_id === p.message_id) s.draft = null;
      if (p.message) {
        s.messages.push(p.message);
        if (p.message.role === 'tool') delete s.calls[p.message.call_id];
      }
      break;
    case 'tool/requested':
    case 'tool/started':
      s.calls[key] = p;
      s.info = '调用 ' + p.name;
      break;
    case 'tool/delta': {
      const call = s.calls[key];
      if (call) call.text = ((call.text || '') + p.delta).slice(-65536);
      break;
    }
    case 'tool/completed':
      s.calls[key] = { ...s.calls[key], ...p };
      break;
    case 'turn/completed':
      s.status = 'idle';
      s.turn_id = null;
      s.draft = null;
      s.calls = Object.create(null);
      s.info =
        { failed: '请求失败', cancelled: '已停止', max_steps_reached: '已达到步数上限' }[
          p.status
        ] || '';
      if (p.error) warn(p.error);
      sync(s).then(list).catch(warn);
      break;
    case 'session/closed':
      opened.delete(p.session_id);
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
      break;
    case 'history/changed':
      sync(s).catch(warn);
      break;
    case 'ui/notice':
      warn(p.text);
      break;
    case 'ui/progress':
      if (p.text) s.info = p.text;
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
      if (s === current) panels();
      break;
  }
  if (current === s) {
    if (
      msg.method.startsWith('task/') &&
      $('panel').open &&
      $('panel').querySelector('h2').textContent === '子任务'
    )
      tasks().catch(warn);
    if (msg.method === 'message/delta' || msg.method === 'reasoning/delta') updateDraft();
    else schedule();
  }
  if (msg.method.startsWith('turn/')) sidebar();
}
function showQuestion() {
  const q = $('question'),
    next = questions.values().next().value;
  if (q.open && q.dataset.id === next?.id) return;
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
  q.showModal();
}

async function list() {
  sessions = (await rpc('session/list')).sessions;
  sidebar();
}
function sidebar() {
  const search = $('filter').value.toLowerCase();
  $('sessions').replaceChildren();
  for (const entry of sessions) {
    const id = entry.session_id,
      s = opened.get(id);
    const title = s?.title || entry.title || '新会话';
    if (!(title + id).toLowerCase().includes(search)) continue;
    const b = button(title, () => openSession(id));
    b.title = title + ' · ' + new Date(entry.mtime * 1000).toLocaleString();
    b.classList.toggle('selected', current?.session_id === id);
    b.classList.toggle('busy', s?.status === 'running');
    $('sessions').append(b);
  }
}
async function sync(s) {
  const state = await rpc('session/state', { session_id: s.session_id, include_history: true });
  if (state.seq >= s.seq) {
    state.calls = Object.assign(Object.create(null), state.calls);
    Object.assign(s, state);
  }
  if (s === current) schedule();
}
function select(s) {
  drafts.set(current?.session_id, $('input').value);
  current = s;
  $('input').value = drafts.get(s?.session_id) || '';
  if (innerWidth <= 740) document.body.classList.add('fold');
  sidebar();
  render(true);
  $('input').focus();
}
async function openSession(id, fork = false) {
  if (!fork && opened.has(id)) {
    select(opened.get(id));
    return;
  }
  const method = fork ? 'session/fork' : id ? 'session/resume' : 'session/new';
  const s = await rpc(method, { session_id: id });
  s.messages = [];
  s.calls = Object.assign(Object.create(null), s.calls);
  opened.set(s.session_id, s);
  await rpc('event/subscribe', { session_id: s.session_id, events: ['*'], coalesce_ms: 35 });
  await sync(s);
  select(s);
  await list();
  return s;
}
let creating;
async function active() {
  if (current) return current;
  creating ??= openSession().finally(() => (creating = null));
  return creating;
}
async function submit(retry = false) {
  const text = $('input').value;
  if (connecting || (!retry && !text.trim() && !current?.turn_id)) return;
  const s = await active();
  const session_id = s.session_id;
  if (s.turn_id) return rpc('turn/cancel', { session_id, turn_id: s.turn_id });
  if (s.sending) return;
  s.sending = true;
  s.info = '正在提交…';
  controls();
  try {
    await rpc(retry ? 'turn/retry' : 'turn/start', { session_id, input: text });
    if (!retry) {
      drafts.delete(undefined);
      if (s === current) $('input').value = '';
    }
  } finally {
    s.sending = false;
    if (s.info === '正在提交…') s.info = '';
    controls();
  }
}

function prose(text) {
  const el = node('article', null, 'assistant');
  // No HTML interpretation, remote images or clickable model-provided URLs.
  for (const [i, part] of text.split('```').entries()) {
    if (i % 2) {
      el.append(node('pre', part.replace(/^[\w+-]*\n/, '')));
      continue;
    }
    for (const token of part.split(/(\x60[^\x60\n]+\x60|\*\*[^*]+\*\*)/g)) {
      if (token.startsWith('`') && token.endsWith('`')) el.append(node('code', token.slice(1, -1)));
      else if (token.startsWith('**') && token.endsWith('**'))
        el.append(node('strong', token.slice(2, -2)));
      else el.append(token);
    }
  }
  return el;
}
function card(title, text, status) {
  const d = node('details', null, status);
  d.append(node('summary', title), node('pre', text));
  return d;
}
// During token streaming only the current draft changes. Keep scroll and expanded cards intact.
function updateDraft() {
  if (frame) return;
  frame = requestAnimationFrame(() => {
    frame = null;
    const scroll = $('scroll');
    const follow = scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 90;
    renderDraft();
    if (follow) scroll.scrollTop = scroll.scrollHeight;
    controls();
  });
}
function renderDraft() {
  const draft = current?.draft;
  const live = $('live');
  const expanded = live.firstChild?.open;
  live.replaceChildren();
  if (draft?.reasoning) {
    const details = card('思考过程', draft.reasoning);
    details.open = !!expanded;
    live.append(details);
  }
  if (draft?.text) live.append(prose(draft.text));
  if (live.childElementCount) $('welcome').hidden = true;
}
function render(force = false) {
  const s = current,
    scroll = $('scroll'),
    feed = $('feed');
  const follow = force || scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 90;
  const expanded = force ? [] : Array.from(feed.querySelectorAll('details'), (d) => d.open);
  const content = document.createDocumentFragment();
  const calls = new Map();
  const latestAssistant = s?.messages.findLast((m) => m.role === 'assistant');
  function tool(c) {
    const name = c.name || '工具';
    const args =
      typeof c.arguments === 'string' ? c.arguments : JSON.stringify(c.arguments || {}, null, 2);
    const status = c.status || 'running';
    const label =
      {
        success: '完成',
        failed: '失败',
        timeout: '超时',
        denied: '已拒绝',
        cancelled: '已停止',
        running: '执行中',
      }[status] || status;
    const view = card(name + ' · ' + label, args + '\n\n' + (c.text || ''), status);
    content.append(view);
    return view;
  }
  for (const m of s?.messages || []) {
    if (m.role === 'tool') {
      const call = calls.get(m.call_id);
      if (call) {
        call.view.lastChild.textContent += m.text;
        call.view.className = m.status || 'success';
        call.view.firstChild.textContent =
          call.name + ' · ' + (m.status === 'success' || !m.status ? '完成' : m.status);
      } else tool({ ...m, status: m.status || 'success' });
      continue;
    }
    if (m.text) content.append(m.role === 'user' ? node('article', m.text, 'user') : prose(m.text));
    for (const c of m.tool_calls || []) {
      const effective = latestAssistant === m ? s.calls[c.id] || {} : {};
      const view = tool({ ...c.function, ...effective, text: '' });
      calls.set(c.id, { name: effective.name || c.function.name, view });
      if (effective.text) view.lastChild.textContent += effective.text;
    }
  }
  for (const [id, c] of Object.entries(s?.calls || {})) if (!calls.has(id)) tool(c);
  $('welcome').hidden = !!content.childElementCount;
  feed.replaceChildren(content);
  renderDraft();
  feed.querySelectorAll('details').forEach((d, i) => (d.open = !!expanded[i]));
  if (follow) scroll.scrollTop = scroll.scrollHeight;
  controls();
}
function schedule() {
  if (frame) cancelAnimationFrame(frame);
  frame = requestAnimationFrame(() => {
    frame = null;
    render();
  });
}
function controls() {
  const s = current,
    busy = !!s?.turn_id;
  $('title').textContent = s?.title || '新会话';
  $('activity').textContent = s?.info || '';
  $('status').textContent = Object.values(s?.statuses || {})
    .filter(Boolean)
    .join(' · ');
  $('model').textContent = s?.model || '默认模型';
  $('thinking').hidden = !s;
  const levels = [...new Set(['none', ...(s?.thinking_levels || [])])];
  if ($('thinking').dataset.levels !== levels.join()) {
    $('thinking').replaceChildren(
      ...levels.map((l) => new Option(l === 'none' ? '关闭思考' : l, l)),
    );
    $('thinking').dataset.levels = levels.join();
  }
  $('thinking').value = s?.thinking || 'none';
  $('cwd').textContent = s?.cwd || '工作目录';
  $('usage').textContent = s?.usage?.total_tokens
    ? s.usage.total_tokens.toLocaleString() + ' tokens'
    : '';
  $('extras').hidden = !Object.keys(s?.tabs || {}).length;
  $('retry').hidden = !s?.messages.length || busy;
  $('send').textContent = busy ? '■' : '↑';
  $('send').classList.toggle('stop', busy);
  $('send').setAttribute('aria-label', busy ? '停止' : '发送');
  $('input').required = !busy;
  $('send').disabled = connecting || (s?.sending && !busy);
  for (const key of ['cwd', 'thinking', 'model']) $(key).disabled = busy || connecting;
}
function panel(label) {
  const p = $('panel');
  p.querySelector('h2').textContent = label;
  $('details').replaceChildren();
  if (!p.open) p.showModal();
  return $('details');
}
function panels() {
  const el = panel('扩展面板');
  for (const [key, tab] of Object.entries(current?.tabs || {})) {
    el.append(
      node('strong', tab.label || key),
      node('pre', (tab.lines || []).map((l) => l.text).join('\n')),
    );
  }
}
async function change(s, method, data = {}) {
  await rpc(method, { session_id: s.session_id, ...data });
  await sync(s);
  $('panel').close();
}
async function edit(key, label) {
  const s = await active();
  const box = panel(label);
  const field = node('input');
  field.value = s[key];
  const save = button('应用', () => change(s, key + '/set', { [key]: field.value }));
  field.onkeydown = (e) => {
    if (e.key === 'Enter') save.click();
  };
  box.append(field, save);
  field.select();
  if (key === 'model')
    box.append(
      button('获取可用模型', async () => {
        const { models } = await rpc('model/list');
        for (const model of models)
          box.append(
            button(model, () => {
              field.value = model;
            }),
          );
      }),
    );
}
async function tasks() {
  const s = await active();
  const { tasks: rows } = await rpc('task/list', { session_id: s.session_id });
  const box = panel('子任务');
  if (!rows.length) box.append(node('p', '当前会话暂无子任务'));
  for (const r of rows) {
    box.append(node('strong', r.id + ' · ' + r.state), node('p', r.what));
    if (['running', 'queued', 'idle'].includes(r.state)) {
      for (const [method, label] of [
        ['cancel', '打断'],
        ['exit', '结束'],
      ])
        box.append(
          button(label, async () => {
            const res = await rpc('task/' + method, { session_id: s.session_id, task_id: r.id });
            if (res.status !== 'success') warn(res.text);
            await tasks();
          }),
        );
    }
  }
  box.append(button('刷新', tasks));
}
$('settings').onclick = action(async () => {
  const s = await active(),
    id = s.session_id;
  const box = panel('会话设置');
  box.append(node('small', id), node('p', '工具 · ' + s.tools.join(' / ')));
  const name = node('input');
  name.placeholder = '会话标题';
  name.value = s.title || '';
  const row = node('div', null, 'row');
  row.append(
    name,
    button('重命名', () => change(s, 'session/rename', { title: name.value })),
  );
  box.append(
    row,
    button('保存', () => change(s, 'session/save')),
    button('从当前历史派生会话', async () => {
      $('panel').close();
      await openSession(id, true);
    }),
    button('压缩上下文', () => change(s, 'context/compact')),
    button('归档并清空当前上下文', () => change(s, 'context/clear')),
    button('关闭并保存会话', async () => {
      await rpc('session/close', { session_id: id });
      $('panel').close();
      select(null);
      await list();
    }),
  );
});
$('panel').querySelector('button').onclick = () => $('panel').close();
$('tasks').onclick = action(tasks);
$('extras').onclick = panels;
$('model').onclick = action(() => edit('model', '选择模型'));
$('cwd').onclick = action(() => edit('cwd', '工作目录'));
$('thinking').onchange = action(() =>
  change(current, 'thinking/set', { thinking: $('thinking').value }),
);
$('new').onclick = action(() => openSession());
$('refresh').onclick = action(list);
$('filter').oninput = sidebar;
$('expand').onclick = $('collapse').onclick = () => document.body.classList.toggle('fold');
$('retry').onclick = action(() => submit(true));
$('composer').onsubmit = (e) => {
  e.preventDefault();
  action(submit)();
};
$('input').onkeydown = (e) => {
  if (!e.isComposing && e.key === 'Enter' && !e.shiftKey) {
    e.preventDefault();
    if (!current?.turn_id) $('composer').requestSubmit();
  }
};
document.onkeydown = (e) => {
  if (e.isComposing || document.querySelector('dialog[open]')) return;
  if (e.key === 'Escape' && current?.turn_id) action(submit)();
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'n') {
    e.preventDefault();
    $('new').click();
  }
};
for (const b of document.querySelectorAll('.suggestions button')) {
  b.onclick = () => {
    $('input').value = b.textContent;
    $('input').focus();
  };
}
if (innerWidth <= 740) document.body.classList.add('fold');
controls();
connect().catch((e) => {
  $('connection').textContent = '连接失败';
  warn(e);
});
