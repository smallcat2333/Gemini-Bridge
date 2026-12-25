import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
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

function ensureTt194Binary() {
  if (!process.env.GB_BIN) {
    const tt194Bin = path.join(REPO_ROOT, 'target', 'tt194', 'debug', 'gemini-bridge.exe');
    if (fs.existsSync(tt194Bin)) process.env.GB_BIN = tt194Bin;
  }
}

async function openUiSession(gwPort, apiKey = null) {
  const browserBin = findBrowser();
  assert.ok(browserBin, 'Headless Edge/Chrome is required for TT194 UI verification');

  const uiServer = http.createServer(async (req, res) => {
    if (req.url && req.url.startsWith('/__proxy/')) {
      const targetPath = req.url.slice('/__proxy'.length);
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const rawBody = Buffer.concat(chunks);
      const fwdHeaders = {};
      for (const k of ['authorization', 'x-api-key', 'x-session-id', 'content-type']) {
        if (req.headers[k]) fwdHeaders[k] = req.headers[k];
      }
      const upstream = await fetch(`http://127.0.0.1:${gwPort}${targetPath}`, {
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
  const browserProfile = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt194-br-'));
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

  let pageWs = null;
  for (let i = 0; i < 40; i++) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${browserCdpPort}/json/list`)).json();
      const page = list.find((t) => t.type === 'page' && t.webSocketDebuggerUrl);
      if (page) { pageWs = page.webSocketDebuggerUrl; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 200));
  }
  assert.ok(pageWs, 'headless browser CDP endpoint did not come up');

  const exceptions = [];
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
    } else if (m.method === 'Runtime.exceptionThrown') {
      exceptions.push(m.params?.exceptionDetails?.text || JSON.stringify(m.params));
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
            if (cmd === 'gateway_status') return { running: true, pid: 9999, port: ${gwPort}, binary: 'gemini-bridge.exe' };
            if (cmd === 'get_minimize_to_tray') return true;
            if (cmd === 'gateway_http') {
              const args = payload.args || payload;
              const reqHeaders = Object.assign({}, args.headers || {});
              if (args.api_key) reqHeaders['Authorization'] = 'Bearer ' + args.api_key;
              if (args.session_id) reqHeaders['x-session-id'] = args.session_id;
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

  if (apiKey) {
    await evalJson(`(async () => {
      document.getElementById('gwPort').value = '${gwPort}';
      const keyInput = document.getElementById('gwApiKeyInput') || document.querySelector('[data-testid="gw-api-key-input"]');
      keyInput.value = '${apiKey}';
      keyInput.dispatchEvent(new Event('input', { bubbles: true }));
      keyInput.dispatchEvent(new Event('change', { bubbles: true }));
      if (typeof saveGwApiKey === 'function') await saveGwApiKey();
    })()`);
  } else {
    await evalJson(`document.getElementById('gwPort').value = '${gwPort}';`);
  }

  return {
    send,
    evalJson,
    exceptions,
    close: async () => {
      try { ws.close(); } catch {}
      try { browser.kill(); } catch {}
      uiServer.closeAllConnections?.();
      uiServer.close();
      await new Promise((r) => setTimeout(r, 300));
      try { fs.rmSync(browserProfile, { recursive: true, force: true }); } catch {}
    },
  };
}

test('TT194-1 [AC3]: Three-entry same-report conflict, partial model recovery & restart persistence', async (t) => {
  ensureTt194Binary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt194-t1-'));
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
          exhausted_models: {
            'gemini-4-carbon': { until_ts: now + 3600, reset_hint: '预计 23:00 重置' },
            'gemini-4-neon': { until_ts: now + 3600, reset_hint: '预计 23:00 重置' },
          },
          reset_hint: '预计 23:00 重置',
        },
      },
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    await t.test('1a: partial recovery + 3-entry conflict [limited, available, unknown] keeps conflicted model limited while clearing genuinely recovered model', async () => {
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [
          { label: 'Carbon Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:30' },
          { label: 'Carbon Standard', modelId: 'gemini-4-carbon', status: 'available', note: null },
          { label: 'Carbon Extra', modelId: 'gemini-4-carbon', status: 'unknown', note: null },
          { label: 'Gemini 4 Neon', modelId: 'gemini-4-neon', status: 'available', note: null },
        ],
      };
      cdp.state.probeBehavior[1] = {
        loginRequired: false,
        models: [
          { label: 'Carbon 1', modelId: 'gemini-4-carbon', status: 'unknown', note: null },
          { label: 'Carbon 2', modelId: 'gemini-4-carbon', status: 'available', note: null },
          { label: 'Carbon 3', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:40' },
        ],
      };

      const runRes = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      assert.equal(runRes.status, 200);
      const acc = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0 = acc.accounts.find((a) => a.id === 'u0');
      const u1 = acc.accounts.find((a) => a.id === 'u1');

      assert.ok((u0.exhausted_models || []).includes('gemini-4-carbon'), `u0 must keep gemini-4-carbon limited on [limited, available, unknown], got ${JSON.stringify(u0)}`);
      assert.equal((u0.exhausted_models || []).includes('gemini-4-neon'), false, `u0 must clear genuinely recovered gemini-4-neon, got ${JSON.stringify(u0)}`);
      assert.ok((u1.exhausted_models || []).includes('gemini-4-carbon'), `u1 must record gemini-4-carbon limited on [unknown, available, limited], got ${JSON.stringify(u1)}`);

      const u1FakeRecovered = (acc.alerts || []).filter((a) => a.account_id === 'u1' && String(a.kind).includes('recover'));
      assert.equal(u1FakeRecovered.length, 0, `Freshly conflicted u1 must NOT emit recovery alert: ${JSON.stringify(u1FakeRecovered)}`);
      const u1LimitedAlert = (acc.alerts || []).filter((a) => a.account_id === 'u1' && String(a.kind).includes('limit'));
      assert.ok(u1LimitedAlert.length >= 1, `u1 must emit model_limited alert: ${JSON.stringify(acc.alerts)}`);

      // Verify u0 can now schedule gemini-4-neon while still rejecting gemini-4-carbon
      cdp.state.chatAuthUsers.length = 0;
      const rNeon = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-neon',
        messages: [{ role: 'user', content: 'neon recovered on u0' }],
      }, { 'x-session-id': 'tt194-neon-rec' });
      assert.equal(rNeon.status, 200);
      assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'u0 should be schedulable for recovered gemini-4-neon');

      // Restart gateway and confirm both u0 and u1 still have gemini-4-carbon limited
      await gw.stop();
      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const accAfterRestart = (await apiJson(gw, 'GET', '/api/accounts')).json;
      assert.ok((accAfterRestart.accounts.find((a) => a.id === 'u0').exhausted_models || []).includes('gemini-4-carbon'));
      assert.equal((accAfterRestart.accounts.find((a) => a.id === 'u0').exhausted_models || []).includes('gemini-4-neon'), false);
      assert.ok((accAfterRestart.accounts.find((a) => a.id === 'u1').exhausted_models || []).includes('gemini-4-carbon'));
    });

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT194-2 [AC2/AC4]: Dirty modelRoutes + patrolConfig survives delete unsaved target, delete default/wildcard target & add new account', async () => {
  ensureTt194Binary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt194-t2-'));
  const cdp = await createMockCdp();
  let gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
  await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
  await gw.stop();

  const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
  fs.writeFileSync(accountsPath, JSON.stringify({
    version: 2,
    accounts: [
      { id: 'u0', label: '主号', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'u0@test.com', enabled: true, priority: 0 },
      { id: 'u1', label: '备号1', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'u1@test.com', enabled: true, priority: 1 },
      { id: 'u2', label: '备号2', authuser: 2, app_url: 'https://gemini.google.com/u/2/app', email: 'u2@test.com', enabled: true, priority: 2 },
    ],
    active_account_id: 'u0',
    auto_relay: true,
    strategy: 'model_routing',
    model_routes: { 'gemini-web-auto': 'u1', '*': 'u1', 'gemini-4-carbon': 'u1' },
    patrol: { enabled: false, interval_secs: 600, only_when_idle: true },
    runtime_states: {},
  }, null, 2), 'utf8');

  gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
  const ui = await openUiSession(gw.port);
  try {
    const mid = await ui.evalJson(`(async () => {
      switchTab('accounts', document.getElementById('navAccountsBtn'));
      for (let i = 0; i < 40; i++) {
        if (!refreshingAccountsInFlight && document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]')) break;
        await new Promise((r) => setTimeout(r, 50));
      }

      // Edit model routes (dirty) AND patrol config (dirty)
      const neonSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]');
      const heliumSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-helium"]');
      neonSel.value = 'u0';
      neonSel.dispatchEvent(new Event('change', { bubbles: true }));
      neonSel.blur();

      heliumSel.value = 'u2'; // Unsaved target that we will delete next!
      heliumSel.dispatchEvent(new Event('change', { bubbles: true }));
      heliumSel.blur();

      const intervalSel = document.getElementById('patrolIntervalSelect');
      const idleChk = document.getElementById('patrolIdleOnlyCheck');
      intervalSel.value = '900';
      intervalSel.dispatchEvent(new Event('change', { bubbles: true }));
      intervalSel.blur();
      idleChk.checked = false;
      idleChk.dispatchEvent(new Event('change', { bubbles: true }));
      idleChk.blur();

      // Delete u2 (unsaved target) and u1 (saved target on default/* /carbon) while form is dirty
      await deleteAccount('u2');
      await deleteAccount('u1');

      const optsAfterDel = Array.from(document.querySelectorAll('#modelRouteGrid select option')).map((o) => o.value);
      return {
        hasU1: optsAfterDel.includes('u1'),
        hasU2: optsAfterDel.includes('u2'),
        neonVal: document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]').value,
        heliumVal: document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-helium"]').value,
        autoVal: document.querySelector('#modelRouteGrid select[data-route-model="gemini-web-auto"]').value,
        wildcardVal: document.querySelector('#modelRouteGrid select[data-route-model="*"]').value,
        carbonVal: document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-carbon"]').value,
        patrolIntervalVal: document.getElementById('patrolIntervalSelect').value,
        patrolIdleVal: document.getElementById('patrolIdleOnlyCheck').checked,
      };
    })()`);

    assert.equal(mid.hasU1, false, 'Deleted u1 must be removed from route select options even while dirty');
    assert.equal(mid.hasU2, false, 'Deleted u2 must be removed from route select options even while dirty');
    assert.equal(mid.neonVal, 'u0', 'Valid unsaved neon->u0 must survive deleting u1 & u2');
    assert.equal(mid.heliumVal, '', 'Unsaved helium->u2 must reset to empty after u2 is deleted');
    assert.equal(mid.autoVal, '', 'Default route bound to deleted u1 must reset to empty');
    assert.equal(mid.wildcardVal, '', 'Wildcard route bound to deleted u1 must reset to empty');
    assert.equal(mid.carbonVal, '', 'Carbon route bound to deleted u1 must reset to empty');
    assert.equal(mid.patrolIntervalVal, '900', 'Dirty patrolIntervalSelect must survive deleteAccount');
    assert.equal(mid.patrolIdleVal, false, 'Dirty patrolIdleOnlyCheck must survive deleteAccount');

    // Now add a brand new account u3 via backend API and refreshAccounts() while STILL dirty
    const addRes = await apiJson(gw, 'POST', '/api/accounts', { authuser: 3, label: '新增账号3', priority: 3 });
    assert.equal(addRes.status, 200);
    const addedId = addRes.json?.account?.id || 'u3';

    const afterAddAndSave = await ui.evalJson(`(async () => {
      await refreshAccounts();
      const optsAfterAdd = Array.from(document.querySelectorAll('#modelRouteGrid select[data-route-model="gemini-4-helium"] option')).map((o) => o.value);
      const neonBeforeSave = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]').value;
      const heliumSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-helium"]');
      heliumSel.value = '${addedId}';
      heliumSel.dispatchEvent(new Event('change', { bubbles: true }));
      await saveModelRoutes();
      await saveQuotaPatrolConfig();
      return {
        hasAddedId: optsAfterAdd.includes('${addedId}'),
        neonBeforeSave,
        routeBtn: document.getElementById('saveModelRoutesBtn').textContent,
        patrolBtn: document.getElementById('savePatrolBtn').textContent,
      };
    })()`);

    assert.equal(afterAddAndSave.hasAddedId, true, `Newly added account ${addedId} must appear in dirty route selects after refresh`);
    assert.equal(afterAddAndSave.neonBeforeSave, 'u0', 'Unsaved neon->u0 must survive adding new account');
    assert.equal(afterAddAndSave.routeBtn.includes('*'), false, 'saveModelRoutes must clear dirty *');
    assert.equal(afterAddAndSave.patrolBtn.includes('*'), false, 'saveQuotaPatrolConfig must clear dirty *');

    const stratBackend = (await apiJson(gw, 'GET', '/api/accounts/strategy')).json;
    assert.equal(stratBackend.model_routes['gemini-4-neon'], 'u0');
    assert.equal(stratBackend.model_routes['gemini-4-helium'], addedId);
    assert.equal(Boolean(stratBackend.model_routes['gemini-4-carbon']), false);
    assert.equal(Boolean(stratBackend.model_routes['gemini-web-auto']), false);
    assert.equal(Boolean(stratBackend.model_routes['*']), false);

    const patrolBackend = (await apiJson(gw, 'GET', '/api/quota/patrol')).json;
    const pObj = patrolBackend.patrol || patrolBackend;
    assert.equal(pObj.interval_secs, 900);
    assert.equal(pObj.only_when_idle, false);
    assert.deepEqual(ui.exceptions, [], `JS exceptions during TT194-2: ${ui.exceptions.join('; ')}`);
  } finally {
    await ui.close();
    await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT194-3 [AC4]: Comprehensive multi-viewport + long-label DOM geometry audit & TT194 fresh screenshots', async () => {
  ensureTt194Binary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt194-t3-'));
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
    model_routes: { 'gemini-web-auto': 'u0', '*': 'u1', 'gemini-4-carbon': 'u1', 'gemini-4-neon': 'u0' },
    patrol: { enabled: true, interval_secs: 600, only_when_idle: true },
    runtime_states: {
      u0: {
        status: 'cooldown',
        cooldown_until_ts: now + 900,
        exhausted_models: { 'gemini-4-carbon': { until_ts: now + 1800, reset_hint: '预计 21:30 重置' } },
        reset_hint: '预计 21:30 重置',
        quota_report: {
          account_id: 'u0',
          authuser: 0,
          checked_at: now - 10,
          logged_in: true,
          email: 'main@example.com',
          plan_tier: 'AI Ultra',
          active_model: 'gemini-4-carbon',
          models: [
            { label: 'Gemini 4 Carbon', model_id: 'gemini-4-carbon', status: 'limited', note: '预计 21:30 重置' },
            { label: 'Gemini 4 Neon', model_id: 'gemini-4-neon', status: 'unknown', note: '未检测到明确配额标记' },
          ],
          banners: [],
          reset_hint: '预计 21:30 重置',
        },
      },
    },
    alerts: [
      {
        id: 'tt194-al-1',
        ts: now - 20,
        level: 'warn',
        kind: 'model_limited',
        account_id: 'u0',
        account_display: 'main@example.com',
        model: 'gemini-4-carbon',
        message: '主力 Ultra 的模型 gemini-4-carbon 触发限额冷却',
        reset_hint: '预计 21:30 重置',
        acknowledged: false,
      },
    ],
  }, null, 2), 'utf8');

  gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
  const ui = await openUiSession(gw.port);
  try {
    await ui.evalJson(`(async () => {
      switchTab('accounts', document.getElementById('navAccountsBtn'));
      for (let i = 0; i < 40; i++) {
        if (!refreshingAccountsInFlight && document.querySelector('#modelRouteGrid select[data-route-model="gemini-web-auto"]')) break;
        await new Promise((r) => setTimeout(r, 50));
      }
      toggleQuotaAlertList();
    })()`);

    // Capture fresh TT194 desktop & narrow screenshots
    await ui.send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 820, deviceScaleFactor: 1, mobile: false });
    await new Promise((r) => setTimeout(r, 250));
    const shotDesktop = await ui.send('Page.captureScreenshot', { format: 'png' });
    fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt194_real_gw_desktop.png'), Buffer.from(shotDesktop.data, 'base64'));

    await ui.send('Emulation.setDeviceMetricsOverride', { width: 820, height: 720, deviceScaleFactor: 1, mobile: false });
    await new Promise((r) => setTimeout(r, 250));
    const shotNarrow = await ui.send('Page.captureScreenshot', { format: 'png' });
    fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt194_real_gw_narrow.png'), Buffer.from(shotNarrow.data, 'base64'));

    // Add a stress account with very long label to verify zero overflow under extreme option text length
    const longRes = await apiJson(gw, 'POST', '/api/accounts', {
      authuser: 5,
      label: '主力超长企业工作区订阅账号名称测试-Ultra-Enterprise-2026-Account',
      priority: 5,
    });
    assert.equal(longRes.status, 200);
    await ui.evalJson(`(async () => { await refreshAccounts(); })()`);

    const allProblems = [];
    for (const [vw, vh, dpr] of [[1280, 820, 1], [1024, 768, 1], [820, 720, 1], [910, 512, 1.5]]) {
      await ui.send('Emulation.setDeviceMetricsOverride', { width: vw, height: vh, deviceScaleFactor: dpr, mobile: false });
      await new Promise((r) => setTimeout(r, 200));
      const problems = await ui.evalJson(`(() => {
        const errs = [];
        const tag = '[' + window.innerWidth + 'x' + window.innerHeight + ']';
        if (document.documentElement.scrollWidth > window.innerWidth + 2) {
          errs.push(tag + ' document horizontal overflow: ' + document.documentElement.scrollWidth + ' > ' + window.innerWidth);
        }
        const panel = document.getElementById('schedulingStrategyPanel');
        const patrolPanel = document.getElementById('quotaPatrolPanel');
        const box = document.getElementById('modelRoutingBox');
        const pr = panel.getBoundingClientRect();
        const ppr = patrolPanel.getBoundingClientRect();
        const br = box.getBoundingClientRect();

        // Check left/right control panels do not overlap each other
        const panelOverlapX = Math.min(pr.right, ppr.right) - Math.max(pr.left, ppr.left);
        const panelOverlapY = Math.min(pr.bottom, ppr.bottom) - Math.max(pr.top, ppr.top);
        if (panelOverlapX > 2 && panelOverlapY > 2) {
          errs.push(tag + ' #schedulingStrategyPanel overlaps #quotaPatrolPanel by ' + Math.round(panelOverlapX) + 'x' + Math.round(panelOverlapY));
        }

        // At narrow <= 920px, control panels must stack vertically (single column)
        if (window.innerWidth <= 920 && Math.abs(pr.left - ppr.left) > 10) {
          errs.push(tag + ' narrow viewport did not stack #accControlGrid into single column');
        }

        // Check every .model-route-row internal containment & non-overlap
        const rows = Array.from(document.querySelectorAll('#modelRouteGrid .model-route-row'));
        rows.forEach((row, idx) => {
          const rr = row.getBoundingClientRect();
          const lbl = row.querySelector('.mono, span, label');
          const sel = row.querySelector('select');
          if (row.scrollWidth > row.clientWidth + 2) {
            errs.push(tag + ' .model-route-row#' + idx + ' internal overflow: ' + row.scrollWidth + '>' + row.clientWidth);
          }
          if (rr.right > br.right + 2 || rr.right > pr.right + 2) {
            errs.push(tag + ' .model-route-row#' + idx + ' right edge exceeds parent panel');
          }
          if (sel) {
            const sr = sel.getBoundingClientRect();
            if (sr.right > rr.right + 2 || sr.right > br.right + 2 || sr.right > pr.right + 2) {
              errs.push(tag + ' select#' + idx + ' overflows row/panel right by ' + Math.round(sr.right - Math.min(rr.right, br.right, pr.right)) + 'px');
            }
            if (lbl) {
              const lr = lbl.getBoundingClientRect();
              const ox = Math.min(lr.right, sr.right) - Math.max(lr.left, sr.left);
              const oy = Math.min(lr.bottom, sr.bottom) - Math.max(lr.top, sr.top);
              if (ox > 2 && oy > 2) {
                errs.push(tag + ' row#' + idx + ' label overlaps select by ' + Math.round(ox) + 'x' + Math.round(oy));
              }
            }
          }
        });
        for (let i = 0; i < rows.length; i++) {
          for (let j = i + 1; j < rows.length; j++) {
            const a = rows[i].getBoundingClientRect();
            const b = rows[j].getBoundingClientRect();
            const ox = Math.min(a.right, b.right) - Math.max(a.left, b.left);
            const oy = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
            if (ox > 2 && oy > 2) {
              errs.push(tag + ' row#' + i + ' overlaps row#' + j);
            }
          }
        }
        return errs;
      })()`);
      allProblems.push(...problems);
    }

    assert.deepEqual(allProblems, [], `TT194-3 geometry audit failed:\n${allProblems.join('\n')}`);
    assert.deepEqual(ui.exceptions, [], `JS exceptions during TT194-3: ${ui.exceptions.join('; ')}`);
  } finally {
    await ui.close();
    await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT194-4 [AC5]: Isolated temp-copy cargo check of harness/src-tauri (0 warnings & zero worktree schema drift)', () => {
  const tmpHarnessRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt194-harness-check-'));
  try {
    fs.cpSync(path.join(REPO_ROOT, 'harness'), path.join(tmpHarnessRoot, 'harness'), { recursive: true });
    const targetDir = path.join(REPO_ROOT, 'target', 'tt194-harness');
    const manifestPath = path.join(tmpHarnessRoot, 'harness', 'src-tauri', 'Cargo.toml');
    const res = spawnSync(
      'cargo',
      ['check', '--manifest-path', manifestPath, '--target-dir', targetDir, '--config', 'build.rustc-wrapper=""'],
      {
        cwd: tmpHarnessRoot,
        env: { ...process.env, RUSTC_WRAPPER: '' },
        encoding: 'utf8',
        timeout: 240000,
        windowsHide: true,
      },
    );
    assert.equal(res.status, 0, `harness/src-tauri cargo check failed:\n${res.stdout}\n${res.stderr}`);
    const combined = `${res.stdout || ''}\n${res.stderr || ''}`;
    assert.equal(/warning:/i.test(combined), false, `harness/src-tauri emitted warnings:\n${combined}`);
  } finally {
    try { fs.rmSync(tmpHarnessRoot, { recursive: true, force: true }); } catch {}
  }
});
