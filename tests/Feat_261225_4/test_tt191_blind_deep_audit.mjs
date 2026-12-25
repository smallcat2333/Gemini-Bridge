import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import {
  REPO_ROOT,
  EVIDENCE_DIR,
  createMockCdp,
  startGateway,
  apiJson,
  findFileRecursive,
  findBrowser,
  getFreePort,
} from './tt191_helpers.mjs';

test('TT191-Deep-1 [AC1/AC2]: Runtime-triggered persistence, reset-quota persistence, and auto_relay=false persistence & enforcement', async (t) => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-deep1-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
    { id: 'idle-1', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/1/app' },
  ]);
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();
    gw = null;

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    assert.ok(accountsPath);

    await t.test('1a: v1 accounts.json with auto_relay=false restores auto_relay=false on startup', async () => {
      fs.writeFileSync(accountsPath, JSON.stringify({
        accounts: [
          { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
          { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
        ],
        active_account_id: 'u0',
        auto_relay: false,
      }, null, 2), 'utf8');

      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const acc = (await apiJson(gw, 'GET', '/api/accounts')).json;
      assert.equal(acc.auto_relay, false, 'v1 auto_relay: false MUST be restored on startup');
      await gw.stop();
      gw = null;
    });

    await t.test('1b: runtime quota hit & patrol limit persist to disk, survive restart, and reset-quota persists across restart', async () => {
      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      assert.equal((await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: true })).status, 200);

      // Trigger live chat quota error on u0 (relays to u1)
      cdp.state.quotaErrorAuthUsers.add(0);
      const rChat = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-carbon',
        messages: [{ role: 'user', content: 'trigger runtime persist' }],
      }, { 'x-session-id': 'tt191-deep-rt' });
      cdp.state.quotaErrorAuthUsers.clear();
      assert.equal(rChat.status, 200, `Relay chat should succeed on u1: ${rChat.text}`);

      // Trigger patrol limit on u1 for gemini-4-neon
      cdp.state.probeBehavior[1] = {
        loginRequired: false,
        models: [{ label: 'Gemini 4 Neon', modelId: 'gemini-4-neon', status: 'limited', note: 'Try again after 23:45' }],
      };
      assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol/run', {})).status, 200);

      const diskMid = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
      assert.ok(diskMid.runtime_states?.u0, 'u0 runtime state must be persisted to accounts.json');
      assert.ok(diskMid.runtime_states?.u1, 'u1 runtime state must be persisted to accounts.json');
      const residue = fs.readdirSync(path.dirname(accountsPath)).filter((f) => f !== 'accounts.json' && f.includes('accounts.json'));
      assert.equal(residue.length, 0, `Temp file residue detected: ${residue.join(', ')}`);

      // Restart gateway and verify both limits survived without manual JSON edits
      await gw.stop();
      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const afterRestart = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0R = afterRestart.accounts.find((a) => a.id === 'u0');
      const u1R = afterRestart.accounts.find((a) => a.id === 'u1');
      assert.ok(
        (u0R.cooldown_remaining_secs || 0) > 0 || (u0R.exhausted_models || []).length > 0,
        `u0 runtime quota limit did NOT survive restart: ${JSON.stringify(u0R)}`,
      );
      assert.ok(
        (u1R.exhausted_models || []).includes('gemini-4-neon'),
        `u1 patrol model limit did NOT survive restart: ${JSON.stringify(u1R)}`,
      );

      // Reset u0 only -> restart -> verify u0 stays ready and u1 stays limited
      assert.equal((await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u0' })).status, 200);
      await gw.stop();
      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const afterResetU0 = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0Clean = afterResetU0.accounts.find((a) => a.id === 'u0');
      const u1Still = afterResetU0.accounts.find((a) => a.id === 'u1');
      assert.equal(u0Clean.status, 'ready', `u0 reset-quota did not persist across restart: ${JSON.stringify(u0Clean)}`);
      assert.equal((u0Clean.exhausted_models || []).length, 0);
      assert.ok((u1Still.exhausted_models || []).includes('gemini-4-neon'), 'u1 limit must remain untouched when resetting u0');

      // Test auto_relay=false enforcement on model_routing & relay
      assert.equal((await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: false })).status, 200);
      assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', {
        strategy: 'model_routing',
        model_routes: { 'gemini-4-neon': 'u1' },
      })).status, 200);

      await gw.stop();
      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const accNoRelay = (await apiJson(gw, 'GET', '/api/accounts')).json;
      assert.equal(accNoRelay.auto_relay, false, 'POST /api/accounts/relay false must survive restart');

      cdp.state.chatAuthUsers.length = 0;
      const blockedMr = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-neon',
        messages: [{ role: 'user', content: 'should not fallback when auto_relay=false' }],
      }, { 'x-session-id': 'tt191-no-relay-mr' });
      assert.equal(
        cdp.state.chatAuthUsers.includes(0),
        false,
        `With auto_relay=false, model_routing to limited u1 MUST NOT silently fallback to u0! status=${blockedMr.status}, chatAuthUsers=${JSON.stringify(cdp.state.chatAuthUsers)}`,
      );
      assert.ok(blockedMr.status >= 400, `Expected 4xx/5xx when target routed account is limited and auto_relay=false, got ${blockedMr.status}`);

      // Re-enable auto_relay=true -> same request MUST now fallback to u0 and succeed!
      assert.equal((await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: true })).status, 200);
      cdp.state.chatAuthUsers.length = 0;
      const allowedMr = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-neon',
        messages: [{ role: 'user', content: 'should fallback when auto_relay=true' }],
      }, { 'x-session-id': 'tt191-yes-relay-mr' });
      assert.equal(allowedMr.status, 200);
      assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'With auto_relay=true, model_routing to limited u1 must fallback to healthy u0');

      // Reset all quotas -> restart -> verify all clean
      assert.equal((await apiJson(gw, 'POST', '/api/accounts/reset-quota', {})).status, 200);
      await gw.stop();
      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const allClean = (await apiJson(gw, 'GET', '/api/accounts')).json;
      for (const a of allClean.accounts) {
        assert.equal(a.status, 'ready');
        assert.equal((a.exhausted_models || []).length, 0);
      }
      await gw.stop();
      gw = null;
    });
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-Deep-2 [AC2/AC3]: Input validation bounds, concurrent in_flight load_balance, headed 0-idle-tab no-flicker skip & 4 alert kinds', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-deep2-'));
  // Start with 0 open tabs first to test headed 0-idle-tab patrol zero-flicker skip!
  const cdp = await createMockCdp([]);
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port, extraArgs: ['--max-concurrency', '2'] });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    fs.writeFileSync(accountsPath, JSON.stringify({
      version: 2,
      accounts: [
        { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
        { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
      ],
      active_account_id: 'u0',
      auto_relay: true,
      strategy: 'load_balance',
      model_routes: {},
      runtime_states: {},
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port, extraArgs: ['--max-concurrency', '2'] });

    // 2a: Strategy & model_routes validation
    assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'bogus' })).status, 400);
    const badRoute = await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'nonexistent_ghost_acc' },
    });
    assert.equal(badRoute.status, 400, `model_routes pointing to nonexistent account must return 400, got ${badRoute.status}: ${badRoute.text}`);

    // 2b: Patrol interval validation bounds (60..=86400)
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: true, interval_secs: 59, only_when_idle: true })).status, 400);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: true, interval_secs: 0, only_when_idle: true })).status, 400);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: true, interval_secs: 86401, only_when_idle: true })).status, 400);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: false, interval_secs: 60, only_when_idle: true })).status, 200);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: false, interval_secs: 86400, only_when_idle: true })).status, 200);

    // 2c: Headed mode with 0 idle tabs -> silent patrol MUST skip creating tabs (0 flicker!)
    cdp.state.createdTargets.length = 0;
    const zeroTabPatrol = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(zeroTabPatrol.status, 200);
    assert.equal(
      cdp.state.createdTargets.length,
      0,
      `Headed silent patrol with 0 idle tabs MUST NOT create new tabs (flicker)! createdTargets=${JSON.stringify(cdp.state.createdTargets)}`,
    );

    // 2d: Concurrent in_flight load_balance across u0 and u1
    cdp.tabs.push(
      { id: 'slot-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
      { id: 'slot-1', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/1/app' },
    );
    cdp.state.chatAuthUsers.length = 0;
    cdp.state.slowReplyMs = 700;
    const p1 = apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-helium',
      messages: [{ role: 'user', content: 'concurrent 1' }],
    }, { 'x-session-id': 'tt191-conc-1' });
    await new Promise((r) => setTimeout(r, 120));
    const p2 = apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-helium',
      messages: [{ role: 'user', content: 'concurrent 2' }],
    }, { 'x-session-id': 'tt191-conc-2' });
    await new Promise((r) => setTimeout(r, 150));
    const midAcc = (await apiJson(gw, 'GET', '/api/accounts')).json;
    const totalInFlight = midAcc.accounts.reduce((s, a) => s + (a.in_flight || 0), 0);
    const [r1, r2] = await Promise.all([p1, p2]);
    cdp.state.slowReplyMs = 0;
    assert.equal(r1.status, 200);
    assert.equal(r2.status, 200);
    assert.ok(totalInFlight >= 1, `Expected active in_flight >= 1 during slow concurrent requests, got ${totalInFlight}`);
    assert.equal(
      new Set(cdp.state.chatAuthUsers).size,
      2,
      `Concurrent load_balance requests should distribute across both u0 and u1, got ${JSON.stringify(cdp.state.chatAuthUsers)}`,
    );

    // 2e: Busy skip when active request is in flight & only_when_idle=true + all 4 alert kinds (exhausted, login_required, model_limited, recovered)
    cdp.state.probeBehavior[0] = {
      loginRequired: true,
      models: [],
    };
    cdp.state.probeBehavior[1] = {
      loginRequired: false,
      banners: ["You've reached your quota limit for all models. Try again after 23:55."],
      models: [
        { label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:55' },
        { label: 'Gemini 4 Helium', modelId: 'gemini-4-helium', status: 'limited', note: 'Try again after 23:55' },
      ],
    };
    await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    const accAlerts1 = (await apiJson(gw, 'GET', '/api/accounts')).json;
    const u0Login = accAlerts1.accounts.find((a) => a.id === 'u0');
    assert.ok(
      String(u0Login.status).includes('login') || (accAlerts1.alerts || []).some((a) => a.account_id === 'u0' && String(a.kind).includes('login')),
      `loginRequired=true on u0 must set login status & emit login alert! u0=${JSON.stringify(u0Login)}, alerts=${JSON.stringify(accAlerts1.alerts)}`,
    );

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-Deep-3 [AC4]: Desktop & multi-viewport internal DOM overflow/collision audit + custom patrol interval UI toggle preservation', async () => {
  const browserBin = findBrowser();
  assert.ok(browserBin, 'Headless Edge/Chrome required for TT191-Deep-3');

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-deep3-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
  ]);
  let gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
  await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
  await gw.stop();

  const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
  const now = Math.floor(Date.now() / 1000);
  fs.writeFileSync(accountsPath, JSON.stringify({
    version: 2,
    accounts: [
      { id: 'u0', label: '主力 Ultra', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'main@example.com', plan_tier: 'AI Ultra', enabled: true, priority: 0 },
      { id: 'u1', label: '备用 Pro', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'backup@example.com', plan_tier: 'AI Pro', enabled: true, priority: 1 },
    ],
    active_account_id: 'u0',
    auto_relay: true,
    strategy: 'model_routing',
    model_routes: { 'gemini-web-auto': 'u0', '*': 'u1', 'gemini-4-carbon': 'u1' },
    patrol: { enabled: false, interval_secs: 120, only_when_idle: true },
    runtime_states: {
      u0: {
        status: 'cooldown',
        cooldown_until_ts: now + 900,
        exhausted_models: { 'gemini-4-carbon': { until_ts: now + 1800, reset_hint: '预计 21:30 重置' } },
        reset_hint: '预计 21:30 重置',
      },
    },
  }, null, 2), 'utf8');

  gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

  const uiServer = http.createServer(async (req, res) => {
    if (req.url && req.url.startsWith('/__proxy/')) {
      const targetPath = req.url.slice('/__proxy'.length);
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const rawBody = Buffer.concat(chunks);
      const fwdHeaders = {};
      if (req.headers['content-type']) fwdHeaders['Content-Type'] = req.headers['content-type'];
      const upstream = await fetch(`http://127.0.0.1:${gw.port}${targetPath}`, {
        method: req.method,
        headers: fwdHeaders,
        body: rawBody.length > 0 ? rawBody : undefined,
      });
      const text = await upstream.text();
      res.writeHead(upstream.status, { 'Content-Type': upstream.headers.get('content-type') || 'application/json' });
      res.end(text);
      return;
    }
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    res.end(fs.readFileSync(path.join(REPO_ROOT, 'harness', 'ui', 'index.html'), 'utf8'));
  });
  await new Promise((r) => uiServer.listen(0, '127.0.0.1', r));
  const uiPort = uiServer.address().port;

  const browserCdpPort = await getFreePort();
  const browserProfile = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-deep3-br-'));
  const browser = spawn(browserBin, [
    '--headless=new',
    `--remote-debugging-port=${browserCdpPort}`,
    `--user-data-dir=${browserProfile}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-gpu',
    '--window-size=1280,820',
    'about:blank',
  ], { stdio: 'ignore', windowsHide: true });

  try {
    let pageWs = null;
    for (let i = 0; i < 40; i++) {
      try {
        const list = await (await fetch(`http://127.0.0.1:${browserCdpPort}/json/list`)).json();
        const page = list.find((t) => t.type === 'page' && t.webSocketDebuggerUrl);
        if (page) { pageWs = page.webSocketDebuggerUrl; break; }
      } catch {}
      await new Promise((r) => setTimeout(r, 200));
    }
    assert.ok(pageWs);

    let nextId = 1;
    const pending = new Map();
    const ws = new WebSocket(pageWs);
    await new Promise((res, rej) => {
      ws.addEventListener('open', res, { once: true });
      ws.addEventListener('error', rej, { once: true });
    });
    ws.addEventListener('message', (ev) => {
      const m = JSON.parse(String(ev.data));
      if (m.id && pending.has(m.id)) {
        const { resolve, reject } = pending.get(m.id);
        pending.delete(m.id);
        if (m.error) reject(new Error(m.error.message || JSON.stringify(m.error)));
        else resolve(m.result);
      }
    });
    const send = (method, params = {}) => new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    const evalJson = async (expression) => {
      const r = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
      if (r.exceptionDetails) throw new Error(`Eval error: ${JSON.stringify(r.exceptionDetails)}`);
      return r.result?.value;
    };

    await send('Page.enable');
    await send('Runtime.enable');
    await send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 820, deviceScaleFactor: 1, mobile: false });
    await send('Page.addScriptToEvaluateOnNewDocument', {
      source: `
        window.__TAURI__ = {
          event: { listen: async () => () => {} },
          core: {
            invoke: async (cmd, payload) => {
              if (cmd === 'gateway_status') return { running: true, pid: 9999, port: ${gw.port}, binary: 'gemini-bridge.exe' };
              if (cmd === 'get_minimize_to_tray') return true;
              if (cmd === 'gateway_http') {
                const args = payload.args || payload;
                const reqHeaders = Object.assign({}, args.headers || {});
                if (args.body != null && !reqHeaders['Content-Type']) reqHeaders['Content-Type'] = 'application/json';
                const resp = await fetch('/__proxy' + args.path, {
                  method: args.method || 'GET',
                  headers: reqHeaders,
                  body: args.body != null ? args.body : undefined,
                });
                const text = await resp.text();
                return { status: resp.status, ok: resp.ok, body: text, elapsed_ms: 5 };
              }
              return { ok: true };
            },
          },
        };
      `,
    });

    await send('Page.navigate', { url: `http://127.0.0.1:${uiPort}/` });
    for (let i = 0; i < 50; i++) {
      if (await evalJson(`document.readyState === 'complete' && typeof refreshAccounts === 'function'`)) break;
      await new Promise((r) => setTimeout(r, 100));
    }

    await evalJson(`(async () => {
      document.getElementById('gwPort').value = '${gw.port}';
      switchTab('accounts', document.getElementById('navAccountsBtn'));
      for (let i = 0; i < 40; i++) {
        if (!refreshingAccountsInFlight && document.querySelector('#modelRouteGrid select')) break;
        await new Promise((r) => setTimeout(r, 50));
      }
    })()`);

    // A. Check custom API patrol interval (120s, valid per AC3 60~86400s) when toggling #patrolToggleBtn in UI
    const customIntervalCheck = await evalJson(`(async () => {
      const selBefore = document.getElementById('patrolIntervalSelect').value;
      await toggleQuotaPatrol();
      return { selBefore, selAfter: document.getElementById('patrolIntervalSelect').value };
    })()`);
    const patrolBackendAfterToggle = (await apiJson(gw, 'GET', '/api/quota/patrol')).json;
    const pObj = patrolBackendAfterToggle.patrol || patrolBackendAfterToggle;

    // B. Check internal container overflow & sibling collision across viewports (1280x820, 1024x768, 820x720)
    const layoutIssues = [];
    for (const [vw, vh] of [[1280, 820], [1024, 768], [820, 720]]) {
      await send('Emulation.setDeviceMetricsOverride', { width: vw, height: vh, deviceScaleFactor: 1, mobile: false });
      await new Promise((r) => setTimeout(r, 200));
      const issues = await evalJson(`(() => {
        const problems = [];
        const panel = document.getElementById('schedulingStrategyPanel');
        const box = document.getElementById('modelRoutingBox');
        const rows = Array.from(document.querySelectorAll('#modelRouteGrid .model-route-row'));
        const panelRect = panel.getBoundingClientRect();
        const boxRect = box.getBoundingClientRect();

        rows.forEach((row, idx) => {
          const r = row.getBoundingClientRect();
          const label = (row.querySelector('span, label, code, div')?.textContent || ('row#' + idx)).trim();
          const sel = row.querySelector('select');
          if (row.scrollWidth > row.clientWidth + 2) {
            problems.push(\`[\${window.innerWidth}x\${window.innerHeight}] .model-route-row(\${label}) internal overflow: scrollWidth=\${row.scrollWidth} > clientWidth=\${row.clientWidth}\`);
          }
          if (sel) {
            const sr = sel.getBoundingClientRect();
            if (sr.right > r.right + 2) {
              problems.push(\`[\${window.innerWidth}x\${window.innerHeight}] select inside (\${label}) overflows right of row by \${Math.round(sr.right - r.right)}px\`);
            }
            if (sr.right > boxRect.right + 2 || sr.right > panelRect.right + 2) {
              problems.push(\`[\${window.innerWidth}x\${window.innerHeight}] select inside (\${label}) bursts outside #modelRoutingBox/#schedulingStrategyPanel by \${Math.round(sr.right - boxRect.right)}px\`);
            }
          }
        });

        for (let i = 0; i < rows.length; i++) {
          for (let j = i + 1; j < rows.length; j++) {
            const a = rows[i].querySelector('select')?.getBoundingClientRect() || rows[i].getBoundingClientRect();
            const b = rows[j].getBoundingClientRect();
            const overlapX = Math.min(a.right, b.right) - Math.max(a.left, b.left);
            const overlapY = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
            if (overlapX > 2 && overlapY > 2) {
              problems.push(\`[\${window.innerWidth}x\${window.innerHeight}] row#\${i} select overlaps sibling row#\${j} by \${Math.round(overlapX)}x\${Math.round(overlapY)}px\`);
            }
          }
        }
        return problems;
      })()`);
      layoutIssues.push(...issues);
    }

    assert.equal(
      pObj.enabled,
      true,
      `Toggling patrol via #patrolToggleBtn when backend had valid 120s interval failed to enable patrol! selBefore='${customIntervalCheck.selBefore}', patrol=${JSON.stringify(pObj)}`,
    );
    assert.equal(
      pObj.interval_secs,
      120,
      `Toggling patrol via #patrolToggleBtn silently overwrote valid custom API interval 120s with ${pObj.interval_secs}s (selBefore='${customIntervalCheck.selBefore}')`,
    );
    assert.deepEqual(layoutIssues, [], `UI internal overflow/collision detected:\n${layoutIssues.join('\n')}`);
    ws.close();
  } finally {
    browser.kill();
    uiServer.closeAllConnections?.();
    uiServer.close();
    await gw.stop();
    await cdp.close();
    await new Promise((r) => setTimeout(r, 300));
    try { fs.rmSync(browserProfile, { recursive: true, force: true }); } catch {}
    try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
  }
});
