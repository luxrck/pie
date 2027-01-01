'use strict';

// Only the local App channel owns device management. A peer's replies are scoped
// to its own requests, even if two hosts have the same session or request ID.
const devices = (() => {
  const ios =
    /iPad|iPhone|iPod/.test(navigator.userAgent) ||
    (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  const mobile = ios || /Android|HarmonyOS|OpenHarmony/i.test(navigator.userAgent);
  const saved = new Map();
  let selected = '',
    local,
    peers = [],
    switching = false,
    cleanup,
    invite,
    pairing,
    chooser;
  const find = (id) => (id ? peers.find((d) => d.id === id) : local);
  const symbol = (d) => (d.ssh ? 'terminal' : d.phone ? 'phone' : 'laptop');
  const status = (d) => d.online ? '在线' : d.connecting ? '连接中' : '离线';
  const short = (d) => d.name + (d.online ? '' : ' · ' + status(d));

  function badge(d) {
    const el = node('i', null, 'device-status');
    el.append(icon(symbol(d)));
    if (d.online) el.classList.add('online');
    else if (d.connecting) el.append(icon('spinner'));
    return el;
  }

  function header() {
    const d = find(selected);
    if (!d) return;
    for (const b of [$('device'), $('host')]) {
      b.hidden =
        b.id === 'host' &&
        !compact.matches &&
        !selected &&
        !document.body.classList.contains('fold');
      const content = node('div');
      content.append(
        mobile ? badge(d) : icon(symbol(d)),
        node('span', mobile ? d.name : short(d)),
        icon(b.id === 'host' ? 'down' : 'both'),
      );
      reconcile(b, content);
      b.title = '切换设备 · ' + d.name;
      if (mobile) b.setAttribute('aria-label', b.title + '，' + status(d));
    }
  }
  function route(msg) {
    if (msg.method === 'device/pairing') return verify(msg.params);
    if (msg.method === 'device/expired') {
      if (pairing?.request === msg.params.request && !pairing.outgoing && p.open) {
        pairing.box.replaceChildren(node('p', '配对已结束。'), link('重新配对', 'retry', pair));
        pairing = null;
      }
      return;
    }
    if (msg.method === 'device/changed') return update(msg.params);
    if (msg.method === 'device/message') {
      const { device, message } = msg.params;
      if (device && message) receive(message, device);
    } else receive(msg);
  }
  function interrupt() {
    connecting = true;
    for (const [id, call] of pending) {
      if (!call.control && call.source === selected) {
        pending.delete(id);
        call.reject(new Error('设备连接已切换'));
      }
    }
    questions.clear();
    showQuestion();
    controls();
  }
  function update(data) {
    const old = peers;
    local = { id: '', name: data.name || '本机', phone: mobile, online: true };
    peers = mobile ? data.devices.filter((d) => !d.ssh) : data.devices;
    for (const d of old) {
      if (find(d.id)?.generation !== d.generation) initialized.delete(d.id);
    }
    header();
    if (chooser && p.open) chooser();
    if (invite && pairing?.peer && find(pairing.peer)?.online) success(find(pairing.peer));
    if (!selected) return;
    const d = find(selected);
    if (!d) return action(() => switchTo(''))();
    const previous = old.find((o) => o.id === selected);
    if (!d.online && previous?.online) {
      interrupt();
      warn(d.name + ' 已离线');
    } else if (d.online && previous?.generation !== d.generation) {
      interrupt();
      action(() => switchTo(selected, 'reconnect'))();
    }
  }
  async function switchTo(id, reason = 'select') {
    if (switching) return;
    const reconnect = reason === 'reconnect';
    const d = find(id);
    if (!d?.online) return d?.ssh ? ssh(d) : undefined;
    if (!reconnect && (creating || forking.size || [...opened.values()].some((s) => s.sending)))
      throw Error('正在提交，请稍后切换设备');
    switching = true;
    try {
      const picker = reason !== 'select' && p.open && p.querySelector('.device-list');
      if (!picker) await dismiss();
      if (id === selected && !connecting) return;
      clearTimeout(selectionTimer);
      saveConversation();
      const maps = [drafts, fileDrafts, agentOutbox];
      saved.set(selected, { id: current?.session_id, maps: maps.map((m) => new Map(m)) });
      if (!connecting && !reconnect) {
        for (const session_id of opened.keys())
          rpc('session/detach', { session_id }).catch(() => {});
      }
      interrupt();
      commands.reset();
      current = defaults = undefined;
      opened.clear();
      sessions = [];
      $('filter').value = '';
      selected = id;
      const previous = saved.get(id);
      maps.forEach((map, i) => {
        map.clear();
        for (const [key, value] of previous?.maps[i] || []) map.set(key, value);
      });
      header();
      sidebar();
      showConversation();
      await initialize();
      if (previous?.id && sessions.some((r) => r.session_id === previous.id))
        await openSession(previous.id, { keepSidebar: true });
    } finally {
      switching = false;
    }
  }

  function sheet(label, { anchor, back, full } = {}) {
    const reuse = mobile && !full && p.open && p.f7Modal?.type === 'sheet';
    const height = reuse && $('details').offsetHeight;
    reset();
    const box = reuse ? $('details') : panel(label, anchor);
    if (reuse) {
      p.setAttribute('aria-label', label);
      p.querySelector('h2').textContent = label;
      p.focus({ preventScroll: true });
    }
    p.classList.add('devices');
    const content = node('div', null, 'device-content');
    box.replaceChildren(content);
    if (!mobile) return content;
    if (full) {
      p.classList.add(full);
      return content;
    }
    if (back) {
      const b = iconButton('right', '返回设备列表', drawer);
      b.classList.add('device-tool', 'device-back');
      p.querySelector('.heading').prepend(b);
    }
    if (reuse) {
      box.classList.add(back ? 'router-transition-forward' : 'router-transition-backward');
      content.classList.add(back ? 'page-next' : 'page-previous');
      // Animate the sheet's change in height along with the incoming page.
      queueMicrotask(() => {
        if (!content.isConnected || motion.matches) return;
        const next = content.offsetHeight;
        if (next === height) return;
        const timing = content.getAnimations()[0]?.effect.getTiming();
        if (timing) box.animate({ height: [height + 'px', next + 'px'] }, {
          duration: timing.duration, easing: timing.easing,
        });
      });
    } else {
      p.classList.add('sheet-modal');
      const sheet = ui.sheet.create({
        el: p, backdrop: false, swipeToClose: true, swipeHandler: '.heading',
        animate: !motion.matches,
        on: { closed() { if (p.f7Modal === this) p.close(); } },
      });
      sheet.open();
    }
    return content;
  }
  function dismiss() {
    if (mobile && p.matches('.scanner, .pin-page')) return drawer();
    const sheet = p.f7Modal;
    if (sheet?.type !== 'sheet') return p.close();
    return new Promise(resolve => {
      sheet.once('closed beforeDestroy', resolve);
      // Reversing before the first paint can skip transitionend entirely.
      sheet.close(!motion.matches && !p.getAnimations().length);
    });
  }
  function reset() {
    cleanup?.();
    p.querySelectorAll('.device-tool').forEach(b => b.remove());
    $('details').classList.remove('router-transition-forward', 'router-transition-backward');
    cleanup = chooser = invite = pairing = null;
  }
  function link(text, name, fn) {
    const b = button(text, fn);
    b.className = 'device-link';
    if (name) b.prepend(icon(name));
    return b;
  }
  function menuFor(anchor, manage = false) {
    if (mobile) return drawer();
    const popup = !compact.matches && !manage;
    const label = manage ? '管理设备' : '切换设备';
    const box = sheet(label, { anchor: popup && anchor });
    chooser = () => {
      box.replaceChildren();
      if (popup) box.append(node('small', label, 'caption'));
      if (manage)
        box.append(
          node('p', 'Pie 设备配对后可以互相操作会话，在线时自动连接。SSH 主机使用独立登录。'),
        );
      for (const d of manage ? peers : [local, ...peers]) {
        const b = button('', () => (manage ? remove(d) : switchTo(d.id)));
        b.className = 'device-row';
        b.classList.toggle('offline', !d.online);
        b.disabled = !manage && !d.online && !d.ssh;
        b.append(icon(symbol(d)), node('span', d.name));
        if (!d.id) b.append(node('small', '本机'));
        if (d.ssh) b.append(node('small', 'SSH', 'ssh-tag'));
        if (!d.online) b.append(node('small', d.ssh && !manage ? '登录' : '离线'));
        if (manage) b.append(icon('right'));
        else if (d.id === selected) b.append(icon('check'));
        box.append(b);
      }
      if (box.childElementCount) box.append(node('hr'));
      box.append(link(popup ? '添加设备…' : '添加设备', 'plus', pair));
      if (!manage)
        box.append(link(popup ? '管理设备…' : '管理设备', 'settings', () => menuFor(null, true)));
      if (popup) placeMenu(anchor);
    };
    chooser();
  }

  function drawer() {
    const box = sheet('切换设备');
    const heading = p.querySelector('.heading');
    const connect = iconButton('scan', '配对', scan);
    const code = iconButton('qr', '本机配对码', pair);
    connect.classList.add('device-tool');
    code.classList.add('device-tool');
    heading.prepend(connect);
    heading.append(code);
    const page = node('div', null, 'page');
    const scroll = node('div', null, 'page-content device-list list sortable sortable-enabled');
    const list = node('ul');
    scroll.append(list);
    page.append(scroll);
    box.append(page);
    const menu = $('device-menu');
    const saveOrder = () => {
      const order = Array.from(list.children, row => row.dataset.id);
      localStorage.setItem('device-order', JSON.stringify(order));
    };
    list.addEventListener('sortable:sort', saveOrder);
    // Keep the grabbed row attached if a connection update arrives mid-sort.
    let sorting = false;
    list.addEventListener('pointerdown', (e) => {
      if (e.target.closest('.sortable-handler')) sorting = true;
    });
    function finish() {
      if (!sorting) return;
      sorting = false;
      queueMicrotask(() => { if (list.isConnected && p.open) chooser?.(); });
    }
    ui.on('touchend:passive touchcancel', finish);
    cleanup = () => {
      ui.off('touchend:passive touchcancel', finish);
      if (menu.open) menu.close();
    };
    chooser = () => {
      if (sorting) return;
      const order = JSON.parse(localStorage.getItem('device-order') || '[]');
      const all = new Map([local, ...peers].map((d) => [d.id, d]));
      const rows = node('div');
      for (const id of new Set([...order, ...all.keys()])) {
        const d = all.get(id);
        if (!d) continue;
        const row = node('li', null, 'device-item');
        row.dataset.id = id;
        const b = button('', () => !menu.open && switchTo(id));
        b.className = 'device-row';
        const here = !id && d.name !== '本机';
        b.setAttribute('aria-label', d.name + (here ? '，本机' : '') + '，' + status(d));
        b.setAttribute('aria-pressed', id === selected);
        b.setAttribute('aria-disabled', !d.online);
        b.append(badge(d), node('span', d.name));
        if (here) b.append(node('small', '本机'));
        if (id === selected) b.append(icon('check'));
        if (id) {
          b.setAttribute('aria-haspopup', 'dialog');
          b.oncontextmenu = (e) => {
            e.preventDefault();
            if (menu.open || sorting || !b.isConnected || !find(id)) return;
            const remove = button('删除设备', async () => {
              menu.close();
              if (find(id) && list.isConnected) await forget(id);
            });
            remove.className = 'device-remove';
            remove.append(icon('trash'));
            release(menu);
            menu.setAttribute('aria-label', d.name);
            menu.replaceChildren(node('small', d.name), remove);
            showDialog(menu);
            placeMenu(b, menu);
          };
        }
        row.append(b);
        if (!id && ios && desktop) row.append(iconButton('gear', '本机模型设置', settings));
        if (all.size > 1) {
          const grip = iconButton('grip', '移动 ' + d.name, () => {});
          grip.classList.add('sortable-handler');
          grip.onkeydown = (e) => {
            if (!['ArrowUp', 'ArrowDown'].includes(e.key)) return;
            e.preventDefault();
            const next = e.key === 'ArrowUp' ? row.previousElementSibling : row.nextElementSibling;
            if (!next) return;
            if (e.key === 'ArrowUp') next.before(row);
            else next.after(row);
            saveOrder();
            grip.focus();
          };
          row.append(grip);
        }
        rows.append(row);
      }
      reconcile(list, rows);
    };
    chooser();
  }

  // Credentials only travel through the local app bridge, even while viewing a peer.
  async function settings() {
    // Populate before the sheet measures the next page for its height transition.
    const drawerList = p.querySelector('.device-list');
    const initial = await desktop.invoke('model_settings').catch(() => null);
    if (!drawerList?.isConnected || !p.open) return;
    const box = sheet('本机模型设置', { back: true });
    box.classList.add('provider');
    const note = node('small');
    note.setAttribute('role', 'status');
    if (!initial) {
      note.textContent = '无法读取本机配置，请返回重试';
      box.append(note);
      return;
    }

    function field(label, value, type) {
      const input = node('input');
      input.type = type;
      input.value = value;
      input.setAttribute('aria-label', label);
      input.autocapitalize = 'off';
      input.autocomplete = 'off';
      input.spellcheck = false;
      input.setAttribute('autocorrect', 'off');
      return input;
    }
    const url = field('Base URL', initial.base_url, 'url');
    const key = field('API Key', '', 'password');
    const eye = iconButton('eye', '显示新密钥', () => reveal(key.type === 'password'));
    function reveal(show) {
      key.type = show ? 'text' : 'password';
      eye.title = show ? '隐藏新密钥' : '显示新密钥';
      eye.setAttribute('aria-label', eye.title);
      eye.replaceChildren(icon(show ? 'eyeOff' : 'eye'));
    }
    let model = initial.model, models, revision = 0;
    const address = () => url.value.trim().replace(/\/+$/, '');
    const values = () => ({ provider: { base_url: address(), api_key: key.value.trim(), model } });
    const test = button('测试连接', () => check());
    function resetTest() {
      revision++;
      models = null;
      test.disabled = false;
      test.textContent = '测试连接';
      note.textContent = '';
      key.placeholder = initial.has_key && address() === initial.base_url ? '••••••••••••' : '请输入密钥';
      eye.disabled = !key.value;
    }
    url.oninput = () => {
      key.value = '';
      reveal(false);
      resetTest();
    };
    key.oninput = resetTest;
    resetTest();

    async function check(list) {
      const serial = ++revision;
      test.disabled = true;
      test.textContent = '正在测试…';
      note.textContent = list ? '正在获取模型列表…' : '';
      note.classList.toggle('loading', !!list);
      try {
        const ids = await desktop.invoke('test_provider', values());
        if (serial !== revision) return;
        models = ids;
        note.textContent = '';
        test.textContent = '连接成功';
        if (list?.isConnected) options(list);
      } catch (e) {
        if (serial !== revision) return;
        test.textContent = '测试连接';
        note.classList.remove('loading');
        note.textContent = String(e);
      } finally {
        if (serial === revision) test.disabled = false;
      }
    }
    const save = iconButton('check', '保存本机模型设置', async () => {
      save.disabled = true;
      box.inert = true;
      revision++;
      try {
        await desktop.invoke('save_provider', values());
        key.value = '';
        const local = initialized.get('');
        local.defaults.model = model;
        delete local.catalog;
        if (!selected) {
          loadModels('', local);
          controls();
        }
        if (box.isConnected && p.open) drawer();
      } catch (e) {
        resetTest();
        note.classList.remove('loading');
        note.textContent = String(e);
      } finally {
        save.disabled = false;
        box.inert = false;
      }
    });
    save.classList.add('device-tool', 'provider-save');
    const heading = p.querySelector('.heading');
    const back = heading.querySelector('.device-back');
    heading.append(save);
    const group = node('div', null, 'provider-group');
    for (const [label, input] of [['Base URL', url], ['API Key', key]]) {
      const row = node('div', label, 'provider-row');
      row.append(input);
      if (input === key) row.append(eye);
      group.append(row);
    }
    const choose = button('默认模型', picker);
    const name = node('span');
    choose.append(name, icon('right'));
    const hint = node('small', '仅用于本机对话，不影响已配对的设备。');
    function form() {
      name.textContent = modelName(model);
      box.replaceChildren(group, choose, hint, test, note);
      heading.querySelector('h2').textContent = '本机模型设置';
      p.setAttribute('aria-label', '本机模型设置');
      back.title = '返回设备列表';
      back.setAttribute('aria-label', back.title);
      back.onclick = drawer;
      save.hidden = false;
    }
    function options(list) {
      list.replaceChildren();
      for (const id of new Set([...(models || []), model])) {
        const item = button('', () => {
          model = id;
          form();
        });
        item.append(node('span', modelName(id)));
        item.setAttribute('aria-pressed', id === model);
        if (id === model) item.append(icon('check'));
        list.append(item);
      }
    }
    function picker() {
      reveal(false);
      heading.querySelector('h2').textContent = '默认模型';
      p.setAttribute('aria-label', '默认模型');
      save.hidden = true;
      back.title = '返回本机模型设置';
      back.setAttribute('aria-label', back.title);
      back.onclick = form;
      const list = node('div', null, 'provider-group provider-list');
      options(list);
      const custom = node('div', null, 'provider-group');
      const row = node('div', null, 'provider-row');
      const id = field('模型 ID', '', 'text');
      id.placeholder = '手动填写模型 ID';
      const use = button('使用', () => {
        if (!id.value.trim()) return;
        model = id.value.trim();
        form();
      });
      id.onkeydown = e => {
        if (e.key === 'Enter' && !e.isComposing) use.click();
      };
      row.append(id, use);
      custom.append(row);
      box.replaceChildren(list, custom, note);
      if (!models && (key.value || (initial.has_key && address() === initial.base_url))) {
        check(list);
      }
    }
    form();
  }

  async function forget(id) {
    if (selected === id) await switchTo('', 'remove');
    await rpc('device/remove', { device: id });
    saved.delete(id);
    localStorage.removeItem('recent-dirs/' + id);
    if (mobile) {
      const order = JSON.parse(localStorage.getItem('device-order') || '[]');
      localStorage.setItem('device-order', JSON.stringify(order.filter((key) => key !== id)));
    }
  }
  function remove(d) {
    const box = sheet('移除 ' + d.name + '？');
    box.append(node('p', d.ssh ? '移除登录信息和已保存的主机指纹。' : '连接会立即断开。再次连接需要重新配对。'));
    const b = button('移除设备', async () => {
      await forget(d.id);
      menuFor(null, true);
    });
    b.className = 'device-remove';
    box.append(
      b,
      button('取消', () => menuFor(null, true)),
    );
  }
  function success(d) {
    const box = sheet(d.ssh ? '已连接 ' + d.name : '已与 ' + d.name + ' 配对');
    const b = button('完成', dismiss);
    b.className = 'primary';
    box.append(
      node('p', '当前会话保持不变。'),
      b,
      link('切换到此设备', null, () => switchTo(d.id)),
    );
  }
  function tabs(isSSH) {
    const box = sheet('添加设备');
    const tabs = node('div', null, 'device-tabs');
    tabs.append(
      button('Pie 配对', pair),
      button('SSH', () => ssh()),
    );
    tabs.children[Number(isSSH)].className = 'chosen';
    box.append(tabs);
    return box;
  }
  function error(box, e) {
    let label = box.querySelector('.device-error');
    if (!label) box.append((label = node('small', '', 'device-error')));
    label.textContent = e.message || String(e);
  }
  function verify({ request, outgoing, name, device }) {
    const cancel = () => rpc('device/cancel', { request }).catch(() => {});
    if (!p.open || !pairing?.box.isConnected || outgoing !== pairing.outgoing) {
      cancel();
      return;
    }
    const box = pairing.box;
    pairing.request = request;
    const check = node('strong', request.slice(0, 4) + ' ' + request.slice(4, 8));
    const area = node('div', null, 'device-code');
    area.append(check);
    if (outgoing) cleanup = cancel;
    const confirm = async (accepted) => {
      if (allow.disabled) return;
      allow.disabled = deny.disabled = true;
      if (accepted && !outgoing) pairing.peer = device;
      await rpc('device/confirm', { request, allow: accepted });
      if (!box.isConnected || !p.open || pairing?.request !== request) return;
      if (!accepted) return dismiss();
      box.replaceChildren(node('p', '等待另一台设备确认…'), area, button('取消', dismiss));
    };
    const allow = button('允许配对', () => confirm(true));
    const deny = button('拒绝', () => confirm(false));
    allow.className = 'primary';
    box.replaceChildren(
      node('p', '与 ' + name + ' 配对前，请核对两端字符是否一致。配对后双方可访问会话并执行工具。'),
      area,
      allow,
      deny,
    );
  }
  function pair() {
    const box = mobile ? sheet('本机配对码', { back: true }) : tabs(false);
    const area = node('div', null, 'device-code invitation');
    box.append(area);
    return issue(box, area);
  }
  async function issue(box, area) {
    const note = mobile ? null : node('p', '配对后双方可操作会话和执行工具。');
    if (note) box.append(note, link('配对', 'scan', scan));
    try {
      const { code, room, width, cells, relay } = await rpc('device/code');
      const expire = () => rpc('device/expire', { room }).catch(() => {});
      if (!area.isConnected || !p.open) return expire();
      if (relay) note?.append(' 已启用跨网配对，直连不可用时通过加密中继连接。');
      invite = room;
      pairing = { box, outgoing: false };
      const canvas = node('canvas');
      canvas.width = canvas.height = (width + 8) * 6;
      const ctx = canvas.getContext('2d');
      ctx.fillStyle = 'white';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
      ctx.fillStyle = 'black';
      for (let i = 0; i < cells.length; i++)
        if (cells[i] === '1')
          ctx.fillRect((4 + (i % width)) * 6, (4 + Math.floor(i / width)) * 6, 6, 6);
      const digits = node('strong', code.match(/.{3}/g).join(' '), 'pair-code');
      area.replaceChildren(canvas, digits);
      const duration = 120000;
      const deadline = Date.now() + duration;
      const ring = mobile && $('context').querySelector('svg').cloneNode(true);
      if (ring) digits.append(ring);
      area.append(node('small', mobile ? 'PIN 仅限同一局域网' : 'PIN 仅限同一局域网 · 2 分钟有效 · 请勿分享'));
      let timer;
      const stop = () => {
        clearTimeout(timer);
        document.removeEventListener('visibilitychange', tick);
      };
      const tick = () => {
        // A verification request replaces the QR view. Never renew over it.
        if (!area.isConnected || !p.open) return stop();
        clearTimeout(timer);
        if (document.hidden) return;
        const remaining = deadline - Date.now();
        if (remaining > 0) {
          if (ring) {
            ring.lastElementChild.setAttribute('stroke-dashoffset', 100 * (1 - remaining / duration));
            digits.setAttribute('aria-label', digits.textContent + '，剩余 ' + Math.ceil(remaining / 1000) + ' 秒');
          }
          timer = setTimeout(tick, mobile ? Math.min(1000, remaining) : remaining);
          return;
        }
        stop();
        invite = pairing = null;
        if (!mobile) return area.replaceChildren(link('配对码已过期，重新生成', 'retry', pair));
        area.replaceChildren();
        issue(box, area);
      };
      document.addEventListener('visibilitychange', tick);
      tick();
      cleanup = () => {
        stop();
        expire();
      };
    } catch (e) {
      if (!area.isConnected || !p.open) return;
      area.replaceChildren(link('重新生成', 'retry', pair));
      error(box, e);
    }
  }
  function field(box, name, placeholder = '', type = 'text') {
    const input = node('input');
    input.placeholder = placeholder;
    input.type = type;
    input.autocomplete = 'off';
    input.spellcheck = false;
    input.setAttribute('aria-label', name);
    const label = node('label', name);
    label.append(input);
    box.append(label);
    return input;
  }
  function submitForm(box, label, fn) {
    const b = node('button', label, 'primary');
    b.type = 'submit';
    box.append(b);
    box.onsubmit = async (e) => {
      e.preventDefault();
      if (b.disabled) return;
      b.disabled = true;
      try {
        await fn(b);
      } catch (e) {
        error(box, e);
      } finally {
        b.disabled = false;
      }
    };
    return b;
  }
  async function join(box, params) {
    pairing = { box, outgoing: true };
    box.replaceChildren(node('p', '正在连接另一台设备…'));
    try {
      const { device } = await rpc('device/pair', params);
      if (box.isConnected && p.open) success(find(device));
    } catch (e) {
      if (!box.isConnected || !p.open) return;
      box.replaceChildren(link('重新配对', 'retry', scan));
      error(box, e);
    }
  }
  function invitation(url) {
    const match = /^pie:\/\/pair\/v2\/([^/]+)\/([a-f0-9]{64})\/([a-f0-9]{64})\/([\w-]{43})$/.exec(url);
    if (!match) throw Error('二维码无效，请将两端 Pie 更新到最新版后重新扫码。');
    const addresses = match[1].split(',');
    if (
      addresses.length > 2 ||
      !addresses.every((a) => /^(?:[\d.]+|\[[\da-f:]+\]):\d{1,5}$/i.test(a))
    )
      throw Error('无效的设备地址');
    return { address: addresses[0], fallback: addresses[1], room: match[2], secret: match[3], key: match[4] };
  }
  async function nativePair() {
    const box = p.querySelector('.device-content');
    try {
      const value = await desktop.invoke('pair_input');
      if (!value || !box.isConnected || !p.open) return;
      const params = /^\d{6}$/.test(value) ? { code: value } : invitation(value);
      return join(sheet('连接设备', { back: true }), params);
    } catch (e) {
      if (box.isConnected && p.open) error(box, e);
    }
  }
  function enter() {
    const box = sheet('输入配对码', { full: 'pin-page' });
    box.append(node('p', '连接同一 Wi-Fi，输入另一台设备二维码下方的 6 位数字。'));
    const form = node('form');
    box.append(form);
    const pin = node('div', null, 'pin');
    const digits = node('input');
    digits.setAttribute('aria-label', '配对码');
    digits.autocomplete = 'one-time-code';
    digits.inputMode = 'numeric';
    digits.required = true;
    digits.pattern = '[0-9]{6}';
    digits.title = '请输入 6 位数字';
    const slots = Array.from({ length: 6 }, () => node('span'));
    for (const slot of slots) slot.setAttribute('aria-hidden', 'true');
    pin.append(digits, ...slots);
    form.append(pin);
    const submit = submitForm(form, '配对', () =>
      join(sheet('连接设备', { back: true }), { code: digits.value }));
    box.append(link('扫码配对', 'scan', scan));
    submit.disabled = true;
    digits.oninput = () => {
      const value = digits.value.replace(/\D/g, '').slice(0, 6);
      if (value !== digits.value) digits.value = value;
      slots.forEach((slot, i) => (slot.textContent = value[i] || ''));
      submit.disabled = value.length !== 6;
    };
    const highlight = () => {
      slots.forEach((slot, i) => slot.classList.toggle('active', i === digits.selectionStart));
    };
    digits.onclick = (event) => {
      const cell = Math.floor((event.clientX - pin.getBoundingClientRect().left) * 6 / pin.clientWidth);
      const at = Math.min(digits.value.length, Math.max(0, cell));
      digits.setSelectionRange(at, at);
      highlight();
    };
    digits.addEventListener('selectionchange', highlight);
    digits.addEventListener('input', highlight);
    digits.addEventListener('focus', highlight);
    digits.focus({ preventScroll: true });
  }
  async function scan() {
    if (ios && desktop) return nativePair();
    const box = sheet('扫码配对', { full: 'scanner' });
    const video = node('video');
    video.muted = video.playsInline = true;
    box.append(video, link('输入配对码', 'keypad', enter));
    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        video: { facingMode: 'environment' },
      });
      const stop = () => stream.getTracks().forEach((t) => t.stop());
      if (!box.isConnected || !p.open) return stop();
      cleanup = stop;
      video.srcObject = stream;
      await video.play();
      const canvas = node('canvas');
      canvas.width = canvas.height = 400;
      const ctx = canvas.getContext('2d', { willReadFrequently: true });
      while (box.isConnected && p.open && video.srcObject.active) {
        const w = video.videoWidth,
          h = video.videoHeight,
          r = Math.min(w, h);
        ctx.drawImage(video, (w - r) / 2, (h - r) / 2, r, r, 0, 0, 400, 400);
        const rgb = ctx.getImageData(0, 0, 400, 400).data;
        let pixels = '';
        for (let i = 0; i < rgb.length; i += 4) pixels += String.fromCharCode(rgb[i + 1]);
        const url = await rpc('device/scan', { pixels: btoa(pixels) });
        if (url?.startsWith('pie://pair/') && box.isConnected && p.open) {
          let params;
          try {
            params = invitation(url);
          } catch (e) {
            error(sheet('扫码配对', { back: true }), e);
            return;
          }
          return join(sheet('连接设备', { back: true }), params);
        }
        await new Promise((resolve) => setTimeout(resolve, 300));
      }
    } catch (e) {
      if (!box.isConnected || !p.open) return;
      enter();
      error(p.querySelector('.device-content'), '无法扫码，请检查相机权限或输入配对码。');
    }
  }

  function ssh(old) {
    const box = old ? sheet('登录 ' + old.name) : tabs(true);
    const form = node('form');
    box.append(form);
    const name = !old && field(form, '名称', '可选');
    const host = !old && field(form, '主机', '主机名或 IP 地址');
    const port = !old && field(form, '端口', '22', 'number');
    const user = !old && field(form, '用户名');
    if (!old) {
      host.required = user.required = true;
      port.min = 1;
      port.max = 65535;
      user.autocapitalize = host.autocapitalize = 'none';
    }
    const auth = node('select');
    const choices = [
      ['password', '密码'],
      ['file', '导入 SSH 密钥'],
    ];
    if (!old) choices.unshift(['path', 'SSH 密钥']);
    if (old?.key_file) choices.splice(0, choices.length, ['saved', '已保存的密钥路径']);
    for (const [value, text] of choices) auth.add(new Option(text, value));
    const label = node('label', '认证方式');
    label.append(auth);
    form.append(label);
    const identity = field(form, '密钥路径', '~/.ssh/id_ed25519');
    const key = field(form, '私钥文件', '', 'file');
    const pass = field(form, '密码', '', 'password');
    auth.onchange = () => {
      identity.parentElement.hidden = auth.value !== 'path';
      key.parentElement.hidden = auth.value !== 'file';
      key.required = auth.value === 'file';
      pass.value = '';
      const text = auth.value === 'password' ? '密码' : '密钥口令';
      pass.setAttribute('aria-label', text);
      pass.parentElement.firstChild.textContent = text;
      pass.placeholder = auth.value === 'password' ? '' : '可选';
    };
    auth.onchange();
    form.append(node('small', '首次连接请核对主机指纹。密码和导入的私钥仅本次使用。'));
    let fingerprint = '';
    const pin = node('code');
    form.append(pin);
    const submit = submitForm(form, '连接', async (b) => {
      const target = old
        ? { device: old.id }
        : {
            host: host.value.trim(),
            port: Number(port.value || 22),
            user: user.value.trim(),
            name: name.value.trim() || host.value.trim(),
            identity: auth.value === 'path' ? identity.value.trim() || '~/.ssh/id_ed25519' : '',
            fingerprint,
          };
      if (!old && !fingerprint) {
        const result = await rpc('device/ssh', target);
        if (target.host !== host.value.trim() || target.port !== Number(port.value || 22)) return;
        fingerprint = result.fingerprint;
        pin.textContent = '请核对主机指纹 ' + fingerprint;
        b.textContent = '信任并连接';
        return;
      }
      const file = auth.value === 'file' && key.files[0];
      if (file?.size > 65536) throw Error('私钥文件过大');
      const { device } = await rpc('device/ssh', {
        ...target,
        password: pass.value,
        pem: file ? await file.text() : '',
      });
      pass.value = key.value = '';
      if (box.isConnected && p.open) {
        if (old) await switchTo(device);
        else success(find(device));
      }
    });
    if (!old)
      host.oninput = port.oninput = () => {
        fingerprint = pin.textContent = '';
        submit.textContent = '连接';
      };
  }
  async function setup() {
    Object.assign(paths, {
      eye: 'M2 12Q12 -3 22 12Q12 27 2 12ZM15 12a3 3 0 1 1-6 0a3 3 0 1 1 6 0',
      eyeOff: 'M3 3L21 21M9 5Q16 3 22 12L19 16M5 7L2 12Q7 20 15 19',
      gear: 'M9.6 3L10 1.8H14L14.7 4L17.2 5.5L19.5 5L21.5 8.6L20 10.2V13.8L21.5 15.5L19.5 19L17.1 18.6L14.6 20L14 22.2H10L9.4 20L6.9 18.6L4.5 19L2.5 15.5L4 13.8V10.2L2.5 8.6L4.5 5L6.8 5.5L9.4 4ZM15.6 12a3.6 3.6 0 1 1-7.2 0a3.6 3.6 0 1 1 7.2 0',
      grip: 'M4 7H20M4 12H20M4 17H20',
      laptop: 'M5 5H19V16H5ZM2 19H22',
      phone: 'M7 2H17Q19 2 19 4V20Q19 22 17 22H7Q5 22 5 20V4Q5 2 7 2ZM11 19H13',
      both: 'M7 9L12 4L17 9M7 15L12 20L17 15',
      settings:
        'M3 7H10M14 7H21M3 17H6M10 17H21M14 7A2 2 0 1 1 10 7A2 2 0 1 1 14 7M10 17A2 2 0 1 1 6 17A2 2 0 1 1 10 17',
      scan: 'M3 9V5Q3 3 5 3H9M15 3H19Q21 3 21 5V9M21 15V19Q21 21 19 21H15M9 21H5Q3 21 3 19V15M5 12H19',
      qr: 'M2.5 2.5H9V9H2.5ZM15 2.5H21.5V9H15ZM2.5 15H9V21.5H2.5ZM14 14H16.5V16.5H14ZM21.5 14V15M14 21.5H15M19.5 19.5H21.5V21.5H19.5Z',
      keypad:
        'M6 5H6.1M12 5H12.1M18 5H18.1M6 12H6.1M12 12H12.1M18 12H18.1M6 19H6.1M12 19H12.1M18 19H18.1',
    });
    $('tasks').hidden = true;
    $('host').onclick = $('device').onclick = (e) => menuFor(e.currentTarget);
    // Repeated Escape can produce a non-cancelable dialog close. Navigate at
    // keydown, and retain cancel for system back gestures without a keyboard.
    function goBack(e) {
      if (!e.cancelable) return;
      if (p.f7Modal?.type === 'sheet' || p.matches('.scanner, .pin-page')) {
        e.preventDefault();
        const back = p.querySelector('.device-back');
        if (back) back.click();
        else dismiss();
      }
    }
    p.addEventListener('cancel', goBack);
    p.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !e.isComposing) goBack(e);
    });
    p.addEventListener('close', () => {
      if (!p.open) {
        reset();
        if (p.classList.contains('devices')) $('details').replaceChildren();
      }
    });
    update(await rpc('device/list'));
    // A different client can open a session before this one has subscribed.
    let refreshing = false;
    const refresh = async () => {
      if (connecting || document.hidden || switching || refreshing) return;
      refreshing = true;
      try {
        await list(false, true);
      } catch {
        // A switch invalidates outstanding requests. The new host loads its own list.
      } finally {
        refreshing = false;
      }
    };
    document.addEventListener('visibilitychange', refresh);
    setInterval(refresh, 8000);
  }
  return {
    setup,
    dismiss,
    receive: route,
    header,
    ios,
    mobile,
    get selected() {
      return selected;
    },
  };
})();
