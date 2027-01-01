'use strict';

// Only the local App channel owns device management. A peer's replies are scoped
// to its own requests, even if two hosts have the same session or request ID.
const devices = (() => {
  const ios =
    /iPad|iPhone|iPod/.test(navigator.userAgent) ||
    (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  const mobile = ios || /Android/.test(navigator.userAgent);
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
      const sidebar = ios && b.id === 'device';
      const content = node('div');
      content.append(
        sidebar ? badge(d) : icon(symbol(d)),
        node('span', sidebar ? d.name : short(d)),
        icon(b.id === 'host' ? 'down' : 'both'),
      );
      reconcile(b, content);
      b.title = '切换设备 · ' + d.name;
      if (sidebar) b.setAttribute('aria-label', b.title + '，' + status(d));
    }
  }
  function route(msg) {
    if (msg.method === 'device/pairing') return verify(msg.params);
    if (msg.method === 'device/expired') {
      if (pairing?.request === msg.params.request && p.open) {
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
        await openSession(previous.id);
      if (compact.matches && !current && !picker) fold(false);
    } finally {
      switching = false;
    }
  }

  function sheet(label, anchor) {
    reset();
    const box = panel(label, anchor);
    p.classList.add('devices');
    box.append(node('div', null, 'device-content'));
    return box.firstChild;
  }
  async function dismiss() {
    if (ios && p.open && p.classList.contains('devices') && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
      const content = p.querySelector('.device-content');
      const closing = p.animate(
        [{ transform: getComputedStyle(p).transform }, { transform: 'translateY(100%)' }],
        { duration: 180, easing: 'ease-in' },
      );
      await closing.finished.catch(() => {});
      if (!content?.isConnected) return;
    }
    p.close();
  }
  function reset() {
    cleanup?.();
    cleanup = chooser = invite = pairing = null;
  }
  function link(text, name, fn) {
    const b = button(text, fn);
    b.className = 'device-link';
    if (name) b.prepend(icon(name));
    return b;
  }
  function menuFor(anchor, manage = false) {
    if (ios) return drawer();
    const popup = !mobile && !compact.matches && !manage;
    const label = manage ? '管理设备' : '切换设备';
    const box = sheet(label, popup && anchor);
    chooser = () => {
      box.replaceChildren();
      if (popup) box.append(node('small', label, 'caption'));
      if (manage && !mobile)
        box.append(
          node('p', 'Pie 设备配对后可以互相操作会话，在线时自动连接。SSH 主机使用独立登录。'),
        );
      for (const d of manage ? peers : [local, ...peers]) {
        const b = button('', () => (manage ? remove(d) : switchTo(d.id)));
        b.className = 'device-row';
        b.classList.toggle('offline', !d.online);
        b.disabled = !manage && !d.online && !d.ssh;
        b.append(icon(symbol(d)), node('span', d.name));
        if (!d.id && !mobile) b.append(node('small', '本机'));
        if (d.ssh) b.append(node('small', 'SSH', 'ssh-tag'));
        if (!d.online) b.append(node('small', d.ssh && !manage ? '登录' : '离线'));
        if (manage) b.append(icon('right'));
        else if (d.id === selected) b.append(icon('check'));
        box.append(b);
      }
      if (box.childElementCount) box.append(node('hr'));
      if (!mobile) box.append(link(popup ? '添加设备…' : '添加设备', 'plus', pair));
      else if (manage) box.append(link('显示本机配对码', 'scan', pair));
      else {
        const row = node('div', null, 'pair-actions');
        row.append(link('扫码配对', 'scan', scan), link('输入配对码', 'keypad', enter));
        box.append(row);
      }
      if (!manage)
        box.append(link(popup ? '管理设备…' : '管理设备', 'settings', () => menuFor(null, true)));
      if (!manage && document.body.classList.contains('mac'))
        box.append(link('共享配置', 'cloud', shared));
      if (popup) placeMenu(anchor);
    };
    chooser();
  }

  function drawer() {
    const box = sheet('切换设备');
    const list = node('div', null, 'device-list');
    const add = link('添加设备', 'plus', () => {
      sheet('添加设备').append(
        link('扫码配对', 'scan', scan),
        link('输入配对码', 'keypad', enter),
        link('显示本机配对码', 'scan', pair),
        node('hr'),
        link('共享配置', 'cloud', shared),
      );
    });
    box.append(list, add);
    let drag, frame, hold, menuOpen = false;
    let order = JSON.parse(localStorage.getItem('device-order') || '[]');
    const ids = () => Array.from(list.children, (row) => row.dataset.id);
    function move(from, to) {
      if (from === to) return;
      order = ids();
      order.splice(to, 0, ...order.splice(from, 1));
      localStorage.setItem('device-order', JSON.stringify(order));
    }
    chooser = () => {
      if (drag || hold) return;
      const all = new Map([local, ...peers].map((d) => [d.id, d]));
      const rows = node('div');
      for (const id of new Set([...order, ...all.keys()])) {
        const d = all.get(id);
        if (!d) continue;
        const row = node('div', null, 'device-item');
        row.dataset.id = id;
        const b = button('', () => !menuOpen && switchTo(id));
        b.className = 'device-row';
        b.setAttribute('aria-label', d.name + '，' + status(d));
        b.setAttribute('aria-pressed', id === selected);
        b.setAttribute('aria-disabled', !d.online);
        b.append(badge(d), node('span', d.name));
        if (id === selected) b.append(icon('check'));
        if (id) {
          b.setAttribute('aria-haspopup', 'dialog');
          b.oncontextmenu = async (e) => {
            e.preventDefault();
            if (menuOpen || drag || !b.isConnected || !find(id)) return;
            menuOpen = true;
            const { x, y, width, height } = b.getBoundingClientRect();
            try {
              const confirmed = await desktop.invoke('device_menu', {
                name: d.name,
                anchor: [x, y, width, height],
                dark: document.documentElement.classList.contains('dark'),
              });
              if (confirmed && p.open && list.isConnected && find(id)) await forget(id);
            } catch (err) {
              if (list.isConnected) error(box, err);
            } finally {
              menuOpen = false;
            }
          };
        }
        row.append(b);
        if (all.size > 1) {
          const grip = iconButton('grip', '移动 ' + d.name, () => {});
          grip.onkeydown = (e) => {
            if (!['ArrowUp', 'ArrowDown'].includes(e.key)) return;
            e.preventDefault();
            const i = ids().indexOf(id);
            const j = i + (e.key === 'ArrowUp' ? -1 : 1);
            if (!list.children[j]) return;
            move(i, j);
            chooser();
            list.children[j].lastChild.focus();
          };
          row.append(grip);
        }
        rows.append(row);
      }
      reconcile(list, rows);
    };
    chooser();

    // Only the handle captures vertical movement. The name stays scrollable.
    function slide(scrollEdges = true) {
      const { row, start, y, from, scroll } = drag;
      const rect = list.getBoundingClientRect();
      const before = list.scrollTop;
      if (scrollEdges && y < rect.top + 22) list.scrollTop -= 6;
      else if (scrollEdges && y > rect.bottom - 22) list.scrollTop += 6;
      const h = row.offsetHeight;
      const dy = y - start + list.scrollTop - scroll;
      const to = Math.max(0, Math.min(list.childElementCount - 1, from + Math.round(dy / h)));
      drag.to = to;
      Array.from(list.children).forEach((item, i) => {
        const shift = i > from && i <= to ? -h : i < from && i >= to ? h : 0;
        item.style.transform = 'translateY(' + (item === row ? dy : shift) + 'px)';
      });
      if (before !== list.scrollTop) frame = requestAnimationFrame(() => slide());
    }
    function stop(e) {
      if (e && !e.isPrimary) return;
      if (hold) {
        clearTimeout(hold.timer);
        hold = null;
        if (e && list.isConnected) chooser();
      }
      if (!drag) return;
      cancelAnimationFrame(frame);
      if (e?.type === 'pointerup') {
        drag.y = e.clientY;
        slide(false);
      }
      const { from, to, row } = drag;
      drag = null;
      row.classList.remove('moving');
      for (const item of list.children) item.style.transform = '';
      if (e?.type === 'pointerup') move(from, to);
      if (e && list.isConnected) chooser();
    }
    list.onpointerdown = (e) => {
      const row = e.target.closest('.device-item');
      if (!row || !e.isPrimary || e.button !== 0 || drag) return;
      const button = row.firstChild;
      if (e.target.closest('.icon')) {
        e.preventDefault();
        list.setPointerCapture(e.pointerId);
        const from = ids().indexOf(row.dataset.id);
        drag = { row, from, to: from, start: e.clientY, y: e.clientY, scroll: list.scrollTop };
        row.classList.add('moving');
      } else if (button.oncontextmenu && e.pointerType === 'touch') {
        hold = {
          x: e.clientX, y: e.clientY,
          timer: setTimeout(() => button.dispatchEvent(new Event('contextmenu')), 480),
        };
      }
    };
    list.onpointermove = (e) => {
      if (!e.isPrimary) return;
      if (drag) {
        drag.y = e.clientY;
        cancelAnimationFrame(frame);
        slide();
      } else if (hold && Math.hypot(e.clientX - hold.x, e.clientY - hold.y) > 10) stop(e);
    };
    list.onpointerup = list.onpointercancel = list.onlostpointercapture = stop;
    list.addEventListener('touchend', (e) => {
      if ((menuOpen || !list.isConnected) && e.cancelable) e.preventDefault();
    }, { passive: false });
    cleanup = stop;
  }
  function shared() {
    const box = sheet('共享配置');
    const local = (!selected && current) || initialized.get('').defaults;
    const settings = {
      model: local.model,
      reasoning_effort: local.thinking || 'none',
      follow_up: local.follow_up || 'steer',
    };
    const describe = (value) =>
      value.model +
      ' · ' +
      effortLabel(value.reasoning_effort) +
      ' · ' +
      (value.follow_up === 'steer' ? '引导' : '排队');
    async function apply(action) {
      const payload = { action, settings: action === 'save' ? settings : null };
      box.inert = true;
      try {
        const data = await desktop.invoke('cloud', payload);
        if (!box.isConnected || !p.open || data.cancelled) return;
        if (action === 'save' && !data.error) return await apply('read');
        box.replaceChildren(
          node(
            'p',
            '两端选择 iCloud 云盘中的同一文件夹。启动时读取默认模型、思考强度和后续消息方式。密钥和服务地址保留在本机。',
          ),
        );
        if (data.folder) {
          box.append(
            node(
              'strong',
              (data.container ? 'iCloud · Pie' : data.folder) + ' / pie-settings.toml',
            ),
          );
          if (data.settings) box.append(node('p', describe(data.settings)));
          if (!data.error) {
            const form = node('form');
            box.append(node('small', '本机 · ' + describe(settings)), form);
            submitForm(form, data.settings ? '用本机设置覆盖共享配置' : '写入本机设置', () =>
              apply('save'),
            );
          }
        }
        if (data.error) error(box, data.error);
        if (data.native && !data.container)
          box.append(link('使用 Pie 的 iCloud 容器', 'cloud', () => apply('container')));
        box.append(
          link(data.folder ? '更换文件夹' : '选择共享文件夹', 'folder', () => apply('folder')),
        );
        if (data.folder || data.error) {
          box.append(link('停止共享，保留文件', 'close', () => apply('off')));
          box.append(node('small', '重启 Pie 后生效。现有会话保持原设置。'));
        }
      } catch (e) {
        error(box, e);
      } finally {
        box.inert = false;
      }
    }
    return apply('read');
  }

  async function forget(id) {
    if (selected === id) await switchTo('', 'remove');
    await rpc('device/remove', { device: id });
    saved.delete(id);
    localStorage.removeItem('recent-dirs/' + id);
    if (ios) {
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
      if (outgoing) cancel();
      return;
    }
    const box = pairing.box;
    pairing.request = request;
    const check = node('strong', request.slice(0, 4) + ' ' + request.slice(4, 8));
    const area = node('div', null, 'device-code');
    area.append(check);
    if (outgoing) {
      cleanup = cancel;
      box.replaceChildren(node('p', '请在另一台设备核对并允许配对。配对后双方可操作会话和执行工具。'), area);
      return;
    }
    const confirm = async (allow) => {
      if (allow) pairing.peer = device;
      await rpc('device/confirm', { request, allow });
      if (!allow && box.isConnected) await dismiss();
    };
    const allow = button('允许配对', () => confirm(true));
    allow.className = 'primary';
    box.replaceChildren(
      node('p', name + ' 请求配对。请核对两端字符，允许后双方可访问会话并执行工具。'),
      area,
      allow,
      button('拒绝', () => confirm(false)),
    );
  }
  async function pair() {
    const box = mobile ? sheet('本机配对码') : tabs(false);
    const area = node('div', null, 'device-code');
    const note = node('p', '配对后双方可操作会话和执行工具。');
    box.append(area, note);
    if (!mobile) {
      const row = node('div', null, 'row');
      row.append(link('扫码配对', 'scan', scan), link('输入配对码', 'keypad', enter));
      box.append(row);
    }
    try {
      const { code, width, cells, relay } = await rpc('device/code');
      const expire = () => rpc('device/expire', { code }).catch(() => {});
      if (!box.isConnected || !p.open) return expire();
      if (relay) note.append(' 已启用跨网配对，直连不可用时通过加密中继连接。');
      invite = code;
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
      area.append(
        canvas,
        node('strong', code.slice(-6).match(/.{3}/g).join(' '), 'pair-code'),
        node('small', '2 分钟有效 · 请勿分享二维码或数字'),
      );
      const timer = setTimeout(() => {
        area.replaceChildren(link('配对码已过期，重新生成', 'retry', pair));
        invite = null;
      }, 120000);
      cleanup = () => {
        clearTimeout(timer);
        expire();
      };
    } catch (e) {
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
      box.replaceChildren(
        link('重新扫码', 'scan', scan),
        link('输入配对码', 'keypad', () => enter()),
      );
      error(box, e);
    }
  }
  function invitation(url) {
    const match = /^pie:\/\/pair\/([^/]+)\/(\d{12})\/([\w-]{43})$/.exec(url);
    if (!match) throw Error('请扫描 Pie 的设备配对二维码。');
    const addresses = match[1].split(',');
    if (
      addresses.length > 2 ||
      !addresses.every((a) => /^(?:[\d.]+|\[[\da-f:]+\]):\d{1,5}$/i.test(a))
    )
      throw Error('无效的设备地址');
    return { address: addresses[0], fallback: addresses[1], code: match[2], key: match[3] };
  }
  async function nativePair(camera) {
    const box = p.querySelector('.device-content');
    try {
      const value = await desktop.invoke('pair_input', { camera });
      if (!value || !box.isConnected || !p.open) return;
      const params = /^\d{6}$/.test(value) ? { code: value } : invitation(value);
      return join(sheet('连接设备'), params);
    } catch (e) {
      if (box.isConnected && p.open) error(box, e);
    }
  }
  function enter() {
    if (ios && desktop) return nativePair(false);
    const box = sheet('输入配对码');
    if (mobile) p.classList.add('pin-page');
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
    const submit = submitForm(form, '配对', () => join(box, { code: digits.value }));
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
    if (ios && desktop) return nativePair(true);
    const box = sheet('扫码配对');
    if (mobile) p.classList.add('scanner');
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
        if (url?.startsWith('pie://pair/') && box.isConnected && p.open)
          return join(sheet('扫码配对'), invitation(url));
        await new Promise((resolve) => setTimeout(resolve, 300));
      }
    } catch (e) {
      if (!box.isConnected || !p.open) return;
      const fallback = sheet('扫码配对');
      error(fallback, '无法扫码，请检查相机权限或输入配对码。');
      fallback.append(link('输入配对码', 'keypad', enter));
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
      grip: 'M4 7H20M4 12H20M4 17H20',
      cloud: 'M7 18H18A4 4 0 0 0 18 10A6 6 0 0 0 6 10A4 4 0 0 0 7 18Z',
      laptop: 'M5 5H19V16H5ZM2 19H22',
      phone: 'M7 2H17Q19 2 19 4V20Q19 22 17 22H7Q5 22 5 20V4Q5 2 7 2ZM11 19H13',
      both: 'M7 9L12 4L17 9M7 15L12 20L17 15',
      settings:
        'M3 7H10M14 7H21M3 17H6M10 17H21M14 7A2 2 0 1 1 10 7A2 2 0 1 1 14 7M10 17A2 2 0 1 1 6 17A2 2 0 1 1 10 17',
      scan: 'M3 9V3H9M15 3H21V9M21 15V21H15M9 21H3V15M6 12H18',
      keypad:
        'M6 5H6.1M12 5H12.1M18 5H18.1M6 12H6.1M12 12H12.1M18 12H18.1M6 19H6.1M12 19H12.1M18 19H18.1',
    });
    $('tasks').hidden = true;
    $('host').onclick = $('device').onclick = (e) => menuFor(e.currentTarget);
    if (ios) {
      const grip = p.querySelector('.heading');
      let start;
      grip.onpointerdown = (e) => {
        if (!p.classList.contains('devices') || e.target.closest('button')) return;
        grip.setPointerCapture(e.pointerId);
        start = e.clientY;
      };
      grip.onpointermove = (e) => {
        if (start != null) p.style.transform = 'translateY(' + Math.max(0, e.clientY - start) + 'px)';
      };
      grip.onpointerup = grip.onpointercancel = (e) => {
        if (start == null) return;
        if (e.type === 'pointerup' && e.clientY - start > 60) dismiss();
        start = null;
        p.style.transform = '';
      };
      p.addEventListener('cancel', (e) => {
        if (p.classList.contains('devices')) {
          e.preventDefault();
          dismiss();
        }
      });
    }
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

// Leave vertical scrolling and horizontal gestures within code blocks alone.
(() => {
  let start, hold;
  function reset() {
    clearTimeout(hold);
    start = null;
  }
  document.addEventListener('pointerdown', (e) => {
    reset();
    if (e.pointerType !== 'touch' || !e.isPrimary || document.querySelector('dialog[open]'))
      return;
    const row = devices.mobile && e.target.closest('.session button:first-child');
    if (row) {
      hold = setTimeout(() => {
        reset();
        row.dispatchEvent(new Event('contextmenu', { cancelable: true }));
      }, 480);
    }
    const open = !document.body.classList.contains('fold');
    if (row || (compact.matches && (open || (e.clientX < 32 && !e.target.closest('pre,textarea,input')))))
      start = { x: e.clientX, y: e.clientY, id: e.pointerId, open };
  });
  document.addEventListener('pointermove', (e) => {
    if (start?.id !== e.pointerId) return;
    const dx = e.clientX - start.x;
    const dy = Math.abs(e.clientY - start.y);
    if (Math.abs(dx) > 10 || dy > 10) clearTimeout(hold);
    if (dy > 22) reset();
    else if (compact.matches && (start.open ? -dx : dx) > 42) {
      fold(start.open);
      reset();
    }
  });
  document.addEventListener('pointercancel', reset);
  document.addEventListener('pointerup', reset);
})();
