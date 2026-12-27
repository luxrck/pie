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
        { type: 'session', format: 3, id, timestamp, cwd: root },
        { type: 'message', id: 'u', timestamp, message: { role: 'user', content: id } },
        {
          type: 'message',
          id: 'a',
          parent_id: 'u',
          timestamp,
          message: {
            role: 'assistant',
            reasoning_content: reasoning,
            thought_ms: 1234,
            content: '| A | B |\n|---|---|\n| left \\| right | ok | extra |',
          },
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
    const model = http.createServer((req, res) => {
      if (req.method === 'GET') return res.end('{"data":[]}');
      req.resume();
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
        { type: 'session', format: 3, id: name, timestamp, cwd: root },
        ...messages.map((message, i) => ({
          type: 'message',
          id: String(i + 1),
          parent_id: i ? String(i) : undefined,
          timestamp,
          message,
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
    const query = page.locator('.task-query input');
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

    // 点顶部标题弹出子任务搜索：列出本会话的全部子任务，按名字筛选，回车就切过去。
    await page.click('#title');
    await page.waitForSelector('#panel .search-results button');
    // 弹框和输入框同宽对齐。
    const aligned = await page.evaluate(async () => {
      const panel = document.getElementById('panel');
      await Promise.all(panel.getAnimations().map((a) => a.finished));
      const rect = (el) => el.getBoundingClientRect();
      const [p, c] = [rect(panel), rect(document.getElementById('composer'))];
      return [p.left, p.width, c.left, c.width].map(Math.round);
    });
    assert.deepEqual(aligned.slice(0, 2), aligned.slice(2), '弹框与输入框未对齐');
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
    await page.waitForSelector('#context:not(.warning) circle[stroke-dashoffset="100"]');
    assert.match(await page.getAttribute('#context', 'title'), /暂无上报/);
  },
);
