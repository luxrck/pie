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
  'session history, table layout and streaming scroll position',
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
    function delta(data, finish_reason = null) {
      stream.write(
        'data: ' + JSON.stringify({ choices: [{ delta: data, finish_reason }] }) + '\n\n',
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
    delta({ content: ' last' }, 'stop');
    stream.end('data: [DONE]\n\n');
    await page.waitForSelector('#feed article:has-text("last")');
    assert.equal(
      await page
        .locator('#feed details')
        .last()
        .evaluate((d) => d.open && d.querySelector('pre').scrollTop),
      100,
    );
  },
);
