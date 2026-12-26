'use strict';

// The server owns the command vocabulary. Keep view navigation and completion local.
const commands = (() => {
  let catalog = [],
    removed = {},
    generation = 0,
    index = 0,
    selected = false,
    choices = [],
    fileRequest;
  let agent,
    viewKey,
    timer,
    executing = false;
  const agentCommands = ['/tab', '/help', '/info', '/send', '/cancel', '/exit', '/task'];
  const input = () => $('input'),
    box = () => $('completions');
  const isCommand = () => /^\s*\/(?:[a-z][\w-]*)?(?:\s|$)/i.test(input().value);
  const params = (s) => ({ session_id: s.session_id, relative_to: agent });
  const agentState = (a) => (a.idle ? '等待消息' : a.alive ? '运行中' : '已结束');
  async function init() {
    const data = await rpc('command/list');
    catalog = data.commands;
    removed = data.removed;
    $('back').onclick = back;
    document.addEventListener('pointerdown', (e) => {
      if (!box().contains(e.target) && e.target !== input()) hide();
    });
    input().addEventListener('compositionend', suggest);
    input().addEventListener('blur', hide);
    input().addEventListener('click', suggest);
  }
  function hide() {
    generation++;
    box().hidden = true;
    input().removeAttribute('aria-activedescendant');
    choices = [];
  }
  function highlight(i) {
    index = (i + choices.length) % choices.length;
    for (const [j, el] of Array.from(box().children).entries())
      el.setAttribute('aria-selected', j === index);
    const active = box().children[index];
    input().setAttribute('aria-activedescendant', active.id);
    active.scrollIntoView({ block: 'nearest' });
  }
  function accept(i) {
    const { start, end, value } = choices[i];
    hide();
    input().setRangeText(value, start, end, 'end');
    input().focus();
    input().oninput();
  }
  function key(e) {
    if (box().hidden) return false;
    if (e.key === 'Escape') hide();
    else if (['ArrowUp', 'ArrowDown'].includes(e.key)) {
      selected = true;
      highlight(index + (e.key === 'ArrowDown' ? 1 : -1));
    } else if (
      e.key === 'Tab' ||
      (e.key === 'Enter' &&
        !e.shiftKey &&
        (selected ||
          choices[index].file ||
          !catalog.some((c) => c.name === input().value.split(/\s/)[0])))
    )
      accept(index);
    else return false;
    e.preventDefault();
    return true;
  }
  async function suggest(e) {
    hide();
    const token = generation,
      s = current,
      field = input(),
      end = field.selectionStart;
    if (connecting || e?.isComposing || end !== field.selectionEnd) return;
    const text = field.value.slice(0, end),
      match = text.match(/(?:^|\s)@([^\s@]*)$/);
    let start = 0,
      rows = [],
      file = false;
    try {
      if (match && !isCommand() && !agent) {
        file = true;
        start = end - match[1].length - 1;
        const prefix = match[1].toLowerCase();
        fileRequest ??= rpc('workspace/files', { session_id: s?.session_id });
        const result = await fileRequest;
        rows = result.files
          .filter((path) => path.toLowerCase().includes(prefix))
          .slice(0, 40)
          .map((path) => [path, '工作区文件', path + ' ']);
      } else if (text.startsWith('/') && end === field.value.length) {
        const available = catalog.filter(
          (c) => (!s?.turn_id || c.allow_busy) && (!agent || agentCommands.includes(c.name)),
        );
        const space = text.indexOf(' ');
        if (space < 0) {
          rows = available
            .filter((c) => c.name.startsWith(text))
            .map((c) => [c.name, c.description, c.name + (c.completion ? ' ' : '')]);
        } else {
          const cmd = available.find((c) => c.name === text.slice(0, space));
          if (!cmd?.completion) return;
          start = space + 1;
          const prefix = text.slice(start);
          if (/\s/.test(prefix)) return;
          switch (cmd.completion) {
            case 'mode':
              rows = [
                ['auto', '自动压缩'],
                ['tools', '压缩工具输出'],
                ['turns', '压缩轮次'],
              ];
              break;
            case 'level':
              rows = levelsFor(s || defaults).map((l) => [l, effortLabel(l)]);
              break;
            case 'model':
              rows = ((await modelCatalog) || []).map((m) => [
                m,
                m === (s || defaults).model ? '当前模型' : '切换模型',
              ]);
              break;
            case 'agent':
              if (!s || /[*?]/.test(prefix)) return;
              rows = (await rpc('task/info', params(s))).agents.map((a) => [
                a.id,
                agentState(a),
                a.id + (cmd.name === '/send' ? ' ' : ''),
              ]);
              if (cmd.name === '/tab')
                for (const [key, tab] of Object.entries(s.tabs)) rows.push([key, tab.label]);
          }
          rows = rows.filter(([name]) => name.startsWith(prefix));
        }
      }
    } catch (err) {
      if (file) fileRequest = null;
      if (token === generation && !s?.turn_id) warn(err);
      return;
    }
    if (generation !== token || !rows.length || current !== s || field.selectionStart !== end)
      return;
    selected = false;
    choices = rows.map(([label, desc, value = label]) => ({
      label,
      desc,
      start,
      end,
      value,
      file,
    }));
    box().replaceChildren();
    choices.forEach(({ label, desc }, i) => {
      const el = button('', () => accept(i));
      el.id = 'completion-' + i;
      el.setAttribute('role', 'option');
      el.tabIndex = -1;
      el.append(node('strong', label), node('span', desc));
      el.onmousedown = (e) => e.preventDefault();
      el.onmousemove = () => highlight(i);
      box().append(el);
    });
    box().hidden = false;
    highlight(0);
  }
  function help() {
    const el = panel('命令帮助');
    $('panel').classList.add('command-help');
    for (const c of catalog) {
      const row = node('div', null, 'row');
      row.append(node('strong', c.name), node('small', c.description));
      el.append(row);
    }
    el.append(node('small', '@ 补全文件路径 · Tab 补全 · Esc 返回或停止回合'));
  }
  function back() {
    if ($('trace').hidden) return false;
    clearTimeout(timer);
    agent = viewKey = undefined;
    $('trace').hidden = true;
    $('scroll').hidden = false;
    input().placeholder = '给 Pie 发消息';
    controls();
    updateBottom();
    return true;
  }
  function showTrace(title) {
    $('trace').hidden = false;
    $('scroll').hidden = true;
    $('trace').querySelector('strong').textContent = title;
    input().placeholder = agent ? '给 ' + title + ' 递话' : '给 Pie 发消息';
    controls();
    updateBottom();
  }
  function renderTab() {
    if (!viewKey) return;
    const tab = current.tabs[viewKey];
    if (!tab) return back();
    $('trajectory').replaceChildren(node('pre', (tab.lines || []).map((l) => l.text).join('\n')));
  }
  async function tab(s, target) {
    if (target === 'main') {
      back();
      return;
    }
    if (!target) {
      const { agents } = await rpc('task/info', params(s));
      if (s !== current) return;
      const box = panel('切换视图');
      for (const [id, label] of [
        ...agents.map((a) => (a.id === 'main' ? ['main', '主对话'] : ['/' + a.full, a.id])),
        ...Object.entries(s.tabs).map(([k, v]) => [k, v.label || k]),
      ])
        box.append(
          button(label, () => {
            $('panel').close();
            return tab(s, id);
          }),
        );
      return;
    }
    if (Object.hasOwn(s.tabs, target)) {
      back();
      viewKey = target;
      showTrace(s.tabs[target].label || target);
      renderTab();
      return;
    }
    const data = await rpc('task/history', { ...params(s), target });
    if (current !== s) return;
    back();
    agent = data.full;
    showTrace(agent.split('/').slice(1).join('/'));
    const log = $('trajectory');
    let previous;
    async function update(result) {
      if (current !== s || agent !== data.full) return;
      const messages = result.messages;
      if (messages) {
        const follow = !previous || log.scrollHeight - log.scrollTop - log.clientHeight < 80;
        previous = result.version;
        log.replaceChildren();
        for (const m of messages) {
          const row = node('article');
          row.append(
            node('strong', { user: '你', assistant: '助手', tool: '工具' }[m.role] || m.role),
            prose(m.text || JSON.stringify(m.tool_calls || [])),
          );
          log.append(row);
        }
        if (!messages.length) log.textContent = '暂无消息';
        if (follow) log.scrollTop = log.scrollHeight;
      }
      if (result.alive)
        timer = setTimeout(
          action(async () => {
            if (current === s && agent === data.full)
              await update(
                await rpc('task/history', {
                  session_id: s.session_id,
                  target: '/' + agent,
                  version: previous,
                }),
              );
          }),
          1500,
        );
    }
    await update(data);
  }
  async function execute(name, arg, s) {
    const key = params(s);
    const target = arg || (agent ? '/' + agent : 'main');
    switch (name) {
      case '/status': {
        const { report } = await rpc('session/usage', key);
        if (s !== current) return;
        const box = panel('上下文与用量');
        box.append(
          node('small', s.session_id),
          node('small', s.cwd),
          node('pre', report),
          node('strong', '工具'),
          node('p', s.tools.join(' / ') || '无'),
        );
        for (const [key, tab] of Object.entries(s.tabs || {})) {
          box.append(
            node('strong', tab.label || key),
            node('pre', (tab.lines || []).map((l) => l.text).join('\n')),
          );
        }
        return;
      }
      case '/balance': {
        const data = await rpc('account/balance', key);
        if (s !== current) return;
        const el = panel('账号余额');
        el.append(node('small', data.is_available ? '账户可用' : '账户不可用'));
        for (const b of data.balance_infos)
          el.append(
            node('strong', b.currency + ' ' + b.total_balance),
            node(
              'small',
              '赠金 ' + (b.granted_balance || '—') + ' · 充值 ' + (b.topped_up_balance || '—'),
            ),
          );
        return;
      }
      case '/model':
        return setModel(s, arg);
      case '/thinking':
        return change(s, 'thinking/set', { thinking: arg });
      case '/cd':
        return setDirectory(s, arg);
      case '/compact':
        return sessionAction(s, 'context/compact', { mode: arg || 'auto' });
      case '/clear':
        return sessionAction(s, 'context/clear');
      case '/save':
        return sessionAction(s, 'session/save');
      case '/task': {
        if (!arg || arg === 'all') return tasks(!!arg);
        const result = await rpc('task/create', { ...key, arguments: arg });
        warn(
          (result.unrecognized_option
            ? '未识别的参数已作为任务描述：' + result.unrecognized_option + ' · '
            : '') + '已提交子任务',
        );
        return;
      }
      case '/info': {
        const { agents } = await rpc('task/info', { ...key, target: arg || undefined });
        if (current !== s) return;
        const box = panel('Agent 详情');
        const owner = agent || s.session_id;
        for (const a of agents.filter((a) => arg || a.full === owner || a.parent === owner)) {
          box.append(
            node('strong', a.full + ' · ' + agentState(a)),
            node('small', [a.mode, a.agent, a.tools].filter(Boolean).join(' · ')),
            node('p', a.what),
          );
        }
        return;
      }
      case '/tab':
        return tab(s, arg);
      case '/exit':
        if (!arg) return closeSession(s);
        break;
      case '/cancel':
        if (target === 'main') {
          if (s.turn_id) await rpc('turn/cancel', { session_id: s.session_id, turn_id: s.turn_id });
          else warn('没有正在运行的回合');
          return;
        }
        break;
      case '/send': {
        const parts = arg.match(/^(\S+)\s+([\s\S]+)$/);
        if (!parts) throw new Error('用法：/send <id> <内容>');
        if (parts[1] === 'main') {
          if (s.turn_id || s.sending || staged().length)
            throw new Error('请等待当前回合结束，并移除附件后重试');
          return submit(false, parts[2]);
        }
        return deliver(s, parts[1], parts[2]);
      }
      default:
        throw new Error('暂不支持 ' + name);
    }
    const result = await rpc('task' + name, { ...key, target });
    if (result.status !== 'success') throw new Error(result.text);
    warn(result.text);
  }
  async function deliver(s, target, text) {
    const result = await rpc('inbox/send', { ...params(s), target, input: text });
    warn(result.resumed ? '已重新启动子任务并发送消息' : '消息已送达');
    if (result.resumed && current === s && agent) await tab(s, '/' + agent);
  }
  async function run() {
    if (executing || connecting) return;
    executing = true;
    hide();
    const text = input().value;
    let s = current;
    try {
      if (!isCommand()) {
        if (staged().length) throw new Error('子任务递话只支持文本，请移除附件或返回主对话');
        await deliver(s, '/' + agent, text);
      } else {
        const name = text.trim().split(/\s/)[0],
          arg = text.trim().slice(name.length).trim();
        const cmd = catalog.find((c) => c.name === name);
        if (name === '/') help();
        else if (!cmd)
          throw new Error(
            Object.hasOwn(removed, name.slice(1))
              ? removed[name.slice(1)]
              : '未知命令 ' + name + '，输入 /help 查看列表',
          );
        else if (agent && !agentCommands.includes(name))
          throw new Error('请先返回主对话执行 ' + name);
        else if (!cmd.allow_busy && s?.turn_id) throw new Error('请等待当前回合结束再使用 ' + name);
        else if (name === '/help') help();
        else if ((name === '/model' || name === '/thinking') && !arg) modelMenu();
        else if (name === '/cd' && !arg) warn((s || defaults).cwd);
        else if (!s && name === '/exit') warn('当前没有打开的会话');
        else {
          s = await active();
          await execute(name, arg, s);
        }
      }
      if (s === current && input().value === text) {
        input().value = '';
        resizeInput();
        controls();
      } else if (drafts.get(s?.session_id) === text) drafts.delete(s?.session_id);
    } finally {
      executing = false;
    }
  }
  return {
    init,
    suggest,
    key,
    hide,
    help,
    run,
    tab,
    back,
    renderTab,
    isCommand,
    inAgent: () => !!agent,
    invalidateFiles: () => (fileRequest = null),
    reset() {
      hide();
      back();
      fileRequest = null;
    },
  };
})();
