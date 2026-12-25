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

test('TT191-4 [AC4]: Full 16-endpoint auth matrix + Real Gateway (--api-key) Headless UI E2E (accPill jump, dirty forms, route clear, 3 viewports)', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-ac4-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
  ]);
  const apiKey = 'tt191-secret-key-2026';

  let gw = await startGateway({ tmpRoot, cdpPort: cdp.port, apiKey });
  try {
    // 4a. Public /api/status must report auth_required: true
    const stPublic = await apiJson(gw, 'GET', '/api/status');
    assert.equal(stPublic.status, 200);
    assert.equal(stPublic.json.auth_required, true);

    // 4b. Complete 16-endpoint auth matrix (ALL new + existing account & patrol endpoints must reject missing/bad key with 401!)
    const allProtectedEndpoints = [
      ['GET', '/api/accounts', null, true],
      ['POST', '/api/accounts', { authuser: 2, label: 'TempSlot', priority: 2 }, true],
      ['POST', '/api/accounts/switch', { account_id: 'u0' }, false],
      ['POST', '/api/accounts/relay', { enabled: true }, true],
      ['POST', '/api/accounts/discover', { max_slots: 2 }, true],
      ['POST', '/api/accounts/add-login', {}, false], // Do NOT call with valid key to avoid opening real host browser
      ['POST', '/api/accounts/reset-quota', {}, true],
      ['DELETE', '/api/accounts/temp-nonexistent', null, false],
      ['GET', '/api/accounts/strategy', null, true],
      ['POST', '/api/accounts/strategy', { strategy: 'relay' }, true],
      ['GET', '/api/quota', null, true],
      ['POST', '/api/quota/check', {}, true],
      ['GET', '/api/quota/patrol', null, true],
      ['POST', '/api/quota/patrol', { enabled: false, interval_secs: 600, only_when_idle: true }, true],
      ['POST', '/api/quota/patrol/run', {}, true],
      ['POST', '/api/quota/alerts/ack', {}, true],
    ];

    for (const [method, ep, body, testValidKey] of allProtectedEndpoints) {
      const noKey = await apiJson(gw, method, ep, body);
      assert.equal(noKey.status, 401, `${method} ${ep} without key MUST return 401, got ${noKey.status}: ${noKey.text}`);

      const badBearer = await apiJson(gw, method, ep, body, { Authorization: 'Bearer wrong-key' });
      assert.equal(badBearer.status, 401, `${method} ${ep} with wrong Bearer MUST return 401, got ${badBearer.status}`);

      const badXKey = await apiJson(gw, method, ep, body, { 'x-api-key': 'wrong-key' });
      assert.equal(badXKey.status, 401, `${method} ${ep} with wrong x-api-key MUST return 401, got ${badXKey.status}`);

      if (testValidKey) {
        const okBearer = await apiJson(gw, method, ep, body, { Authorization: `Bearer ${apiKey}` });
        assert.equal(okBearer.status, 200, `${method} ${ep} with valid Bearer expected 200, got ${okBearer.status}: ${okBearer.text}`);

        const okXKey = await apiJson(gw, method, ep, body, { 'x-api-key': apiKey });
        assert.equal(okXKey.status, 200, `${method} ${ep} with valid x-api-key expected 200, got ${okXKey.status}: ${okXKey.text}`);
      }
    }

    const browserBin = findBrowser();
    assert.ok(browserBin, 'Local headless Edge/Chrome is required for AC4 UI E2E verification');

    // 4c. Seed rich v2 accounts state and run real gateway + headless browser full UI workflow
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
      patrol: { enabled: false, interval_secs: 600, only_when_idle: true },
      runtime_states: {
        u0: {
          status: 'cooldown',
          cooldown_until_ts: now + 900,
          exhausted_models: { 'gemini-4-carbon': { until_ts: now + 1800, reset_hint: '预计 21:30 重置' } },
          reset_hint: '预计 21:30 重置',
          quota_report: {
            account_id: 'u0',
            authuser: 0,
            checked_at: now - 15,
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
          id: 'tt191-al-1',
          ts: now - 25,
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

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port, apiKey });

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
    const browserProfile = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-edge-'));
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
                if (cmd === 'gateway_status') return { running: true, pid: 9999, port: ${gw.port}, binary: 'gemini-bridge.exe' };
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
        const ready = await evalJson(`document.readyState === 'complete' && typeof refreshAccounts === 'function'`);
        if (ready) break;
        await new Promise((r) => setTimeout(r, 100));
      }

      // Step 1: Configure API key, refresh status while NOT yet on accounts tab -> verify #accPill shows unread alert badge & click jumps to #tab-accounts
      const pillCheck = await evalJson(`(async () => {
        document.getElementById('gwPort').value = '${gw.port}';
        const keyInput = document.getElementById('gwApiKeyInput') || document.querySelector('[data-testid="gw-api-key-input"]');
        keyInput.value = '${apiKey}';
        keyInput.dispatchEvent(new Event('input', { bubbles: true }));
        keyInput.dispatchEvent(new Event('change', { bubbles: true }));
        if (typeof saveGwApiKey === 'function') await saveGwApiKey();
        await refreshStatus();
        const pill = document.getElementById('accPill');
        const pillTextBefore = pill.textContent;
        const hasWarnClass = pill.classList.contains('state-auth-warn');
        pill.click();
        for (let i = 0; i < 40; i++) {
          if (!refreshingAccountsInFlight && document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]')) break;
          await new Promise((r) => setTimeout(r, 50));
        }
        const tabActive = document.getElementById('tab-accounts').classList.contains('active');
        return { pillTextBefore, hasWarnClass, tabActive };
      })()`);
      assert.ok(pillCheck.pillTextBefore.includes('⚠1'), `#accPill must display unread alert badge ⚠1, got: ${pillCheck.pillTextBefore}`);
      assert.equal(pillCheck.hasWarnClass, true, '#accPill should have state-auth-warn class when unread alerts > 0');
      assert.equal(pillCheck.tabActive, true, 'Clicking #accPill must navigate directly to #tab-accounts');

      // Step 2: Dirty-form protection against real gateway polling + saving + clearing route
      const dirtyCheck = await evalJson(`(async () => {
        const neonSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]');
        if (!neonSel) throw new Error('Missing select[data-route-model="gemini-4-neon"]');
        neonSel.value = 'u0';
        neonSel.dispatchEvent(new Event('change', { bubbles: true }));
        neonSel.blur();

        const intervalSel = document.getElementById('patrolIntervalSelect');
        const idleChk = document.getElementById('patrolIdleOnlyCheck');
        intervalSel.value = '300';
        intervalSel.dispatchEvent(new Event('change', { bubbles: true }));
        intervalSel.blur();
        idleChk.checked = false;
        idleChk.dispatchEvent(new Event('change', { bubbles: true }));
        idleChk.blur();

        const routeBtnDirtyText = document.getElementById('saveModelRoutesBtn').textContent;
        const patrolBtnDirtyText = document.getElementById('savePatrolBtn').textContent;

        // Trigger real gateway refreshAccounts() poll while blurred & dirty
        await refreshAccounts();
        const survived = {
          neonVal: document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]').value,
          intervalVal: document.getElementById('patrolIntervalSelect').value,
          idleChecked: document.getElementById('patrolIdleOnlyCheck').checked,
        };

        await saveModelRoutes();
        await saveQuotaPatrolConfig();

        const routeBtnCleanText = document.getElementById('saveModelRoutesBtn').textContent;
        const patrolBtnCleanText = document.getElementById('savePatrolBtn').textContent;

        const tabText = document.getElementById('tab-accounts').innerText;
        const bodyText = document.getElementById('accountsBody').innerText;
        toggleQuotaAlertList();
        return {
          routeBtnDirtyText,
          patrolBtnDirtyText,
          routeBtnCleanText,
          patrolBtnCleanText,
          survived,
          kpiStrategy: document.getElementById('accKpiStrategy').textContent,
          hasAutoRow: !!document.querySelector('#modelRouteGrid select[data-route-model="gemini-web-auto"]'),
          hasWildcardRow: !!document.querySelector('#modelRouteGrid select[data-route-model="*"]'),
          hasUnknownBadge: tabText.includes('待确认'),
          hasCooldownCountdown: bodyText.includes('剩余'),
          hasExhaustedChip: bodyText.includes('受限: gemini-4-carbon'),
          overflowDesktop: document.documentElement.scrollWidth > window.innerWidth + 2,
        };
      })()`);

      assert.ok(dirtyCheck.routeBtnDirtyText.includes('*'), 'Unsaved model route must show * indicator');
      assert.ok(dirtyCheck.patrolBtnDirtyText.includes('*'), 'Unsaved patrol config must show * indicator');
      assert.equal(dirtyCheck.survived.neonVal, 'u0', 'Dirty neon route must survive polling');
      assert.equal(dirtyCheck.survived.intervalVal, '300', 'Dirty patrol interval must survive polling');
      assert.equal(dirtyCheck.survived.idleChecked, false, 'Dirty idle-only checkbox must survive polling');
      assert.equal(dirtyCheck.routeBtnCleanText.includes('*'), false, 'Saved model route button must clear * indicator');
      assert.equal(dirtyCheck.patrolBtnCleanText.includes('*'), false, 'Saved patrol config button must clear * indicator');
      assert.equal(dirtyCheck.kpiStrategy, '按模型分流');
      assert.equal(dirtyCheck.hasAutoRow, true);
      assert.equal(dirtyCheck.hasWildcardRow, true);
      assert.equal(dirtyCheck.hasUnknownBadge, true);
      assert.equal(dirtyCheck.hasCooldownCountdown, true);
      assert.equal(dirtyCheck.hasExhaustedChip, true);
      assert.equal(dirtyCheck.overflowDesktop, false);

      // Verify real gateway persisted neon='u0', preserved gemini-web-auto & *, and persisted patrol 300/false
      const stratSaved = (await apiJson(gw, 'GET', '/api/accounts/strategy', null, { Authorization: `Bearer ${apiKey}` })).json;
      assert.equal(stratSaved.model_routes['gemini-4-neon'], 'u0');
      assert.equal(stratSaved.model_routes['gemini-web-auto'], 'u0');
      assert.equal(stratSaved.model_routes['*'], 'u1');
      const patrolSaved = (await apiJson(gw, 'GET', '/api/quota/patrol', null, { Authorization: `Bearer ${apiKey}` })).json;
      const pObj = patrolSaved.patrol || patrolSaved;
      assert.equal(pObj.interval_secs, 300);
      assert.equal(pObj.only_when_idle, false);

      const shotDesktop = await send('Page.captureScreenshot', { format: 'png' });
      fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt191_real_gw_desktop.png'), Buffer.from(shotDesktop.data, 'base64'));

      // Step 3: Clear gemini-4-neon route back to "" (default fallback) + toggle patrol + run patrol + ack alerts
      await evalJson(`(async () => {
        const neonSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]');
        neonSel.value = '';
        neonSel.dispatchEvent(new Event('change', { bubbles: true }));
        await saveModelRoutes();
        await toggleQuotaPatrol();
        await runQuotaPatrolNow();
      })()`);
      const stratCleared = (await apiJson(gw, 'GET', '/api/accounts/strategy', null, { Authorization: `Bearer ${apiKey}` })).json;
      assert.equal(Boolean(stratCleared.model_routes['gemini-4-neon']), false, 'Clearing route dropdown to empty must remove custom route on backend');
      assert.equal(stratCleared.model_routes['gemini-web-auto'], 'u0');
      assert.equal(stratCleared.model_routes['*'], 'u1');

      // Step 4: Narrow viewport (820x720) & High-DPI compact viewport (910x512 = 1366x768 @ 150%) + Ack all alerts
      await send('Emulation.setDeviceMetricsOverride', { width: 820, height: 720, deviceScaleFactor: 1, mobile: false });
      await new Promise((r) => setTimeout(r, 250));
      const narrowRes = await evalJson(`(async () => {
        await ackQuotaAlerts(null);
        await refreshStatus();
        return {
          badgeText: document.getElementById('quotaAlertBadge').textContent,
          pillTextAfter: document.getElementById('accPill').textContent,
          overflowNarrow: document.documentElement.scrollWidth > window.innerWidth + 2,
        };
      })()`);
      assert.equal(narrowRes.badgeText, '告警已全部处理');
      assert.equal(narrowRes.pillTextAfter.includes('⚠'), false, '#accPill warning badge must clear after ack all');
      assert.equal(narrowRes.overflowNarrow, false, '820x720 narrow viewport must have 0 horizontal overflow');

      const shotNarrow = await send('Page.captureScreenshot', { format: 'png' });
      fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt191_real_gw_narrow.png'), Buffer.from(shotNarrow.data, 'base64'));

      // 150% High-DPI compact logical viewport (910x512)
      await send('Emulation.setDeviceMetricsOverride', { width: 910, height: 512, deviceScaleFactor: 1.5, mobile: false });
      await new Promise((r) => setTimeout(r, 200));
      const compactRes = await evalJson(`({
        overflowX: document.documentElement.scrollWidth > window.innerWidth + 2,
        canScrollVertically: document.documentElement.scrollHeight >= window.innerHeight,
      })`);
      assert.equal(compactRes.overflowX, false, '910x512 High-DPI compact viewport must have 0 horizontal overflow');
      assert.equal(compactRes.canScrollVertically, true);

      assert.equal((await apiJson(gw, 'GET', '/api/status', null, { Authorization: `Bearer ${apiKey}` })).json.stats.quota_alert_count, 0);
      assert.equal(exceptions.length, 0, `Unexpected browser JS exceptions: ${exceptions.join('; ')}`);
      ws.close();
    } finally {
      browser.kill();
      uiServer.closeAllConnections?.();
      uiServer.close();
      await new Promise((r) => setTimeout(r, 300));
      try { fs.rmSync(browserProfile, { recursive: true, force: true }); } catch {}
    }
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-5 [AC5]: Isolated temp-copy cargo check of harness/src-tauri (0 warnings & zero dirtying of worktree gen/schemas/*.json)', () => {
  const tmpHarnessRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-harness-check-'));
  try {
    fs.cpSync(path.join(REPO_ROOT, 'harness'), path.join(tmpHarnessRoot, 'harness'), { recursive: true });
    const targetDir = path.join(REPO_ROOT, 'target', 'tt191-harness');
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
    assert.equal(
      res.status,
      0,
      `harness/src-tauri cargo check failed (status=${res.status}):\nSTDOUT:\n${res.stdout}\nSTDERR:\n${res.stderr}`,
    );
    const combined = `${res.stdout || ''}\n${res.stderr || ''}`;
    assert.equal(
      /warning:/i.test(combined),
      false,
      `harness/src-tauri emitted compiler warnings:\n${combined}`,
    );
  } finally {
    try { fs.rmSync(tmpHarnessRoot, { recursive: true, force: true }); } catch {}
  }
});
