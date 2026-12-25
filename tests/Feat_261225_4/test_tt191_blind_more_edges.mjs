import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import {
  REPO_ROOT,
  resolveGatewayBinary,
  createMockCdp,
  startGateway,
  apiJson,
  findFileRecursive,
  findBrowser,
  getFreePort,
} from './tt191_helpers.mjs';

test('TT191-Edge-1 [AC3]: Pre-existing exhausted model hit by same-report [limited, available] vs [limited, unknown]', async (t) => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-edge1-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
    { id: 'idle-1', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/1/app' },
  ]);
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    const now = Math.floor(Date.now() / 1000);
    fs.writeFileSync(accountsPath, JSON.stringify({
      version: 2,
      accounts: [
        { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
        { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
      ],
      active_account_id: 'u0',
      auto_relay: true,
      strategy: 'relay',
      model_routes: {},
      runtime_states: {
        u0: {
          status: 'cooldown',
          cooldown_until_ts: null,
          exhausted_models: { 'gemini-4-carbon': { until_ts: now + 3600, reset_hint: '预计 23:00 重置' } },
          reset_hint: '预计 23:00 重置',
        },
        u1: {
          status: 'cooldown',
          cooldown_until_ts: null,
          exhausted_models: { 'gemini-4-carbon': { until_ts: now + 3600, reset_hint: '预计 23:00 重置' } },
          reset_hint: '预计 23:00 重置',
        },
      },
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    await t.test('1a: [limited, unknown] for same model_id keeps pre-existing exhausted model intact', async () => {
      cdp.state.probeBehavior[1] = {
        loginRequired: false,
        models: [
          { label: 'Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:00' },
          { label: 'Coding', modelId: 'gemini-4-carbon', status: 'unknown', note: null },
        ],
      };
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [
          { label: 'Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:00' },
        ],
      };
      await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      const acc = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u1 = acc.accounts.find((a) => a.id === 'u1');
      assert.ok((u1.exhausted_models || []).includes('gemini-4-carbon'), `[limited, unknown] must keep gemini-4-carbon limited: ${JSON.stringify(u1)}`);
    });

    await t.test('1b: [limited, available] on pre-existing exhausted u0 must NOT clear active limit or emit false recovered alert', async () => {
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [
          { label: 'Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:00' },
          { label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'available', note: null },
        ],
      };
      await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      const acc = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0 = acc.accounts.find((a) => a.id === 'u0');
      const fakeRecovered = (acc.alerts || []).filter(
        (a) => a.account_id === 'u0' && (String(a.kind).includes('recover') || String(a.message).includes('恢复')),
      );
      assert.ok(
        (u0.exhausted_models || []).includes('gemini-4-carbon') && fakeRecovered.length === 0,
        `Pre-existing exhausted u0 probed with [limited, available] lost limit or emitted false recovery! exhausted_models=${JSON.stringify(u0.exhausted_models)}, status=${u0.status}, fakeRecovered=${JSON.stringify(fakeRecovered)}`,
      );
    });

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-Edge-2 [AC2/AC5]: Strategy round-trip preserves model_routes & all-accounts-exhausted cleans up in_flight RAII', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-edge2-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    const now = Math.floor(Date.now() / 1000);
    fs.writeFileSync(accountsPath, JSON.stringify({
      version: 2,
      accounts: [
        { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
        { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
      ],
      active_account_id: 'u0',
      auto_relay: true,
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'u1', 'gemini-web-auto': 'u0', '*': 'u1' },
      runtime_states: {},
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    // Switch model_routing -> load_balance -> restart -> model_routing (without re-sending model_routes)
    assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'load_balance' })).status, 200);
    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'model_routing' })).status, 200);
    const stratAfterRoundTrip = (await apiJson(gw, 'GET', '/api/accounts/strategy')).json;
    assert.equal(stratAfterRoundTrip.strategy, 'model_routing');
    assert.equal(stratAfterRoundTrip.model_routes['gemini-4-carbon'], 'u1', 'model_routes must survive strategy switch round-trip');
    assert.equal(stratAfterRoundTrip.model_routes['gemini-web-auto'], 'u0');
    assert.equal(stratAfterRoundTrip.model_routes['*'], 'u1');

    // Mark BOTH u0 and u1 in cooldown -> requests on OpenAI & Anthropic must fail cleanly and leave in_flight == 0
    await gw.stop();
    const disk = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
    disk.runtime_states = {
      u0: { status: 'cooldown', cooldown_until_ts: now + 3600, exhausted_models: {} },
      u1: { status: 'cooldown', cooldown_until_ts: now + 3600, exhausted_models: {} },
    };
    fs.writeFileSync(accountsPath, JSON.stringify(disk, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const errOai = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'all exhausted' }],
    });
    assert.ok(errOai.status >= 400 && errOai.status < 600, `Expected error status when all accounts in cooldown, got ${errOai.status}`);

    const errAnth = await apiJson(gw, 'POST', '/v1/messages', {
      model: 'gemini-4-carbon',
      max_tokens: 64,
      messages: [{ role: 'user', content: 'all exhausted' }],
    }, { 'anthropic-version': '2023-06-01' });
    assert.ok(errAnth.status >= 400 && errAnth.status < 600, `Expected error status on /v1/messages when all accounts in cooldown, got ${errAnth.status}`);

    const postErrAcc = (await apiJson(gw, 'GET', '/api/accounts')).json;
    for (const a of postErrAcc.accounts) {
      assert.equal(a.in_flight, 0, `in_flight leaked on error path for ${a.id}: ${a.in_flight}`);
    }

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-Edge-3 [AC4]: UI dirty modelRoutesDirty + deleteAccount(u1) + saveModelRoutes() workflow on Real Gateway', async () => {
  const browserBin = findBrowser();
  if (!browserBin) return;

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-edge3-'));
  const cdp = await createMockCdp();
  let gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
  await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
  await gw.stop();

  const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
  fs.writeFileSync(accountsPath, JSON.stringify({
    version: 2,
    accounts: [
      { id: 'u0', label: '主号', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'u0@test.com', enabled: true, priority: 0 },
      { id: 'u1', label: '待删备号', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'u1@test.com', enabled: true, priority: 1 },
    ],
    active_account_id: 'u0',
    auto_relay: true,
    strategy: 'model_routing',
    model_routes: { 'gemini-4-carbon': 'u1' },
    runtime_states: {},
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
  const browserProfile = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-edge3-br-'));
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

    const res = await evalJson(`(async () => {
      document.getElementById('gwPort').value = '${gw.port}';
      switchTab('accounts', document.getElementById('navAccountsBtn'));
      for (let i = 0; i < 40; i++) {
        if (!refreshingAccountsInFlight && document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]')) break;
        await new Promise((r) => setTimeout(r, 50));
      }

      // 1. User modifies gemini-4-neon -> u0 (form becomes dirty!)
      const neonSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]');
      neonSel.value = 'u0';
      neonSel.dispatchEvent(new Event('change', { bubbles: true }));
      neonSel.blur();

      // 2. Before saving routes, user deletes u1 (which was previously bound to gemini-4-carbon)
      await deleteAccount('u1');
      for (let i = 0; i < 20; i++) {
        if (!refreshingAccountsInFlight) break;
        await new Promise((r) => setTimeout(r, 50));
      }

      // 3. Now user clicks Save Model Routes
      await saveModelRoutes();
      const saveBtnText = document.getElementById('saveModelRoutesBtn').textContent;
      const stillHasDeletedOption = Array.from(
        document.querySelectorAll('#modelRouteGrid select option'),
      ).some((o) => o.value === 'u1');
      return { saveBtnText, stillHasDeletedOption };
    })()`);

    const stratBackend = (await apiJson(gw, 'GET', '/api/accounts/strategy')).json;
    assert.equal(
      stratBackend.model_routes['gemini-4-neon'],
      'u0',
      `Saving edited neon->u0 route after deleting u1 failed! saveBtnText='${res.saveBtnText}', stillHasDeletedOption=${res.stillHasDeletedOption}, backendRoutes=${JSON.stringify(stratBackend.model_routes)}`,
    );
    assert.equal(res.saveBtnText.includes('*'), false, 'Save button should clear dirty * after saving');
    assert.equal(res.stillHasDeletedOption, false, 'Deleted account u1 should no longer appear in route dropdown options');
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

test('TT191-Edge-4 [AC5]: Baseline E2E suites (TT185, TT176, P2 multimodal) against target/tt191/debug/gemini-bridge.exe', () => {
  const bin = resolveGatewayBinary();
  const childEnv = { ...process.env, GB_BIN: bin };
  delete childEnv.NODE_TEST_CONTEXT;
  for (const rel of [
    'tests/Feat_261225_4/test_tt185_blind_e2e.mjs',
    'tests/Feat_261225_4/test_tt176_blind_e2e.mjs',
    'tests/Feat_261225_3/test_multimodal_edge_cases.mjs',
  ]) {
    const r = spawnSync(process.execPath, ['--test', rel], {
      cwd: REPO_ROOT,
      env: childEnv,
      encoding: 'utf8',
      timeout: 240000,
      windowsHide: true,
    });
    const combined = `${r.stdout || ''}\n${r.stderr || ''}`;
    assert.equal(r.status, 0, `${rel} failed (status=${r.status}):\n${combined}`);
    assert.equal(/pass [1-9]/.test(combined), true, `${rel} did not report passing tests:\n${combined}`);
  }
});
