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
    refreshAgent,
    timer,
    navigation = 0,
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
    if ($('back').onclick) return;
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
    const { start, end, value, file } = choices[i];
    hide();
    if (file) {
      const cwd = (current || defaults).cwd;
      if (!attach([{ name: value, workspace: true, cwd, size: 0 }])) return;
    }
    input().setRangeText(file ? '' : value, start, end, 'end');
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
          !catalog.some((c) => input().value === c.name || input().value.startsWith(c.name + ' '))))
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
    if (connecting || field.readOnly || e?.isComposing || end !== field.selectionEnd) return;
    const text = field.value.slice(0, end),
      match = text.match(/(?:^|[\s\p{Script=Han}，。！？、：（])@([^\s@]*)$/u);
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
          .map((path) => [path, '工作区文件']);
      } else if (text.startsWith('/') && end === field.value.length) {
        const available = catalog.filter(
          (c) => (!s?.turn_id || c.allow_busy) && (!agent || agentCommands.includes(c.name)),
        );
        const space = text.indexOf(' ');
        if (space < 0 || available.some((c) => c.name.includes(' ') && c.name.startsWith(text))) {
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
    el.append(node('small', '@ 添加工作区文件 · Tab 补全 · Esc 返回或停止回合'));
  }
  function reset() {
    navigation++;
    clearTimeout(timer);
    agent = viewKey = refreshAgent = fileRequest = undefined;
    $('trace').hidden = true;
    $('scroll').hidden = false;
    hide();
  }
  function back() {
    if (!agent && !viewKey) return false;
    saveConversation();
    reset();
    showConversation(current);
    return true;
  }
  function renderTab() {
    if (!viewKey) return;
    const tab = current.tabs[viewKey];
    if (!tab) return back();
    $('trajectory').replaceChildren(node('pre', (tab.lines || []).map((l) => l.text).join('\n')));
  }
  async function tab(s, target) {
    const request = ++navigation;
    if (target === 'main') {
      back();
      return;
    }
    if (!target) {
      const { agents } = await rpc('task/info', params(s));
      if (s !== current || request !== navigation) return;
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
      saveConversation();
      viewKey = target;
      $('trace').hidden = false;
      $('scroll').hidden = true;
      $('trace').querySelector('strong').textContent = s.tabs[target].label || target;
      renderTab();
      updateBottom();
      return;
    }
    const data = await rpc('task/history', { ...params(s), target });
    if (current !== s || request !== navigation) return;
    saveConversation();
    reset();
    agent = data.full;
    showConversation(data);
    // 每次打开都有独立的轮询周期。即使离开又回到同一路径，也丢弃旧请求。
    let version = data.version,
      sequence = 0;
    const refresh = action(async (resumed = false) => {
      if (refreshAgent !== refresh) return;
      const serial = ++sequence;
      clearTimeout(timer);
      const result = await rpc('task/history', {
        session_id: s.session_id,
        target: '/' + data.full,
        version,
      });
      if (refreshAgent !== refresh || serial !== sequence) return;
      if (result.messages) {
        version = result.version;
        renderMessages(result);
      }
      // inbox/send 可能先于子进程获取运行锁返回，重启后至少再检查一次。
      if (result.alive || resumed) timer = setTimeout(refresh, 1500);
    });
    refreshAgent = refresh;
    if (data.alive) timer = setTimeout(refresh, 1500);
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
      case '/save':
        return sessionAction(s, 'session/save');
      case '/task': {
        if (!arg || arg === 'all') return agentSearch(!!arg);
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
          if (s.sending || staged().length) throw new Error('请等待提交完成，并移除附件后重试');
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
    const origin = refreshAgent;
    const key = agent && target === '/' + agent ? agent : null;
    const item = { text };
    if (key) {
      agentOutbox.set(key, [...(agentOutbox.get(key) || []), item]);
      renderOutbox(s);
      $('scroll').scrollTop = $('scroll').scrollHeight;
    }
    try {
      const result = await rpc('inbox/send', { ...params(s), target, input: text });
      item.input_id = result.input_id;
      if (!key) warn(result.resumed ? '已重新启动子任务并发送消息' : '消息已送达');
      if (origin === refreshAgent) await origin?.(result.resumed);
    } finally {
      if (key && !item.input_id) {
        agentOutbox.set(
          key,
          (agentOutbox.get(key) || []).filter((entry) => entry !== item),
        );
        if (key === agent) renderOutbox(s);
      }
    }
  }
  async function run() {
    if (executing || connecting) return;
    executing = true;
    hide();
    const text = input().value,
      origin = agent;
    let s = current;
    try {
      if (!isCommand()) {
        if (text.trim()) await deliver(s, '/' + agent, text);
      } else {
        const line = text.trim(),
          cmd = catalog
            .filter((c) => line === c.name || (line.startsWith(c.name) && /\s/.test(line[c.name.length] || '')))
            .sort((a, b) => b.name.length - a.name.length)[0],
          name = cmd?.name || line.split(/\s/)[0],
          arg = line.slice(name.length).trim();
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
          if (cmd.operation) {
            const result = await change(s, 'command/run', { input: line });
            if (s === current) {
              if (result.folded === 0) warn('没有可处理的历史消息');
              else if (result.folded) warn(cmd.operation === 'context/clear' ? '已归档较早的消息' : '已生成上下文摘要');
              else if (result.output.text) panel(name).append(node('pre', result.output.text));
            }
          } else await execute(name, arg, s);
        }
      }
      const key = origin || s?.session_id;
      if (s === current && origin === agent && input().value === text) {
        input().value = '';
        resizeInput();
        controls();
      } else if (drafts.get(key) === text) drafts.delete(key);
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
    agentPath: () => agent,
    status: (s) => execute('/status', '', s),
    invalidateFiles() {
      fileRequest = null;
      hide();
    },
    reset,
  };
})();
