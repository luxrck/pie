// cargo build --all-features && node --test tests/web.cjs
// 测试环境需提供 playwright-core 和 Chromium，可用 CHROMIUM 指定浏览器路径。
const test = require('node:test');
const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');

test('only the Windows desktop combines navigation and window controls', async (t) => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM, headless: true });
  t.after(() => browser.close());
  for (const platform of ['browser', 'MacIntel', 'Win32']) {
    const page = await browser.newPage({ viewport: { width: 760, height: 500 } });
    page.setDefaultTimeout(3000);
    await page.addInitScript((platform) => {
      Object.defineProperty(navigator, 'platform', { value: platform === 'browser' ? 'Win32' : platform });
      if (platform === 'browser') return;
      window.calls = [];
      const win = {
        minimize: () => calls.push('minimize'),
        close: () => calls.push('close'),
        isMaximized: () => calls.includes('maximize'),
        toggleMaximize: () => {
          calls.push('maximize');
          window.dispatchEvent(new Event('resize'));
        },
      };
      window.__TAURI__ = {
        core: { Channel: class {}, invoke: () => new Promise(() => {}) },
        window: { getCurrentWindow: () => win },
      };
    }, platform);
    await page.goto(require('node:url').pathToFileURL(path.resolve(__dirname, '../web/index.html')).href);
    const caption = page.locator('#window-controls');
    assert.equal(await caption.count(), platform === 'Win32' ? 1 : 0);
    assert.equal(await page.locator('body.mac').count(), platform === 'MacIntel' ? 1 : 0);
    assert.equal(await page.locator('#voice').isVisible(), platform === 'MacIntel');
    if (platform !== 'Win32') continue;
    assert.equal(await page.locator('header[data-tauri-drag-region]').count(), 2);
    await page.locator('#title').evaluate((el) => (el.textContent = '长标题'.repeat(100)));
    const title = await page.locator('#title').boundingBox();
    assert.ok(title.x + title.width <= (await caption.boundingBox()).x);
    await caption.getByRole('button', { name: '最小化' }).click();
    await caption.getByRole('button', { name: '最大化' }).click();
    await caption.getByRole('button', { name: '还原' }).waitFor();
    await page.evaluate(() => {
      const dialog = document.getElementById('panel');
      dialog.classList.add('menu');
      showDialog(dialog);
    });
    await page.waitForSelector('dialog[open] #window-controls');
    const bounds = await caption.boundingBox();
    assert.equal(bounds.x + bounds.width, 760);
    assert.equal(bounds.y, 0);
    await page.keyboard.press('Escape');
    await page.waitForSelector('body > #window-controls');
    await caption.getByRole('button', { name: '关闭窗口' }).click();
    assert.deepEqual(await page.evaluate(() => window.calls), ['minimize', 'maximize', 'close']);
  }
});

test('streaming and sidebar refresh keep visible content in place', async (t) => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM, headless: true });
  t.after(() => browser.close());
  const page = await browser.newPage({ viewport: { width: 390, height: 810 }, hasTouch: true });
  await page.addInitScript(() => {
    window.__TAURI__ = { core: { Channel: class {}, invoke: () => new Promise(() => {}) } };
  });
  await page.goto(require('node:url').pathToFileURL(path.resolve(__dirname, '../web/index.html')).href);
  const result = await page.evaluate(async () => {
    const tick = () => new Promise((resolve) => requestAnimationFrame(resolve));
    connecting = false;
    const s = {
      session_id: 'a', title: 'Test', seq: 0, turn_id: 't',
      calls: { x: { name: 'bash', text: 'line\n'.repeat(50), status: 'running' } },
      messages: [
        { role: 'user', text: 'hello' },
        { role: 'assistant', tool_calls: [{ id: 'x', function: { name: 'bash', arguments: '{}' } }] },
      ],
    };
    opened.set('a', s);
    sessions = [s];
    select(s);
    const tool = $('feed').querySelector('details');
    tool.open = true;
    await tick();
    const pre = tool.querySelector('pre');
    pre.scrollTop = 60;
    const row = $('sessions').querySelector('.busy');
    const emit = (method, data) => receive({
      method, params: { session_id: 'a', seq: s.seq + 1, ...data },
    });
    for (let i = 0; i < 6; i++) {
      emit('tool/delta', { call_id: 'x', delta: String(i) });
      await tick();
    }
    sidebar();
    const keptTool = pre.isConnected && tool.open && pre.scrollTop === 60 &&
      pre.textContent.endsWith('012345') && !pre.getAnimations().length;
    const keptRow = row.isConnected;
    emit('message/started', { message_id: 'm' });
    emit('message/delta', { message_id: 'm', delta: 'first\n\nsecond' });
    await tick();
    const body = $('live').querySelector('article');
    const first = body.firstChild, last = body.lastChild;
    emit('message/delta', { message_id: 'm', delta: ' paragraph' });
    await tick();
    emit('message/delta', { message_id: 'm', delta: '\n\n```sh\n' + 'x'.repeat(150) });
    await tick();
    const code = body.querySelector('pre');
    code.scrollLeft = 30;
    emit('message/delta', { message_id: 'm', delta: 'end' });
    await tick();
    let copied;
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: (text) => { copied = text; } } });
    body.querySelector('.block button').click();
    await tick();
    fold(false);
    select(s);
    return {
      keptTool, keptRow,
      keptCode: code.isConnected && code.scrollLeft === 30 && copied === 'x'.repeat(150) + 'end',
      keptText: first.isConnected && last.isConnected && last.textContent === 'second paragraph',
      folded: $('history').inert && getComputedStyle($('shade')).pointerEvents === 'none',
    };
  });
  assert.deepEqual(result, { keptTool: true, keptRow: true, keptCode: true, keptText: true, folded: true });
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.click('#sidebar');
  assert.equal(await page.locator('aside').evaluate((el) => el.getAnimations().length), 0);
});

test('Framework7 moves the mobile toolbar with the conversation but not the keyboard', async (t) => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM, headless: true });
  t.after(() => browser.close());
  const page = await browser.newPage({
    viewport: { width: 390, height: 810 }, hasTouch: true, userAgent: 'iPhone',
  });
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  page.setDefaultTimeout(3000);
  await page.addInitScript(() => {
    window.appearances = [];
    window.__TAURI__ = { core: {
      Channel: class {},
      invoke: (method, args) => {
        if (method !== 'appearance') return new Promise(() => {});
        window.appearances.push(args.dark);
        return Promise.resolve();
      },
    } };
  });
  await page.goto(require('node:url').pathToFileURL(path.resolve(__dirname, '../web/index.html')).href);
  const toolbar = () => page.locator('#sidebar').boundingBox();
  const initial = await toolbar();
  assert.equal(initial.width, 44);
  assert.equal(initial.x, 16);
  assert.equal(initial.y + initial.height / 2, 26);
  assert.equal(await page.evaluate(() => ui.theme), 'ios');
  // The keyboard shrinks the viewport without moving the top buttons.
  const before = await page.locator('#composer').boundingBox();
  await page.evaluate(() => {
    Object.defineProperty(visualViewport, 'height', { value: 406, configurable: true });
    visualViewport.dispatchEvent(new Event('resize'));
  });
  await page.waitForFunction(() => document.body.offsetHeight === 406);
  await page.waitForFunction(() => getComputedStyle($('welcome')).scale === '0.92');
  assert.deepEqual(await toolbar(), initial);
  assert.ok((await page.locator('#composer').boundingBox()).y < before.y - 300);
  await page.fill('#input', 'draft');
  await page.tap('#context');
  assert.equal(await page.locator('#toast').innerText(), '暂无上下文用量');
  assert.equal(await page.locator('dialog[open]').count(), 0);
  assert.ok(await page.evaluate(() => document.activeElement === $('input')));
  await page.tap('#context');
  assert.ok(await page.isHidden('#toast'));
  await page.evaluate(() => updateContext({ context_tokens: 48640, context_window: 128000 }));
  await page.tap('#context');
  assert.equal(await page.innerText('#toast strong'), '上下文 38%');
  assert.equal(await page.innerText('#toast span'), '48.6K / 128K tokens');
  const toast = await page.locator('#toast').boundingBox();
  assert.ok(toast.y + toast.height < (await page.locator('#composer').boundingBox()).y);
  assert.equal(await page.inputValue('#input'), 'draft');
  assert.ok(await page.evaluate(() => document.activeElement === $('input')));
  await page.locator('#toast').waitFor({ state: 'hidden', timeout: 4000 });
  await page.evaluate(() => updateContext({ context_tokens: 96000, context_window: 128000 }));
  assert.ok(await page.isVisible('#context.warning'));
  await page.evaluate(() => {
    delete visualViewport.height;
    visualViewport.dispatchEvent(new Event('resize'));
  });
  await page.waitForFunction(() => document.body.offsetHeight === 810);
  await page.waitForFunction(() => getComputedStyle($('welcome')).scale === 'none');
  // A long conversation follows the composer only when already at the end.
  await page.evaluate(() => {
    $('welcome').hidden = true;
    $('feed').style.height = '2000px';
    $('scroll').scrollTop = $('scroll').scrollHeight;
    updateBottom();
    Object.defineProperty(visualViewport, 'height', { value: 406, configurable: true });
    visualViewport.dispatchEvent(new Event('resize'));
  });
  await page.waitForFunction(() => document.body.offsetHeight === 406);
  assert.ok(await page.evaluate(() => nearBottom($('scroll'))));
  await page.evaluate(() => {
    $('scroll').scrollTop = 200;
    updateBottom();
    delete visualViewport.height;
    visualViewport.dispatchEvent(new Event('resize'));
  });
  await page.waitForFunction(() => document.body.offsetHeight === 810);
  assert.equal(await page.evaluate(() => $('scroll').scrollTop), 200);
  await page.tap('#sidebar');
  assert.ok(await page.isVisible('#sidebar'));
  await page.waitForFunction(() => {
    const drawer = $('history').getBoundingClientRect();
    const main = document.querySelector('main').getBoundingClientRect();
    return drawer.width > 0 && Math.abs(drawer.x) < 1 && Math.abs(drawer.right - main.x) < 1 && Math.abs(main.width - innerWidth) < 0.01;
  });
  assert.ok((await page.locator('#composer').boundingBox()).x > 300);
  await page.waitForFunction(() => ui.panel.allowOpen && sidebarPanel.opened);
  const drawer = await page.locator('#history').boundingBox();
  assert.ok((await toolbar()).x > drawer.width);
  assert.ok((await page.locator('#new').boundingBox()).x >= 390);
  assert.ok((await page.locator('#history-filter').boundingBox()).y < 20);
  assert.equal(await page.evaluate(() => getComputedStyle($('history')).transitionDuration), '0.19s');
  await page.mouse.click(365, 420);
  await page.waitForFunction(() => document.querySelector('main').getBoundingClientRect().left === 0);
  assert.deepEqual(await toolbar(), initial);
  await page.evaluate(() => panel('测试'));
  assert.ok(await page.isVisible('#sidebar'));
  await page.keyboard.press('Escape');
  assert.deepEqual(await toolbar(), initial);
  await page.emulateMedia({ contrast: 'more' });
  assert.ok(await page.isVisible('#sidebar'));
  assert.equal(await page.locator('#composer').evaluate(el => getComputedStyle(el).backdropFilter), 'none');
  await page.emulateMedia({ contrast: 'no-preference', colorScheme: 'dark' });
  assert.match(await page.locator('#composer').evaluate(el => getComputedStyle(el).backgroundColor), /^rgb\(/);
  assert.deepEqual(await toolbar(), initial);
  await page.waitForFunction(() => document.documentElement.classList.contains('dark'));
  // System appearance follows UIKit until the user explicitly overrides it.
  assert.deepEqual(await page.evaluate(() => window.appearances), []);
  await page.evaluate(() => { $('theme').click(); $('theme').click(); });
  assert.deepEqual(await page.evaluate(() => window.appearances), [false, true]);
  // A lifted session stays in its slot, even when the list refreshes underneath it.
  await page.evaluate(() => {
    sessions = Array.from({ length: 10 }, (_, i) => ({
      session_id: String(i), title: '会话 ' + i, mtime: Date.now() / 1000,
    }));
    sidebar();
  });
  await page.tap('#sidebar');
  await page.waitForFunction(() => ui.panel.allowOpen && sidebarPanel.opened);
  for (const index of [6, 0]) {
    const item = page.locator('.session').nth(index);
    const rect = await item.boundingBox();
    await item.locator('button').click({ button: 'right' });
    await page.waitForSelector('#panel.session-menu.shown');
    await page.evaluate(() => Promise.all($('details').getAnimations().map(a => a.finished)));
    const menu = await page.locator('#details').boundingBox();
    const title = await page.evaluate(() => {
      const style = getComputedStyle(p, '::before');
      return { y: parseFloat(style.top), x: parseFloat(style.left), text: p.getAttribute('aria-label') };
    });
    assert.equal(title.text, '会话 ' + index);
    assert.equal(title.y, rect.y);
    assert.equal(title.x, menu.x);
    assert.ok(index ? menu.y + menu.height < rect.y : menu.y > rect.y + rect.height);
    await page.evaluate(() => sidebar());
    assert.ok(await item.isHidden());
    await page.touchscreen.tap(365, 460);
    await item.waitFor();
    assert.deepEqual(await item.boundingBox(), rect);
    assert.ok(await page.isHidden('#panel'));
    assert.ok(await page.isVisible('#history:not([inert])'));
  }
  await page.tap('#sidebar');
  await page.waitForFunction(() => ui.panel.allowOpen && !sidebarPanel.opened);
  // Rotate during a push transition, then reuse the same sidebar on portrait.
  await page.tap('#sidebar');
  await page.waitForSelector('#history.panel-in');
  await page.setViewportSize({ width: 900, height: 410 });
  await page.waitForSelector('#history:not(.panel)');
  await page.setViewportSize({ width: 390, height: 810 });
  await page.waitForSelector('#history.panel[inert]', { state: 'attached' });
  await page.tap('#sidebar');
  await page.waitForFunction(() => ui.panel.allowOpen && sidebarPanel.opened);
  assert.deepEqual(errors, []);
});

test('Mac dictation revises only the selection, never sends or overwrites another draft', async (t) => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM, headless: true });
  t.after(() => browser.close());
  const page = await browser.newPage({ viewport: { width: 760, height: 500 } });
  page.setDefaultTimeout(3000);
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'platform', { value: 'MacIntel' });
    window.recordings = [];
    window.stops = [];
    window.__TAURI__ = { core: {
      Channel: class {},
      invoke(method, params) {
        if (method === 'connect') return new Promise(() => {});
        if (method === 'dictation_start') recordings.push(params.events);
        else if (method === 'dictation_stop') stops.push(params.cancel);
        else throw Error('unexpected RPC ' + method);
        return Promise.resolve();
      },
    } };
  });
  await page.goto(require('node:url').pathToFileURL(path.resolve(__dirname, '../web/index.html')).href);
  await page.evaluate(() => { connecting = false; controls(); });
  const field = page.locator('#input');
  const mic = page.locator('#voice');
  const emit = (state, text = '', index = -1) => page.evaluate(
    ([state, text, index]) => recordings.at(index).onmessage({ state, text }), [state, text, index]);
  await field.fill('保留旧文字。');
  await field.evaluate(el => el.setSelectionRange(2, 5));
  await mic.click();
  await emit('listening');
  const caret = page.locator('#voice-caret');
  await emit('partial', '新');
  const start = await caret.boundingBox();
  assert.equal(await caret.evaluate(el => getComputedStyle(el).animationName), 'voice-blink');
  await emit('partial', '新内容');
  assert.ok((await caret.boundingBox()).x > start.x);
  assert.equal(await caret.evaluate(el => el.previousElementSibling.textContent), '保留新内容');
  assert.equal(await field.inputValue(), '保留新内容。');
  assert.ok(await page.locator('#send').isDisabled());
  await mic.click();
  await emit('final', '新的内容');
  assert.ok(await caret.isHidden());
  assert.equal(await field.inputValue(), '保留新的内容。');
  assert.ok(await field.isEditable());
  await mic.click();
  await emit('listening');
  await emit('partial', '撤销这段'.repeat(100));
  const rect = await field.boundingBox(), tip = await caret.boundingBox();
  assert.ok(await field.evaluate(el => el.scrollTop > 0));
  assert.ok(tip.y >= rect.y && tip.y + tip.height <= rect.y + rect.height);
  await page.keyboard.press('Escape');
  assert.ok(await caret.isHidden());
  await emit('final', '不该插入');
  assert.equal(await field.inputValue(), '保留新的内容。');
  await mic.click();
  await emit('error', '没有麦克风权限');
  assert.equal(await page.locator('#toast').textContent(), '没有麦克风权限');
  assert.ok(await field.isEditable());
  await mic.click();
  await emit('listening');
  await emit('partial', '草稿');
  await page.evaluate(() => { saveConversation(); $('input').value = '另一个会话'; });
  await emit('final', '旧会话结果');
  assert.equal(await field.inputValue(), '另一个会话');
  assert.deepEqual(await page.evaluate(() => stops), [false, true, true]);
  assert.deepEqual(errors, []);
});

test(
  'main and subagent conversations share rendering and retain independent view state',
  { timeout: 30000 },
  async (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pie-web-'));
    const home = path.join(root, 'home');
    const timestamp = '2020-01-01T01:01:01.000';
    const reasoning = 'Thought\n'.repeat(70);
    for (let i = 0; i < 32; i++) {
      const id = 'demo' + i;
      const dir = path.join(home, 'sessions', id);
      fs.mkdirSync(dir, { recursive: true });
      const entries = [
        { type: 'session/header', format: 4, id, timestamp, cwd: root },
        { type: 'message/user', id: 'u', timestamp, content: id },
        {
          type: 'message/assistant',
          id: 'a',
          parent_id: 'u',
          timestamp,
          reasoning_content: reasoning,
          thought_ms: 1234,
          content: '| A | B |\n|---|---|\n| left \\| right | ok | extra |',
        },
      ];
      fs.writeFileSync(
        path.join(dir, 'session.jsonl'),
        entries.map((e) => JSON.stringify(e)).join('\n') + '\n',
      );
      if (i === 0) fs.writeFileSync(path.join(dir, '.trashed'), '');
    }
    // 手动推进本地流，保证每次断言发生在相应增量之后。
    let stream;
    function delta(data, finish_reason = null, usage) {
      stream.write(
        'data: ' + JSON.stringify({ choices: [{ delta: data, finish_reason }], usage }) + '\n\n',
      );
    }
    const model = http.createServer(async (req, res) => {
      if (req.method === 'GET') return res.end('{"data":[]}');
      let body = '';
      for await (const chunk of req) body += chunk;
      if (JSON.parse(body).max_tokens === 1) {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({ usage: { prompt_tokens: windowSize / 8 } }));
      }
      stream = res;
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      delta({ role: 'assistant', reasoning_content: reasoning });
      delta({ content: 'first' });
    });
    model.listen(0, '127.0.0.1');
    await once(model, 'listening');
    const pie = spawn(
      path.resolve(__dirname, '../target/debug/pie'),
      ['server', '0'],
      {
        cwd: root,
        env: {
          ...process.env,
          PIE_HOME: home,
          OPENAI_API_KEY: 'test-only',
          OPENAI_BASE_URL: 'http://127.0.0.1:' + model.address().port + '/v1',
        },
      },
    );
    let browser;
    t.after(async () => {
      await browser?.close();
      model.closeAllConnections();
      model.close();
      if (pie.kill()) await once(pie, 'exit');
      fs.rmSync(root, { recursive: true, force: true });
    });
    let url;
    for await (const line of require('node:readline').createInterface({ input: pie.stderr })) {
      url = line.match(/http:\/\/\S+/)?.[0];
      if (url) break;
    }
    assert.ok(url);
    browser = await chromium.launch({ executablePath: process.env.CHROMIUM, headless: true });
    const page = await browser.newPage({ viewport: { width: 980, height: 430 } });
    page.setDefaultTimeout(5000);
    await page.goto(url);
    await page.waitForSelector('.session');
    assert.equal(await page.locator('[data-id="demo0"]').count(), 0);
    const thumb = await page.locator('#side-thumb').boundingBox();
    const x = thumb.x + thumb.width / 2;
    await page.mouse.move(x, thumb.y + 5);
    await page.mouse.down();
    await page.mouse.move(x, thumb.y + 105);
    await page.mouse.up();
    assert.ok(await page.locator('#sessions').evaluate((nav) => nav.scrollTop > 0));

    await page.locator('.session button').first().click();
    await page.waitForSelector('#feed td');
    assert.deepEqual(await page.locator('#feed td').allTextContents(), ['left | right', 'ok']);
    const arc = page.locator('#context circle:last-child');
    assert.equal(await arc.getAttribute('stroke-dashoffset'), '100');
    assert.equal(await arc.evaluate((el) => getComputedStyle(el).fill), 'none');
    const windowSize = await page.evaluate(() => current.context_window);
    const toggle = page.locator('#feed summary');
    await toggle.click();
    await page.waitForSelector('#bottom:visible');
    await toggle.click();
    await page.waitForSelector('#bottom', { state: 'hidden' });

    await page.fill('#input', 'hello');
    await page.press('#input', 'Enter');
    await page.click('#live summary');
    const busyButton = page.locator('.session.selected.busy button:first-child');
    assert.equal(await busyButton.evaluate(el => getComputedStyle(el, '::after').animationName), 'turn');
    assert.equal(await busyButton.evaluate(el => getComputedStyle(el, '::before').content), 'none');
    const pre = await page.locator('#live pre').elementHandle();
    await pre.evaluate((node) => {
      node.scrollTop = 100;
    });
    delta({ content: ' second' });
    await page.waitForSelector('#live article:has-text("second")');
    assert.equal(await pre.evaluate((node) => node.isConnected && node.scrollTop), 100);
    delta({ content: ' last' }, 'stop', { prompt_tokens: windowSize / 4 });
    stream.end('data: [DONE]\n\n');
    await page.waitForSelector('#feed article:has-text("last")');
    assert.equal(
      await page
        .locator('#feed details')
        .last()
        .evaluate((d) => d.open && d.querySelector('pre').scrollTop),
      100,
    );

    await page.waitForSelector('#retry');
    assert.equal(await page.locator('.session.unread').count(), 0);
    assert.equal(await arc.getAttribute('stroke-dashoffset'), '75');
    assert.match(await page.getAttribute('#context', 'title'), /25.0%/);
    assert.equal(await arc.evaluate((el) => getComputedStyle(el).stroke), 'rgb(52, 199, 89)');
    await page.click('#context');
    await page.waitForSelector('#panel pre');
    assert.equal(await page.textContent('#panel h2'), '上下文与用量');
    await page.keyboard.press('Escape');
    const id = await page.locator('.session.selected').getAttribute('data-id');
    function seedTask(parent, name, messages) {
      const dir = path.join(
        home,
        'sessions',
        parent.replaceAll('/', '/children/'),
        'children',
        name,
      );
      fs.mkdirSync(dir, { recursive: true });
      const prompt = name === 'review' ? '检查仓库状态\n' + '详细描述'.repeat(60) : '检查单元测试';
      fs.writeFileSync(path.join(dir, '.runtime'), JSON.stringify({ pid: 1, parent, prompt }));
      const entries = [
        { type: 'session/header', format: 4, id: name, timestamp, cwd: root },
        ...messages.map(({ role, tool_name, tool_call_id, ...fields }, i) => ({
          type: 'message/' + role,
          ...(role === 'tool' ? { name: tool_name || 'bash', call_id: tool_call_id } : {}),
          id: String(i + 1),
          parent_id: i ? String(i) : undefined,
          timestamp,
          ...fields,
        })),
      ];
      fs.writeFileSync(
        path.join(dir, 'session.jsonl'),
        entries.map((e) => JSON.stringify(e)).join('\n') + '\n',
      );
    }
    const command = 'echo ' + 'hello '.repeat(55) + 'end';
    seedTask(id, 'review', [
      { role: 'user', content: 'inspect' },
      {
        role: 'assistant',
        reasoning_content: reasoning,
        thought_ms: 2300,
        tool_calls: [
          {
            id: 'c',
            type: 'function',
            function: { name: 'bash', arguments: JSON.stringify({ command }) },
          },
        ],
      },
      { role: 'tool', tool_call_id: 'c', status: 'failed', content: '**raw output**' },
      { role: 'assistant', content: '**done**' },
    ]);
    seedTask(id + '/review', 'unit', [{ role: 'user', content: 'nested' }]);
    async function send(text) {
      await page.fill('#input', text);
      await page.press('#input', 'Enter');
    }
    await send('/task');
    await page.waitForSelector('.task-search .caption:has-text("暂无运行中的子任务")');
    await page.keyboard.press('Escape');
    await send('/task all');
    await page.waitForSelector('.task-open');
    const query = page.locator('.task-search .search-query input');
    await query.fill('单元测试');
    assert.deepEqual(await page.locator('.task-open strong').allTextContents(), ['unit']);
    await query.fill('');
    await query.press('ArrowDown');
    assert.equal(await page.textContent('.task-row.selected strong'), 'unit');
    await query.press('ArrowUp');
    assert.equal(await page.textContent('.task-row.selected strong'), 'review');
    await query.press('Escape');
    await send('background');
    await page.waitForSelector('#live article');
    // 切换到子任务时，主对话的流式回复继续写入自己的状态。
    await send('/tab review');
    await page.waitForSelector('#breadcrumbs strong:has-text("review")');
    assert.equal(await page.textContent('#feed .user'), 'inspect');
    assert.equal(await page.textContent('#feed article strong'), 'done');
    assert.equal(await page.locator('#feed .actions button').count(), 2);
    assert.equal(
      await page
        .locator('#retry, #live article, #context:visible, #model:visible, #cwd:visible, #add:visible')
        .count(),
      0,
    );
    assert.equal(
      await page.locator('#feed summary span').first().textContent(),
      'Thought for 2.3s',
    );
    const tool = page.locator('#feed details.failed');
    await tool.locator('summary').click();
    await page.waitForFunction(() =>
      document.querySelector('details.failed summary').textContent.endsWith('end'),
    );
    assert.equal(await tool.locator('summary').textContent(), 'bash · ' + command);
    assert.equal(await tool.locator('pre').textContent(), '**raw output**');
    delta({ content: ' background reply' }, 'stop', { prompt_tokens: windowSize * 0.75 });
    stream.end('data: [DONE]\n\n');
    await page.waitForSelector('.session.selected:not(.busy)');
    assert.equal(await page.textContent('#feed .user'), 'inspect');
    await page.locator('#scroll').evaluate((el) => (el.scrollTop = 25));
    await send('/tab unit');
    await page.waitForSelector('#breadcrumbs strong:has-text("unit")');
    assert.equal(await page.textContent('#feed .user'), 'nested');
    await page.fill('#input', 'unit draft');
    await page.locator('#breadcrumbs button').last().click();
    await page.waitForSelector('#breadcrumbs strong:has-text("review")');
    assert.ok(await tool.evaluate((d) => d.open));
    assert.equal(await page.locator('#scroll').evaluate((el) => el.scrollTop), 25);
    assert.equal(await page.inputValue('#input'), '');
    await page.fill('#input', 'review draft');
    await page.keyboard.press('Escape');
    await page.waitForSelector('#feed article:has-text("background reply")');
    assert.equal(await page.inputValue('#input'), '');
    assert.equal(
      await page
        .locator('#feed details')
        .nth(1)
        .evaluate((d) => d.open && d.querySelector('pre').scrollTop),
      100,
    );
    await page.waitForSelector('#context.warning');
    assert.equal(await arc.getAttribute('stroke-dashoffset'), '25');
    await page.waitForFunction(() =>
      getComputedStyle(document.querySelector('#context circle:last-child')).stroke === 'rgb(255, 204, 0)',
    );
    await page.setInputFiles('#picker', {
      name: 'notes.txt',
      mimeType: 'text/plain',
      buffer: Buffer.from('main only'),
    });
    await page.fill('#input', 'main draft');
    await page.click('#tasks');
    await page
      .locator('#details .task-open')
      .filter({ hasText: /^unit/ })
      .click();
    await page.waitForSelector('#breadcrumbs strong:has-text("unit")');
    assert.equal(await page.inputValue('#input'), 'unit draft');
    await page.locator('#breadcrumbs button').last().click();
    await page.waitForSelector('#breadcrumbs strong:has-text("review")');
    assert.equal(await page.inputValue('#input'), 'review draft');
    assert.equal(await page.locator('#files .attachment').count(), 0);
    // 重新启动已结束的直属子任务，等待真实 task/history 轮询拿到新回复。
    const resumed = once(model, 'request');
    await send('continue review');
    await resumed;
    await page.click('#tasks');
    const running = page.locator('.task-row[data-state="running"]');
    await running.hover();
    assert.equal(await page.textContent('.task-row:first-child strong'), 'review');
    assert.deepEqual(await running.locator('.task-actions button:visible').allTextContents(), [
      '打断',
      '结束',
    ]);
    await query.fill('review');
    delta({ content: ' **resumed**' }, 'stop');
    stream.end('data: [DONE]\n\n');
    await page.waitForSelector('.task-row[data-state="done"]');
    assert.equal(await query.inputValue(), 'review');
    await query.press('Escape');
    await page.waitForSelector('#feed article strong:has-text("resumed")');
    assert.ok(await tool.evaluate((d) => d.open));
    await page.locator('#breadcrumbs button').first().click();
    await page.waitForSelector('#retry');
    assert.equal(await page.inputValue('#input'), 'main draft');
    assert.equal(await page.locator('#files .attachment').count(), 1);

    // 扩展 Tab 仍按纯文本渲染，返回时恢复同一个主对话。
    await page.evaluate(() => {
      current.tabs.log = { label: 'Log', lines: [{ text: '**plain**' }] };
    });
    await send('/tab log');
    await page.waitForSelector('#trace pre');
    assert.equal(await page.textContent('#trace pre'), '**plain**');
    await send('/tab main');
    await page.waitForSelector('#feed article:has-text("background reply")');
    assert.equal(await page.inputValue('#input'), '');

    // 两种搜索共用标题下方的位置、输入行和对话输入框的宽度。
    async function searchLayout() {
      return page.locator('#panel').evaluate(async (panel) => {
        await Promise.all(panel.getAnimations().map((a) => a.finished));
        const rect = (el) => el.getBoundingClientRect();
        const { left, top, width } = rect(panel);
        const field = rect(panel.querySelector('input'));
        const composer = rect(document.getElementById('composer'));
        return {
          panel: [left, top, width].map(Math.round),
          field: [field.left, field.top, field.width, field.height].map(Math.round),
          composer: [composer.left, composer.width].map(Math.round),
        };
      });
    }
    await page.click('#search');
    const sessionsLayout = await searchLayout();
    await page.getByRole('searchbox', { name: '搜索会话' }).fill('demo12');
    assert.deepEqual(await page.locator('.search-results button').allTextContents(), ['demo12']);
    await page.keyboard.press('Escape');

    // 点顶部标题弹出子任务搜索：列出本会话的全部子任务，按名字筛选，回车就切过去。
    await page.click('#title');
    await page.waitForSelector('#panel .search-results button');
    const tasksLayout = await searchLayout();
    assert.deepEqual(sessionsLayout, tasksLayout, '会话搜索与子任务搜索未对齐');
    const [left, , width] = tasksLayout.panel;
    assert.deepEqual([left, width], tasksLayout.composer, '弹框与输入框未对齐');
    assert.deepEqual(
      (await page.locator('#panel .task-open strong').allTextContents()).sort(),
      ['review', 'unit'],
    );
    await page.fill('#panel input[type="search"]', 'unit');
    await page.waitForFunction(
      () => document.querySelectorAll('#panel .search-results button').length === 1,
    );
    await page.press('#panel input[type="search"]', 'Enter');
    await page.waitForSelector('#breadcrumbs strong:has-text("unit")');
    assert.equal(await page.textContent('#feed .user'), 'nested');
    // 双击标题仍然是就地重命名，不会同时弹出搜索框。
    await page.locator('#breadcrumbs button').first().click();
    await page.waitForSelector('#title:visible');
    await page.dblclick('#title');
    await page.waitForSelector('#rename:visible');
    await page.keyboard.press('Escape');
    await page.waitForSelector('#title:visible');
    assert.equal(await page.locator('#panel').evaluate((p) => p.open), false);
    // 输入法合成结束送来的 Enter 只落文本，不把消息发给模型。
    const users = await page.locator('#feed .user').count();
    await page.evaluate(() => {
      const input = document.getElementById('input');
      input.focus();
      input.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true }));
      input.value = 'title';
      input.dispatchEvent(
        new CompositionEvent('compositionend', { bubbles: true, data: 'title' }),
      );
      input.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }),
      );
    });
    await page.waitForTimeout(200);
    assert.equal(await page.inputValue('#input'), 'title');
    assert.equal(await page.locator('#feed .user').count(), users);
    await send('/clear');
    await page.waitForSelector('#context:not(.warning) circle[stroke-dashoffset="87.5"]');
    assert.equal(await page.evaluate(() => current.context_tokens), windowSize / 8);

    // 流式回复尚未结束。先排队，再引导；引导在同一回合先消费。
    await page.locator('#files .attachment button').click();
    await send('original');
    await page.waitForSelector('#live article:has-text("first")');
    const firstTurn = await page.evaluate(() => current.turn_id);
    async function follow(text, key, mode) {
      await page.fill('#input', text);
      await page.press('#input', key);
      await page.waitForFunction(
        ({ text, mode }) =>
          !current.sending &&
          !$('input').value &&
          current.outbox.some((item) => item.text === text && item.mode === mode),
        { text, mode },
      );
      await page.locator('#outbox .user').filter({ hasText: text }).waitFor();
    }
    await follow('later', 'Meta+Enter', 'queue');
    await follow('withdraw', 'Meta+Enter', 'queue');
    const withdraw = page.locator('#outbox button[aria-label="撤回消息"]').last();
    await page.mouse.move(0, 0);
    assert.equal(await withdraw.evaluate((el) => getComputedStyle(el).opacity), '0');
    await page.locator('#outbox .user').last().hover();
    await withdraw.click();
    await page.waitForFunction(() => current.outbox.length === 1);
    await follow('correct', 'Enter', 'steer');
    assert.deepEqual(await page.locator('#outbox .user').allTextContents(), ['correct', 'later']);
    assert.equal(await page.textContent('#outbox'), 'correctlater');
    assert.equal(await page.locator('#feed .user:has-text("correct")').count(), 0);
    delta({ content: ' still streaming' });
    await page.waitForSelector('#live article:has-text("still streaming")');
    assert.ok(
      await page.evaluate(
        () => $('live').getBoundingClientRect().bottom <= $('outbox').getBoundingClientRect().top,
      ),
    );
    function finish(text) {
      delta({ content: text }, 'stop');
      stream.end('data: [DONE]\n\n');
    }
    finish(' original done');
    await page.waitForSelector('#feed .user:has-text("correct")');
    await page.waitForSelector('#live article:has-text("first")');
    assert.equal(await page.evaluate(() => current.turn_id), firstTurn);
    assert.deepEqual(await page.locator('#outbox .user').allTextContents(), ['later']);
    finish(' steered done');
    await page.waitForSelector('#feed .user:has-text("later")');
    await page.waitForSelector('#live article:has-text("first")');
    assert.notEqual(await page.evaluate(() => current.turn_id), firstTurn);
    assert.equal(await page.locator('#outbox .user').count(), 0);
    finish(' queue done');
    await page.waitForSelector('#feed article:has-text("queue done")');
    assert.deepEqual((await page.locator('#feed .user').allTextContents()).slice(-3), [
      'original',
      'correct',
      'later',
    ]);

    await page.waitForSelector('#retry');
    await send('pause test');
    await page.waitForSelector('#live article:has-text("first")');
    await follow('queued after pause', 'Control+Enter', 'queue');
    await page.fill('#input', 'keep my draft');
    await page.press('#input', 'Escape');
    await page.waitForSelector('#outbox button:text-is("继续")');
    assert.equal(await page.inputValue('#input'), 'keep my draft');
    await page.locator('#outbox button:text-is("继续")').click();
    await page.waitForSelector('#feed .user:has-text("queued after pause")');
    await page.waitForSelector('#live article:has-text("first")');
    assert.equal(await page.inputValue('#input'), 'keep my draft');
    finish(' resumed queue done');
    await page.waitForSelector('#feed article:has-text("resumed queue done")');

    // 同批工具各自关联附件。缩略图走会话副本，工具正文不重复显示读图说明。
    await page.waitForSelector('#retry');
    const png = path.join(root, 'preview.png');
    await page.screenshot({ path: png });
    fs.writeFileSync(path.join(root, 'paper.pdf'), '%PDF-1.4\n%%EOF');
    await send('read attachments');
    await page.waitForSelector('#live article:has-text("first")');
    const calls = ['preview.png', 'paper.pdf'].map((file, index) => ({
      id: 'read' + index,
      type: 'function',
      function: { name: 'read', arguments: JSON.stringify({ path: file }) },
    }));
    const next = once(model, 'request');
    delta({ tool_calls: calls.map((call, index) => ({ ...call, index })) }, 'tool_calls');
    stream.end('data: [DONE]\n\n');
    await next;
    const pictures = '#feed details.tool-attachments';
    const picture = page.locator(pictures).first();
    await page.locator(pictures).nth(1).waitFor({ state: 'attached' });
    await page.waitForFunction(
      (sel) => document.querySelector(sel + ' img')?.naturalWidth > 0,
      pictures,
    );
    assert.equal(await page.locator(pictures).count(), 2);
    assert.equal(await picture.locator('summary').textContent(), 'read · preview.png');
    assert.equal(await picture.locator('pre').textContent(), '');
    assert.equal(
      await page.locator(pictures).last().locator('.attachment span').textContent(),
      'paper.pdf',
    );
    await picture.locator('img').click();
    await page.waitForSelector('#details > img');
    await page.keyboard.press('Escape');
    await picture.locator('summary').click();
    finish(' image done');
    await page.waitForSelector('#retry');
    assert.equal(await picture.evaluate((d) => d.open), false);
    fs.unlinkSync(png);

    // 子任务通过自身的历史和副本回放，不能借由其它任务访问。
    const meta = await page.evaluate(
      () => current.messages.find((m) => m.call_id === 'read0').attachments[0],
    );
    seedTask(id, 'photos', [
      { role: 'assistant', tool_calls: [calls[0]] },
      {
        role: 'tool',
        tool_call_id: 'read0',
        tool_name: 'read',
        content: 'output',
        attachments: [meta],
      },
    ]);
    const files = path.join(home, 'sessions', id, 'files');
    const child = path.join(home, 'sessions', id, 'children', 'photos', 'files');
    fs.mkdirSync(child);
    fs.renameSync(path.join(files, meta.id), path.join(child, meta.id));
    await send('/tab photos');
    await page.waitForSelector('#breadcrumbs strong:has-text("photos")');
    await page.waitForFunction(
      (sel) => document.querySelector(sel + ' img')?.naturalWidth > 0,
      pictures,
    );
    assert.equal(await picture.locator('pre').textContent(), 'output');
    await assert.rejects(
      page.evaluate(
        ({ id, meta }) =>
          rpc('attachment/preview', {
            session_id: id,
            target: id + '/review',
            attachment_id: meta.id,
          }),
        { id, meta },
      ),
      /子任务没有该附件/,
    );
    fs.copyFileSync(path.join(child, meta.id), path.join(files, meta.id));
    await send('/tab main');
    await page.waitForSelector('#breadcrumbs', { state: 'hidden' });
    assert.equal(await picture.evaluate((d) => d.open), false);
    await picture.locator('summary').click();
    await page.waitForFunction(
      (sel) => document.querySelector(sel + ' img')?.naturalWidth > 0,
      pictures,
    );

    // 重新连接，重新从磁盘加载历史，源图片已删除。
    await page.reload();
    await page
      .locator('.session[data-id="' + id + '"] button')
      .first()
      .click();
    await page.waitForFunction(
      (sel) => document.querySelector(sel + ' img')?.naturalWidth > 0,
      pictures,
    );
    assert.equal(await picture.locator('pre').textContent(), '');

    // Fork the first reply after reloading a multi-turn conversation.
    const branches = page.locator('#feed .actions [aria-label="从此处派生新会话"]');
    assert.ok((await branches.count()) > 1);
    const original = await page.locator('#feed .user').allTextContents();
    await branches.first().click();
    await page.waitForFunction((parent) => current.session_id !== parent, id);
    assert.deepEqual(await page.locator('#feed .user').allTextContents(), original.slice(0, 1));
    assert.equal(await branches.count(), 1);
    assert.deepEqual(await page.locator('#feed td').allTextContents(), ['left | right', 'ok']);
    await page.locator('.session[data-id="' + id + '"] button').first().click();
    await page.waitForFunction((parent) => current.session_id === parent, id);
    assert.deepEqual(await page.locator('#feed .user').allTextContents(), original);

    // Complete a real stream while another conversation is selected.
    await page.fill('#input', 'reply while I am away');
    await page.press('#input', 'Enter');
    await page.waitForSelector('#live article');
    await page.locator('.session:not(.selected) button:first-child').first().click();
    await page.waitForFunction(parent => current.session_id !== parent, id);
    const row = '.session[data-id="' + id + '"]';
    await page.waitForSelector(row + '.busy');
    assert.equal(await page.locator('.session.unread').count(), 0);
    delta({ content: ' finished elsewhere' }, 'stop');
    stream.end('data: [DONE]\n\n');
    await page.waitForSelector(row + '.unread:not(.busy)');
    await page.evaluate(() => list());
    await page.locator(row + '.unread button:first-child').click();
    await page.waitForSelector(row + '.selected');
    await page.waitForSelector('#feed article:has-text("finished elsewhere")');
    await page.evaluate(() => list());
    assert.equal(await page.locator('.session.unread').count(), 0);
  },
);

test('pair two native channels, switch hosts and keep drafts separate', async (t) => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM, headless: true });
  t.after(() => browser.close());
  const errors = [];
  async function app(width, android = false) {
    const page = await browser.newPage({
      viewport: { width, height: 810 },
      hasTouch: width < 500,
      userAgent: android ? 'Android' :
        width < 500
          ? 'Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148'
          : undefined,
    });
    page.setDefaultTimeout(6000);
    page.on('pageerror', (e) => errors.push(e.message));
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pie-web-'));
    fs.writeFileSync(path.join(root, 'project notes.md'), 'workspace only');
    const pie = spawn(path.resolve(__dirname, '../target/debug/pie'), ['server', '--app'], {
      cwd: root,
      env: {
        ...process.env,
        PIE_HOME: path.join(root, 'home'),
        PIE_RELAY: 'off',
        PIE_DISCOVERY: 'off',
        OPENAI_API_KEY: 'test-only',
        OPENAI_BASE_URL: 'http://127.0.0.1:1',
      },
    });
    t.after(async () => {
      if (pie.kill()) await once(pie, 'exit');
      fs.rmSync(root, { recursive: true, force: true });
    });
    await page.exposeFunction('writeRpc', (msg) => {
      // The QR carries the real interface list. Keep the test on loopback.
      if (msg.method === 'device/pair') {
        msg.params.address = '127.0.0.1:' + msg.params.address.split(':').pop();
        delete msg.params.fallback;
      }
      pie.stdin.write(JSON.stringify(msg) + '\n');
    });
    const lines = require('node:readline').createInterface({ input: pie.stdout });
    lines.on('line', (line) =>
      page.evaluate((msg) => window.events.onmessage(msg), JSON.parse(line)).catch(() => {}),
    );
    await page.addInitScript(() => {
      window.__TAURI__ = {
        core: {
          Channel: class {},
          invoke: async (method, args) => {
            if (method === 'connect') window.events = args.events;
            else if (method === 'send') await window.writeRpc(args.message);
            else if (method === 'model_settings') {
              return { base_url: 'https://api.example.org', model: 'deepseek-flash', has_key: true };
            } else if (method === 'test_provider') {
              if (args.provider.api_key !== 'test-only') throw '认证失败，请检查 API Key';
              return ['deepseek-flash', 'deepseek-v4-pro'];
            } else if (method === 'save_provider') {
              window.savedProvider = args.provider;
            } else if (method === 'pair_input') {
              window.pairOpened = (window.pairOpened || 0) + 1;
              return window.pairResult ?? null;
            }
          },
        },
      };
    });
    await page.goto(
      require('node:url').pathToFileURL(path.resolve(__dirname, '../web/index.html')).href,
    );
    await page.waitForFunction(() => !document.getElementById('device').hidden);
    return page;
  }
  const mac = await app(1120),
    phone = await app(390);
  assert.equal(await mac.locator('body.ios').count(), 0);
  assert.equal(await mac.locator('footer #theme').count(), 1);
  assert.ok(await phone.locator('#toolbar #theme').isHidden());
  assert.equal(await phone.locator('#cwd').isVisible(), false);
  const choose = async (page) => {
    const picker = page.waitForEvent('filechooser');
    if (page === phone) await page.tap('#add');
    else await page.click('#add');
    assert.equal(await page.locator('dialog[open]').count(), 0);
    return picker;
  };
  for (const page of [mac, phone]) {
    const local = await choose(page);
    assert.ok(local.isMultiple());
    await local.setFiles([]);
    await page.fill('#input', 'test@notes');
    assert.ok(await page.isHidden('#completions'));
    await page.fill('#input', '阅读@notes');
    const option = page.getByRole('option').filter({ hasText: 'project notes.md' });
    await option.waitFor();
    if (page === mac) await page.keyboard.press('Tab');
    else await option.tap();
    assert.equal(await page.inputValue('#input'), '阅读');
    assert.equal(await page.locator('#files .attachment small').innerText(), '工作区引用');
    await page.fill('#input', '@notes');
    await option.waitFor();
    await page.keyboard.press('Enter');
    assert.equal(await page.locator('#files .attachment').count(), 1);
    await page.getByRole('button', { name: '移除 project notes.md' }).click();
    assert.equal(await page.inputValue('#input'), '');
  }
  assert.equal(await phone.locator('#files .attachment').count(), 0);
  assert.equal(await phone.evaluate(() => !!current), false);
  // WKWebView may shrink the visual viewport and pan the root independently.
  await phone.evaluate(() => {
    const vv = window.visualViewport;
    Object.defineProperty(vv, 'height', { value: 406, configurable: true });
    document.documentElement.style.height = '1250px';
    window.scrollTo(0, 404);
    vv.dispatchEvent(new Event('resize'));
    vv.dispatchEvent(new Event('scroll'));
  });
  await phone.waitForFunction(() => scrollY === 0 && document.body.offsetHeight === 406);
  const composer = await phone.locator('#composer').boundingBox();
  assert.ok(composer.y > 0 && composer.y + composer.height <= 406);
  await phone.evaluate(() => {
    document.documentElement.style.height = '';
    delete window.visualViewport.height;
    window.visualViewport.dispatchEvent(new Event('resize'));
  });
  await phone.waitForFunction(() => document.body.offsetHeight === 810);
  await phone.tap('#model');
  for (const selector of ['#composer', '#panel.reasoning']) {
    const bg = await phone.locator(selector).evaluate(el => getComputedStyle(el).backgroundColor);
    assert.match(bg, /^rgb\(/, selector + ' must be opaque');
  }
  await phone.keyboard.press('Escape');
  await phone.waitForSelector('#panel', { state: 'hidden' });
  const glass = () => phone.locator('#composer').evaluate(el => getComputedStyle(el).boxShadow);
  assert.notEqual(await glass(), 'none');
  assert.equal((await phone.locator('#new').boundingBox()).width, 44);
  await phone.emulateMedia({ contrast: 'more' });
  assert.equal(await glass(), 'none');
  await phone.emulateMedia({ contrast: 'no-preference' });
  await phone.tap('#title');
  assert.equal(await phone.locator('#title').evaluate(el => el.tagName), 'SPAN');
  assert.equal(await phone.locator('dialog[open]').count(), 0);
  await phone.tap('#composer', { position: {x: 88, y: 6} });
  assert.ok(await phone.evaluate(() => document.activeElement === $('input')));
  await phone.click('#host');
  const pairButton = page => page.getByRole('button', { name: '配对', exact: true });
  const codeButton = page => page.getByRole('button', { name: '本机配对码', exact: true });
  const back = page => page.getByRole('button', { name: '返回设备列表' });
  await phone.evaluate(() => Promise.all($('panel').getAnimations().map(a => a.finished)));
  assert.equal(await phone.locator('#panel .heading button:visible').count(), 2);
  assert.equal(await phone.locator('.device-content > button').count(), 0);
  assert.doesNotMatch(await phone.locator('#panel').innerText(), /添加设备/);
  const left = await pairButton(phone).boundingBox();
  const right = await codeButton(phone).boundingBox();
  assert.deepEqual([left.width, left.height, right.width, right.height], [44, 44, 44, 44]);
  assert.equal(left.y, right.y);
  assert.equal(left.x, phone.viewportSize().width - right.x - right.width);
  assert.ok(left.x < 24);
  await pairButton(phone).tap();
  assert.equal(await phone.evaluate(() => window.pairOpened), 1);
  await phone.locator('.device-row').waitFor();
  await phone.keyboard.press('Escape');
  await mac.click('#new');
  await mac.waitForSelector('.session');
  await mac.fill('#input', 'Mac draft');
  await phone.click('#host');
  assert.equal(await phone.locator('.device-tabs, .device-code').count(), 0);
  assert.doesNotMatch(await phone.locator('#panel').innerText(), /SSH|端口|主机名/);
  await phone.touchscreen.tap(160, 170);
  await phone.locator('#panel').waitFor({ state: 'hidden' });
  const android = await app(390, true);
  await android.evaluate(() => {
    navigator.mediaDevices.getUserMedia = () => new Promise(() => {});
  });
  await android.click('#host');
  await pairButton(android).tap();
  await android.getByText('输入配对码', { exact: true }).click();
  assert.equal(await android.locator('#panel input').count(), 1);
  assert.equal(await android.locator('.pin span').count(), 6);
  const pin = android.getByLabel('配对码', { exact: true });
  await pin.fill('01 23');
  assert.ok(await android.getByRole('button', { name: '配对', exact: true }).isDisabled());
  await pin.fill('012 345');
  assert.ok(await android.getByRole('button', { name: '配对', exact: true }).isEnabled());
  assert.deepEqual(await android.locator('.pin span').allTextContents(), [...'012345']);
  assert.equal(await android.getByLabel('配对码', { exact: true }).inputValue(), '012345');
  await android.getByRole('button', { name: '关闭', exact: true }).tap();
  await codeButton(android).waitFor();
  await pairButton(android).tap();
  await android.locator('#panel.scanner').waitFor();
  await android.keyboard.press('Escape');
  await pairButton(android).waitFor();
  await android.locator('.device-row').waitFor();
  await android.keyboard.press('Escape');
  await mac.click('#device');
  await mac.getByText('添加设备…').click();
  const code = (await mac.locator('.device-code strong').innerText()).replaceAll(' ', '');
  assert.match(code, /^[0-9]{6}$/);
  assert.doesNotMatch(await mac.locator('.device-code').innerText(), /:\d+/);
  const decode = () => mac.evaluate(async () => {
    const canvas = document.createElement('canvas');
    canvas.width = canvas.height = 400;
    const ctx = canvas.getContext('2d');
    ctx.drawImage(document.querySelector('.device-code canvas'), 0, 0, 400, 400);
    const data = ctx.getImageData(0, 0, 400, 400).data;
    let pixels = '';
    for (let i = 0; i < data.length; i += 4) pixels += String.fromCharCode(data[i]);
    return rpc('device/scan', { pixels: btoa(pixels) });
  });
  const decoded = await decode();
  assert.match(decoded, /^pie:\/\/pair\/v2\/[^/]+\/[a-f0-9]{64}\/[a-f0-9]{64}\/[\w-]{43}$/);
  assert.notEqual(decoded.split('/')[5], decoded.split('/')[6]);
  await phone.click('#host');
  await android.click('#host');
  await pairButton(android).tap();
  const camera = await android.locator('#panel video').boundingBox();
  assert.deepEqual(camera, { x: 0, y: 0, ...android.viewportSize() });
  await android.getByText('输入配对码', { exact: true }).click();
  assert.equal(await android.locator('.scanner').count(), 0);
  await android.keyboard.press('Escape');
  await codeButton(android).waitFor();
  await android.evaluate(() => {
    navigator.mediaDevices.getUserMedia = async () => { throw Error('permission denied'); };
  });
  await pairButton(android).tap();
  await pin.waitFor();
  await android.getByText(/无法扫码/).waitFor();
  await android.keyboard.press('Escape');
  await codeButton(android).waitFor();
  // Feed the real QR through the scanner with a virtual camera.
  await android.evaluate((url) => {
    navigator.mediaDevices.getUserMedia = async () => {
      const img = new Image();
      img.src = url;
      await img.decode();
      const canvas = document.createElement('canvas');
      canvas.width = canvas.height = 400;
      const ctx = canvas.getContext('2d');
      const stream = canvas.captureStream();
      window.testCamera = stream;
      const frame = () => {
        ctx.drawImage(img, 0, 0, 400, 400);
        if (stream.active) requestAnimationFrame(frame);
      };
      frame();
      return stream;
    };
  }, await mac.locator('.device-code canvas').evaluate((c) => c.toDataURL()));
  await pairButton(android).tap();
  await mac.getByRole('button', { name: '允许配对' }).waitFor();
  assert.equal(await android.evaluate(() => window.testCamera.active), false);
  await android.getByRole('button', { name: '允许配对' }).tap();
  await android.getByText('等待另一台设备确认…').waitFor();
  await android.keyboard.press('Escape');
  await mac.waitForSelector('.device-code strong', { state: 'hidden' });
  await mac.keyboard.press('Escape');
  await mac.click('#device');
  await mac.getByText('添加设备…').click();
  await mac.waitForSelector('.device-code canvas');
  const qr = await decode();
  await phone.evaluate(value => { window.pairResult = value; }, qr);
  await pairButton(phone).tap();
  assert.equal(await phone.evaluate(() => window.pairOpened), 2);
  assert.equal(await phone.locator('#panel video').count(), 0);
  assert.equal(await phone.getByLabel('设备地址').count(), 0);
  await mac.getByRole('button', { name: '允许配对' }).waitFor();
  assert.equal(await mac.locator('.device-code strong').innerText(), await phone.locator('.device-code strong').innerText());
  await mac.getByRole('button', { name: '允许配对' }).click();
  await mac.getByText('等待另一台设备确认…').waitFor();
  assert.equal(await phone.getByText('完成', { exact: true }).count(), 0);
  await phone.getByRole('button', { name: '允许配对' }).tap();
  await phone.getByText('完成', { exact: true }).click();
  await phone.locator('#panel').waitFor({ state: 'hidden' });
  await mac.getByText('完成', { exact: true }).click();
  await phone.fill('#input', 'phone draft');
  await phone.click('#host');
  assert.equal(await phone.locator('.device-list .device-status.online').count(), 2);
  assert.equal(await phone.locator('.device-item[data-id=""] small').innerText(), '本机');
  assert.equal(await phone.locator('.device-item:not([data-id=""]) small').count(), 0);
  assert.equal(await phone.locator('#device .device-status.online').count(), 1);
  assert.ok(await phone.isVisible('#host .device-status.online'));
  await phone.locator('.device-row').nth(1).click();
  // First visit from the title bar must not open the sidebar to offer a session.
  await phone.waitForFunction(() => !connecting && devices.selected && sessions.length);
  assert.equal(await phone.getAttribute('#sidebar', 'aria-expanded'), 'false');
  await phone.tap('#sidebar');
  await phone.waitForSelector('.session');
  assert.ok(await phone.isVisible('#cwd'));
  const width = (await phone.locator('aside').boundingBox()).width;
  assert.ok(width > 270 && width < 330);
  const touch = await phone.context().newCDPSession(phone);
  await phone.evaluate(() => Promise.all($('history').getAnimations().map(a => a.finished)));
  for (const [type, x] of [
    ['touchStart', 240],
    ['touchMove', 220],
    ['touchMove', 120],
    ['touchMove', 35],
    ['touchEnd', 0],
  ]) {
    await touch.send('Input.dispatchTouchEvent', { type, touchPoints: x ? [{ x, y: 360 }] : [] });
  }
  await phone.waitForFunction(() => ui.panel.allowOpen && !sidebarPanel.opened && document.body.classList.contains('fold'));
  const picker = await choose(phone);
  assert.ok(picker.isMultiple());
  await picker.setFiles({ name: 'local.txt', mimeType: 'text/plain', buffer: Buffer.from('draft') });
  await phone.getByRole('button', { name: '移除 local.txt' }).tap();
  const add = await phone.locator('#add').boundingBox();
  const cwd = await phone.locator('#cwd').boundingBox();
  assert.deepEqual(cwd, { ...add, x: add.x + add.width });
  await phone.tap('#cwd');
  assert.equal(await phone.inputValue('#panel input[aria-label="工作目录"]'),
    await phone.evaluate(() => (current || defaults).cwd));
  await phone.keyboard.press('Escape');
  await phone.waitForSelector('#panel', { state: 'hidden' });
  await phone.tap('#sidebar');
  await phone.locator('footer #theme').waitFor();
  assert.equal(await phone.locator('footer button:visible').count(), 2);
  assert.ok((await phone.locator('#theme').boundingBox()).x > (await phone.locator('#device').boundingBox()).x);
  await phone.tap('#theme');
  assert.equal(await phone.evaluate(() => document.documentElement.classList.contains('dark')), true);
  assert.ok(await phone.locator('#search').isHidden());
  await phone.fill('#filter', 'no match here');
  await phone.getByText('没有匹配的会话').waitFor();
  await phone.fill('#filter', '');
  const first = phone.locator('.session').first();
  assert.equal(await first.locator('button').count(), 1);
  await phone.waitForFunction(() => Math.abs($('history').getBoundingClientRect().left) < 1);
  const row = await first.boundingBox();
  await touch.send('Input.dispatchTouchEvent', {
    type: 'touchStart', touchPoints: [{ x: 90, y: row.y + row.height / 2 }],
  });
  await phone.waitForSelector('#panel.session-menu[open]');
  await touch.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  assert.deepEqual(await phone.locator('#details button').allTextContents(), ['重命名', '置顶', '派生新会话', '删除']);
  assert.equal(await phone.evaluate(() => String(getSelection())), '');
  assert.equal(await first.locator('span').first().evaluate(el => getComputedStyle(el).userSelect), 'none');
  assert.ok(await phone.locator('#history:not([inert])').isVisible());
  await phone.getByRole('button', { name: '重命名', exact: true }).tap();
  await phone.waitForSelector('.session #rename:focus');
  assert.equal(await phone.inputValue('#rename'), await first.locator('button').textContent());
  await phone.fill('#rename', '手机重命名');
  await phone.keyboard.press('Enter');
  await phone.getByRole('button', { name: '手机重命名', exact: true }).waitFor();
  await mac.waitForFunction(() => document.getElementById('title').textContent === '手机重命名');
  assert.ok(await phone.locator('#history:not([inert])').isVisible());
  await first.getByRole('button').click({ button: 'right' });
  await phone.getByRole('button', { name: '置顶', exact: true }).tap();
  await phone.waitForSelector('.session[data-pinned]');
  await first.getByRole('button').click({ button: 'right' });
  await phone.getByRole('button', { name: '取消置顶', exact: true }).tap();
  await phone.waitForSelector('.session[data-pinned]', { state: 'detached' });
  await phone.locator('.session button').first().click();
  await phone.waitForFunction(() => current && document.body.classList.contains('fold'));
  assert.equal(await phone.inputValue('#input'), '');
  await phone.tap('#sidebar');
  await phone.waitForFunction(() => ui.panel.allowOpen && sidebarPanel.opened);
  await phone.tap('.session.selected .session-more');
  await phone.waitForSelector('#panel.session-menu.selected[open]');
  await phone.keyboard.press('Escape');
  await phone.tap('#sidebar');
  await phone.waitForFunction(() => ui.panel.allowOpen && !sidebarPanel.opened);
  await phone.fill('#input', 'remote draft');
  await phone.evaluate(() => change(current, 'session/rename', { title: '共享对话' }));
  await mac.waitForFunction(() => document.getElementById('title').textContent === '共享对话');
  assert.equal(await mac.inputValue('#input'), 'Mac draft');
  await phone.click('#host');
  await phone.locator('.device-row').first().click();
  await phone.waitForFunction(() => !connecting && !devices.selected);
  assert.equal(await phone.inputValue('#input'), 'phone draft');
  assert.equal(await phone.getAttribute('#sidebar', 'aria-expanded'), 'false');
  // Switching from the sidebar keeps it open even when restoring an existing chat.
  await phone.tap('#sidebar');
  await phone.waitForFunction(() => ui.panel.allowOpen && sidebarPanel.opened);
  await phone.click('#device');
  await phone.locator('.device-row').nth(1).click();
  await phone.waitForFunction(() => current && current.title === '共享对话');
  assert.equal(await phone.inputValue('#input'), 'remote draft');
  assert.equal(await phone.getAttribute('#sidebar', 'aria-expanded'), 'true');
  await phone.tap('#sidebar');
  await phone.waitForFunction(() => ui.panel.allowOpen && !sidebarPanel.opened);
  await phone.click('#host');
  const deviceRows = phone.locator('.device-item');
  const deviceIds = () => deviceRows.evaluateAll(rows => rows.map(row => row.dataset.id));
  const [, remote] = await deviceIds();
  const settings = phone.getByRole('button', { name: '本机模型设置', exact: true });
  assert.equal(await settings.count(), 1);
  await settings.click();
  const key = phone.getByLabel('API Key', { exact: true });
  const base = phone.getByLabel('Base URL', { exact: true });
  assert.equal(await key.inputValue(), '');
  assert.match(await key.getAttribute('placeholder'), /^•+$/);
  await base.fill('https://other.example.org/v1/');
  assert.doesNotMatch(await key.getAttribute('placeholder'), /•/);
  await phone.getByText('测试连接', { exact: true }).click();
  await phone.getByText('认证失败，请检查 API Key').waitFor();
  await key.fill('test-only');
  await phone.getByText('测试连接', { exact: true }).click();
  await phone.getByText('连接成功', { exact: true }).waitFor();
  await phone.locator('.provider > button').first().click();
  await phone.locator('.provider-list').getByText('DeepSeek V4 Pro').click();
  await phone.getByRole('button', { name: '保存本机模型设置' }).click();
  await deviceRows.first().waitFor();
  assert.deepEqual(await phone.evaluate(() => window.savedProvider), {
    base_url: 'https://other.example.org/v1', api_key: 'test-only', model: 'deepseek-v4-pro',
  });
  assert.equal(await phone.evaluate(() => initialized.get('').defaults.model), 'deepseek-v4-pro');
  assert.equal(await phone.evaluate(() => devices.selected), remote);
  assert.notEqual(await phone.evaluate(() => defaults.model), 'deepseek-v4-pro');
  assert.equal(await phone.inputValue('#input'), 'remote draft');
  assert.equal(await phone.evaluate(() => JSON.stringify(localStorage).includes('test-only')), false);
  const handle = deviceRows.nth(1).locator('.icon');
  await handle.waitFor();
  await phone.evaluate(() => Promise.all($('panel').getAnimations().map(a => a.finished)));
  const grip = await handle.boundingBox();
  const point = { x: grip.x + grip.width / 2, y: grip.y + grip.height / 2 };
  const finger = (type, coord) => touch.send('Input.dispatchTouchEvent', {
    type, touchPoints: coord ? [coord] : [],
  });
  await finger('touchStart', point);
  await finger('touchMove', { x: point.x, y: point.y - grip.height });
  await phone.waitForFunction(() => document.querySelector('.sorting')?.style.transform.includes('-'));
  await phone.evaluate(async () => {
    const state = await rpc('device/list');
    window.events.onmessage({ method: 'device/changed', params: state });
  });
  assert.equal(await phone.locator('.sorting').count(), 1);
  await finger('touchEnd');
  assert.deepEqual(await deviceIds(), [remote, '']);
  assert.equal(await deviceRows.nth(1).locator('small').innerText(), '本机');
  await phone.keyboard.press('Escape');
  await phone.waitForSelector('#panel', { state: 'hidden' });
  await phone.tap('#host');
  assert.deepEqual(await deviceIds(), [remote, '']);
  async function holdDevice(row) {
    await phone.evaluate(() => Promise.all($('panel').getAnimations().map(a => a.finished)));
    const item = await row.boundingBox();
    await finger('touchStart', { x: 95, y: item.y + item.height / 2 });
    await phone.waitForSelector('#device-menu.modal-in');
    assert.ok(await phone.locator('#panel.sheet-modal').isVisible());
    await finger('touchEnd');
    assert.deepEqual(await row.boundingBox(), item);
  }
  await holdDevice(deviceRows.first());
  await phone.keyboard.press('Escape');
  assert.deepEqual(await deviceIds(), [remote, '']);
  assert.equal(await phone.evaluate(() => devices.selected), remote);
  // Simulate connection notifications without replacing the real test socket.
  // The same RPC connection cannot be initialized twice.
  await phone.evaluate(() => {
    const live = send, result = initialized.get(devices.selected);
    send = (message, device) => {
      if (message.method !== 'initialize' || !device) return live(message, device);
      send = live;
      receive({ id: message.id, result }, device);
    };
  });
  for (const connecting of [false, true]) {
    await phone.evaluate(async connecting => {
      const params = await rpc('device/list');
      Object.assign(params.devices[0], { online: false, connecting, generation: null });
      window.events.onmessage({ method: 'device/changed', params });
    }, connecting);
    const footer = phone.locator('#device .device-status');
    const header = phone.locator('#host .device-status');
    assert.equal(await header.locator('.spinner').isVisible(), connecting);
    assert.equal(await header.evaluate(el => getComputedStyle(el, '::after').content !== 'none'), !connecting);
    assert.equal(await phone.textContent('#host'), await phone.textContent('#device'));
    assert.equal(await phone.getAttribute('#host', 'aria-label'), await phone.getAttribute('#device', 'aria-label'));
    assert.equal(await footer.locator('.spinner').count(), Number(connecting));
    assert.equal(await footer.evaluate(el => el.outerHTML),
      await deviceRows.first().locator('.device-status').evaluate(el => el.outerHTML));
    assert.match(await phone.locator('#device').getAttribute('aria-label'), connecting ? /连接中/ : /离线/);
  }
  await phone.evaluate(async () => {
    window.events.onmessage({ method: 'device/changed', params: await rpc('device/list') });
  });
  await phone.waitForFunction(() => !connecting && current && !!document.querySelector('#device .online'));
  assert.equal(await phone.getAttribute('#sidebar', 'aria-expanded'), 'false');
  assert.ok(await phone.isVisible('#host .device-status.online'));
  await holdDevice(deviceRows.first());
  await phone.getByRole('button', { name: '删除设备' }).tap();
  await phone.waitForFunction(
    () => !connecting && !devices.selected && document.querySelectorAll('.device-row').length === 1,
  );
  assert.deepEqual(await deviceIds(), ['']);
  assert.equal(await phone.inputValue('#input'), 'phone draft');
  await phone.evaluate(() => {
    const devices = [
      { id: 'waiting', name: 'Remote', connecting: true },
      { id: 'away', name: 'Offline' },
    ];
    window.events.onmessage({ method: 'device/changed', params: { name: 'iPhone', devices } });
  });
  assert.equal(await deviceRows.nth(1).locator('.spinner').count(), 1);
  const away = phone.getByRole('button', { name: 'Offline，离线' });
  await holdDevice(away);
  assert.equal(await phone.locator('#device-menu small').innerText(), 'Offline');
  await phone.keyboard.press('Escape');
  await codeButton(phone).tap();
  await phone.waitForSelector('.pair-code');
  assert.equal(await phone.locator('.device-content').evaluate(el => getComputedStyle(el).animationName),
    'ios-page-next-to-current');
  assert.match((await phone.innerText('.pair-code')).trim(), /^\d{3} \d{3}$/);
  assert.equal(await phone.innerText('.invitation small'), 'PIN 仅限同一局域网');
  const localQR = phone.locator('.invitation canvas');
  const digits = phone.locator('.pair-code');
  const arc = phone.locator('.pair-code circle:last-child');
  await phone.locator('.device-content').evaluate(el => Promise.all(el.getAnimations().map(a => a.finished)));
  const qrBounds = await localQR.boundingBox();
  const pinBounds = await digits.boundingBox();
  assert.equal(Math.round(qrBounds.width), 212);
  assert.ok(Math.abs(qrBounds.x + qrBounds.width / 2 - pinBounds.x - pinBounds.width / 2) < 1);
  assert.ok((await arc.boundingBox()).x > pinBounds.x + pinBounds.width);
  // Simulate returning from the background halfway through and after expiry.
  const oldQR = await localQR.elementHandle();
  await phone.evaluate(() => {
    const now = Date.now();
    Date.now = () => now + 60000;
    document.dispatchEvent(new Event('visibilitychange'));
  });
  assert.ok(Math.abs(Number(await arc.getAttribute('stroke-dashoffset')) - 50) < 2);
  await phone.evaluate(() => {
    const now = Date.now();
    Date.now = () => now + 61000;
    document.dispatchEvent(new Event('visibilitychange'));
  });
  await oldQR.waitForElementState('hidden');
  await localQR.waitFor();
  assert.ok(Number(await arc.getAttribute('stroke-dashoffset')) < 2);
  assert.equal(await phone.locator('.invitation canvas').count(), 1);
  await back(phone).tap();
  assert.equal(await phone.locator('.device-content').evaluate(el => getComputedStyle(el).animationName),
    'ios-page-previous-to-current');
  await pairButton(phone).waitFor();
  await phone.locator('.device-row').first().waitFor();
  assert.equal(await phone.locator('.device-tabs').count(), 0);
  await mac.click('#device');
  await mac.getByText('添加设备…').click();
  await mac.getByRole('button', { name: 'SSH', exact: true }).click();
  await mac.selectOption('select', 'password');
  assert.ok(await mac.getByLabel('密码', { exact: true }).isVisible());
  assert.ok(await mac.locator('.device-content input[type=file]').isHidden());
  assert.deepEqual(errors, []);
});
