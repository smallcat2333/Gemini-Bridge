import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

const repoRoot = path.resolve(import.meta.dirname, '..', '..');
const evidenceDir = path.join(repoRoot, 'docs', 'feat', 'evidence', 'Feat_261225_4');
fs.mkdirSync(evidenceDir, { recursive: true });

function findBrowser() {
  for (const p of [
    'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Google/Chrome/Application/chrome.exe',
  ]) {
    if (fs.existsSync(p)) return p;
  }
  return null;
}

async function getFreePort() {
  const srv = http.createServer();
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  const { port } = srv.address();
  await new Promise((r) => srv.close(r));
  return port;
}

class CdpSession {
  constructor(wsUrl) {
    this.wsUrl = wsUrl;
    this.nextId = 1;
    this.pending = new Map();
    this.exceptions = [];
  }
  async connect() {
    this.ws = new WebSocket(this.wsUrl);
    await new Promise((resolve, reject) => {
      this.ws.addEventListener('open', resolve, { once: true });
      this.ws.addEventListener('error', reject, { once: true });
    });
    this.ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(String(ev.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else resolve(msg.result);
      } else if (msg.method === 'Runtime.exceptionThrown') {
        this.exceptions.push(msg.params?.exceptionDetails?.text || JSON.stringify(msg.params));
      }
    });
    await this.send('Page.enable');
    await this.send('Runtime.enable');
  }
  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  async evalJson(expression) {
    const res = await this.send('Runtime.evaluate', {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(`Eval error: ${JSON.stringify(res.exceptionDetails)}`);
    }
    return res.result?.value;
  }
  async screenshot(outPath) {
    const { data } = await this.send('Page.captureScreenshot', { format: 'png' });
    fs.writeFileSync(outPath, Buffer.from(data, 'base64'));
  }
  close() {
    try { this.ws?.close(); } catch (_) {}
  }
}

async function run() {
  const browserBin = findBrowser();
  if (!browserBin) {
    console.log('SKIP: no local Edge/Chrome found');
    return;
  }

  // Mock stateful gateway + static file server for harness/ui/index.html & prototype
  const mockState = {
    strategy: 'relay',
    auto_relay: true,
    model_routes: { 'gemini-web-auto': 'u0', '*': 'u1', 'gemini-4-carbon': 'u1' },
    patrol: {
      enabled: false,
      interval_secs: 600,
      only_when_idle: true,
      running: false,
      runs_total: 1,
      last_run_ts: Math.floor(Date.now() / 1000) - 120,
      next_run_ts: null,
      last_outcome: 'ok',
      last_checked_accounts: 2,
      last_reused_tabs: 2,
      active_alert_count: 1,
      unacknowledged_alert_count: 1,
    },
    alerts: [
      {
        id: 'al-1',
        ts: Math.floor(Date.now() / 1000) - 60,
        level: 'warn',
        kind: 'model_limited',
        account_id: 'u0',
        account_display: 'alice@example.com',
        model: 'gemini-4-carbon',
        message: '账号 alice@example.com 的模型 gemini-4-carbon 触发限额冷却',
        reset_hint: '预计 19:00 重置',
        acknowledged: false,
      },
    ],
    accounts: [
      {
        id: 'u0', label: '账号 A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app',
        email: 'alice@example.com', plan_tier: 'AI Ultra', enabled: true, priority: 0, active: true,
        status: 'cooldown', cooldown_remaining_secs: 0, cooldown_until_ts: null,
        exhausted_models: ['gemini-4-carbon'],
        exhausted_model_details: [
          { model_id: 'gemini-4-carbon', until_ts: Math.floor(Date.now() / 1000) + 1800, remaining_secs: 1800, reset_hint: '预计 19:00 重置' },
        ],
        in_flight: 1, reset_hint: '预计 19:00 重置', last_error: null,
        requests: 42, errors: 1, input_tokens: 12000, output_tokens: 8000, quota_report: null,
      },
      {
        id: 'u1', label: '账号 B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app',
        email: 'bob@example.com', plan_tier: 'AI Pro', enabled: true, priority: 1, active: false,
        status: 'ready', cooldown_remaining_secs: 0, cooldown_until_ts: null,
        exhausted_models: [], exhausted_model_details: [],
        in_flight: 0, reset_hint: null, last_error: null,
        requests: 18, errors: 0, input_tokens: 4500, output_tokens: 3100, quota_report: null,
      },
    ],
  };

  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (url.pathname === '/proto') {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(fs.readFileSync(path.join(repoRoot, 'docs', 'prototypes', 'Feat_261225_4', 'index.html'), 'utf8'));
      return;
    }
    if (url.pathname === '/harness') {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(fs.readFileSync(path.join(repoRoot, 'harness', 'ui', 'index.html'), 'utf8'));
      return;
    }

    let chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const bodyStr = Buffer.concat(chunks).toString('utf8');
      const body = bodyStr ? JSON.parse(bodyStr) : {};
      res.writeHead(200, {
        'Content-Type': 'application/json',
        'Access-Control-Allow-Origin': '*',
      });
      if (url.pathname === '/api/status') {
        res.end(JSON.stringify({
          status: 'ok',
          auth_required: false,
          stats: {
            cdp_port: 9222, cdp_host_label: 'Chrome', max_concurrency: 2, active_slots: 0, queued: 0,
            idle_tabs: 2, pinned_sessions: 0, total_requests: 60, total_errors: 1, cooldown_remaining_ms: 0,
            default_task_mode: false, effective_mode: 'chat', permission_mode: 'bypass',
            active_account_id: 'u0', active_account_display: 'alice@example.com',
            account_count: 2, ready_accounts: 1, exhausted_accounts: 1, auto_relay: mockState.auto_relay,
            relay_count: 2, scheduling_strategy: mockState.strategy,
            patrol_enabled: mockState.patrol.enabled, patrol_interval_secs: mockState.patrol.interval_secs,
            quota_alert_count: mockState.patrol.unacknowledged_alert_count, temporary_chat: true,
          },
          magpie_usage: { enabled: true, records_written: 12, path: 'usage.jsonl' },
        }));
      } else if (url.pathname === '/api/accounts') {
        res.end(JSON.stringify({
          accounts: mockState.accounts,
          active_account_id: 'u0',
          auto_relay: mockState.auto_relay,
          relay_count: 2,
          strategy: mockState.strategy,
          model_routes: mockState.model_routes,
          patrol: mockState.patrol,
          alerts: mockState.alerts,
          supported_models: [
            { id: 'gemini-4-carbon', description: 'Carbon' },
            { id: 'gemini-4-neon', description: 'Neon' },
            { id: 'gemini-4-helium', description: 'Helium' },
            { id: 'gemini-4-hydrogen', description: 'Hydrogen' },
          ],
        }));
      } else if (url.pathname === '/api/accounts/strategy' && req.method === 'POST') {
        if (body.strategy) mockState.strategy = body.strategy;
        if (body.model_routes) mockState.model_routes = body.model_routes;
        res.end(JSON.stringify({ status: 'ok', strategy: mockState.strategy, model_routes: mockState.model_routes }));
      } else if (url.pathname === '/api/quota/patrol' && req.method === 'POST') {
        if (typeof body.enabled === 'boolean') mockState.patrol.enabled = body.enabled;
        if (typeof body.interval_secs === 'number') mockState.patrol.interval_secs = body.interval_secs;
        if (typeof body.only_when_idle === 'boolean') mockState.patrol.only_when_idle = body.only_when_idle;
        res.end(JSON.stringify({ status: 'ok', patrol: mockState.patrol }));
      } else if (url.pathname === '/api/quota/patrol/run' && req.method === 'POST') {
        mockState.patrol.runs_total += 1;
        mockState.patrol.last_outcome = 'ok';
        res.end(JSON.stringify({ status: 'ok', outcome: 'ok', checked_accounts: 2, reused_tabs: 2, patrol: mockState.patrol, alerts: mockState.alerts, accounts: mockState.accounts }));
      } else if (url.pathname === '/api/quota/alerts/ack' && req.method === 'POST') {
        mockState.alerts.forEach((a) => { a.acknowledged = true; });
        mockState.patrol.unacknowledged_alert_count = 0;
        res.end(JSON.stringify({ status: 'ok', acknowledged_count: 1, patrol: mockState.patrol, alerts: mockState.alerts }));
      } else {
        res.end(JSON.stringify({ status: 'ok', sessions: [], traces: [] }));
      }
    });
  });

  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const httpPort = server.address().port;
  const cdpPort = await getFreePort();
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-ui-e2e-'));

  const browser = spawn(
    browserBin,
    [
      '--headless=new',
      `--remote-debugging-port=${cdpPort}`,
      `--user-data-dir=${userDataDir}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-gpu',
      '--window-size=1280,820',
      'about:blank',
    ],
    { stdio: 'ignore', windowsHide: true },
  );

  try {
    // Wait for CDP ready
    let pageWs = null;
    for (let i = 0; i < 40; i++) {
      try {
        const resp = await fetch(`http://127.0.0.1:${cdpPort}/json/list`);
        const list = await resp.json();
        const page = list.find((t) => t.type === 'page' && t.webSocketDebuggerUrl);
        if (page) { pageWs = page.webSocketDebuggerUrl; break; }
      } catch (_) {}
      await new Promise((r) => setTimeout(r, 200));
    }
    assert.ok(pageWs, 'headless browser CDP endpoint did not come up');

    const cdp = new CdpSession(pageWs);
    await cdp.connect();

    // 1. Verify prototype page (desktop + narrow)
    await cdp.send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 820, deviceScaleFactor: 1, mobile: false });
    await cdp.send('Page.navigate', { url: `http://127.0.0.1:${httpPort}/proto` });
    for (let i = 0; i < 40; i++) {
      const ready = await cdp.evalJson(`document.readyState === 'complete' && !!document.getElementById('btnModeB')`);
      if (ready) break;
      await new Promise((r) => setTimeout(r, 100));
    }
    const protoCheck = await cdp.evalJson(`(() => {
      const overflowA = document.documentElement.scrollWidth > window.innerWidth + 2;
      document.getElementById('btnModeB').click();
      const bVisible = !document.getElementById('viewB').classList.contains('hidden');
      document.getElementById('btnModeA').click();
      return { overflowA, bVisible, title: document.title };
    })()`);
    assert.equal(protoCheck.overflowA, false, 'prototype Variant A has horizontal overflow at 1280px');
    assert.equal(protoCheck.bVisible, true, 'prototype Variant B switch failed');
    await cdp.screenshot(path.join(evidenceDir, 'prototype_variant_a.png'));

    // 2. Verify formal harness/ui/index.html wired to mock gateway via Tauri IPC shim
    await cdp.send('Page.addScriptToEvaluateOnNewDocument', {
      source: `
        window.__TAURI__ = {
          event: { listen: async () => () => {} },
          core: {
            invoke: async (cmd, payload) => {
              if (cmd === 'gateway_status') return { running: true, pid: 12345, port: ${httpPort}, binary: 'gemini-bridge.exe' };
              if (cmd === 'get_minimize_to_tray') return true;
              if (cmd === 'gateway_http') {
                const args = payload.args || payload;
                const resp = await fetch('http://127.0.0.1:' + args.port + args.path, {
                  method: args.method || 'GET',
                  headers: args.headers || {},
                  body: args.body || undefined,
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
    await cdp.send('Page.navigate', { url: `http://127.0.0.1:${httpPort}/harness` });
    for (let i = 0; i < 50; i++) {
      const ready = await cdp.evalJson(`document.readyState === 'complete' && typeof refreshAccounts === 'function' && typeof setSchedulingStrategy === 'function'`);
      if (ready) break;
      await new Promise((r) => setTimeout(r, 100));
    }
    await new Promise((r) => setTimeout(r, 250));
    const harnessResult = await cdp.evalJson(`(async () => {
      document.getElementById('gwPort').value = '${httpPort}';
      switchTab('accounts', document.getElementById('navAccountsBtn'));
      await refreshStatus();
      await refreshAccounts();
      // Switch to model_routing, edit a route + patrol controls, blur them, and let polling tick BEFORE saving (RV443 R2 P1 #2)
      await setSchedulingStrategy('model_routing');
      const mrVisible = document.getElementById('modelRoutingBox').style.display !== 'none';
      const neonSel = document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]');
      if (neonSel) {
        neonSel.value = 'u0';
        neonSel.dispatchEvent(new Event('change', { bubbles: true }));
        neonSel.blur();
      }
      const intervalSel = document.getElementById('patrolIntervalSelect');
      const idleChk = document.getElementById('patrolIdleOnlyCheck');
      intervalSel.value = '300';
      intervalSel.dispatchEvent(new Event('change', { bubbles: true }));
      intervalSel.blur();
      idleChk.checked = false;
      idleChk.dispatchEvent(new Event('change', { bubbles: true }));
      idleChk.blur();

      // Explicitly simulate a background polling refresh while controls are blurred & unsaved
      await refreshAccounts();
      const survivedPoll = {
        neonVal: document.querySelector('#modelRouteGrid select[data-route-model="gemini-4-neon"]')?.value,
        intervalVal: document.getElementById('patrolIntervalSelect').value,
        idleChecked: document.getElementById('patrolIdleOnlyCheck').checked,
      };

      await saveModelRoutes();
      await saveQuotaPatrolConfig();
      // Toggle patrol on
      await toggleQuotaPatrol();
      // Run patrol once
      await runQuotaPatrolNow();
      // Expand alerts and verify text
      toggleQuotaAlertList();
      const alertItems = document.querySelectorAll('#quotaAlertList .quota-alert-item').length;
      const bodyText = document.getElementById('accountsBody').innerText;
      const overflowDesktop = document.documentElement.scrollWidth > window.innerWidth + 2;
      const routeRows = Array.from(document.querySelectorAll('#modelRouteGrid .model-route-row'));
      const boxRect = document.getElementById('modelRoutingBox').getBoundingClientRect();
      const routeOverflow = routeRows.some(row => {
        const rr = row.getBoundingClientRect();
        const sr = row.querySelector('select')?.getBoundingClientRect();
        return row.scrollWidth > row.clientWidth + 2 || (sr && (sr.right > rr.right + 2 || sr.right > boxRect.right + 2));
      });
      return {
        mrVisible,
        survivedPoll,
        patrolBtn: document.getElementById('patrolToggleBtn').textContent,
        kpiStrategy: document.getElementById('accKpiStrategy').textContent,
        alertItems,
        hasExhaustedChip: bodyText.includes('gemini-4-carbon'),
        overflowDesktop,
        routeOverflow,
      };
    })()`);
    assert.equal(harnessResult.mrVisible, true, 'modelRoutingBox should be visible under model_routing');
    assert.equal(harnessResult.routeOverflow, false, '#modelRouteGrid rows must not overflow card or panel bounds at 1280x820');
    assert.equal(harnessResult.survivedPoll.neonVal, 'u0', 'unsaved model route edit must survive polling refresh after blur');
    assert.equal(harnessResult.survivedPoll.intervalVal, '300', 'unsaved patrol interval edit must survive polling refresh after blur');
    assert.equal(harnessResult.survivedPoll.idleChecked, false, 'unsaved patrol idle-only checkbox must survive polling refresh after blur');
    assert.equal(mockState.patrol.interval_secs, 300, 'saved patrol interval must persist edited value 300');
    assert.equal(mockState.patrol.only_when_idle, false, 'saved patrol only_when_idle must persist edited value false');
    assert.equal(mockState.model_routes['gemini-web-auto'], 'u0', 'saving one route must preserve gemini-web-auto default route');
    assert.equal(mockState.model_routes['*'], 'u1', 'saving one route must preserve wildcard * route');
    assert.equal(mockState.model_routes['gemini-4-carbon'], 'u1', 'saving one route must preserve existing carbon route');
    assert.equal(mockState.model_routes['gemini-4-neon'], 'u0', 'newly edited neon route must be saved');
    assert.equal(harnessResult.kpiStrategy, '按模型分流');
    assert.equal(harnessResult.patrolBtn, '主动巡检: 开');
    assert.ok(harnessResult.alertItems >= 1, 'alert list should render items');
    assert.equal(harnessResult.hasExhaustedChip, true, 'accounts table should show exhausted model chip');
    assert.equal(harnessResult.overflowDesktop, false, 'harness desktop view has horizontal overflow');
    await cdp.screenshot(path.join(evidenceDir, 'harness_accounts_desktop.png'));

    // Acknowledge alerts, then inject a new background patrol alert and verify periodic polling updates the accounts page automatically (P1 #6)
    await cdp.send('Emulation.setDeviceMetricsOverride', { width: 820, height: 720, deviceScaleFactor: 1, mobile: false });
    await new Promise((r) => setTimeout(r, 300));
    const narrowResult = await cdp.evalJson(`(async () => {
      await ackQuotaAlerts(null);
      return {
        alertBadge: document.getElementById('quotaAlertBadge').textContent,
        overflowNarrow: document.documentElement.scrollWidth > window.innerWidth + 2,
      };
    })()`);
    assert.equal(narrowResult.alertBadge, '告警已全部处理');
    assert.equal(narrowResult.overflowNarrow, false, 'harness narrow view has horizontal overflow');

    // Simulate background patrol discovering a new exhaustion while user stays on tab-accounts
    mockState.alerts.unshift({
      id: 'al-bg-2',
      ts: Math.floor(Date.now() / 1000),
      level: 'error',
      kind: 'exhausted',
      account_id: 'u1',
      account_display: 'bob@example.com',
      model: null,
      message: '账号 bob@example.com 后台巡检发现配额耗尽',
      reset_hint: '约 1 小时后重置',
      acknowledged: false,
    });
    mockState.patrol.unacknowledged_alert_count = 1;
    // Wait up to 4s for the 2.5s status/accounts polling timer to automatically update the alert bar without manual click
    let bgSynced = false;
    for (let i = 0; i < 16; i++) {
      await new Promise((r) => setTimeout(r, 300));
      const snap = await cdp.evalJson(`({
        badge: document.getElementById('quotaAlertBadge').textContent,
        headline: document.getElementById('quotaAlertHeadline').textContent,
      })`);
      if (snap.badge.includes('1 条未读告警') && snap.headline.includes('后台巡检发现配额耗尽')) {
        bgSynced = true;
        break;
      }
    }
    assert.equal(bgSynced, true, 'active accounts tab must automatically sync background patrol alerts via polling');
    await cdp.screenshot(path.join(evidenceDir, 'harness_accounts_narrow.png'));

    assert.equal(cdp.exceptions.length, 0, `Unexpected page exceptions: ${cdp.exceptions.join('; ')}`);
    cdp.close();
    console.log('BROWSER_E2E_PASS: prototype + formal harness desktop & narrow viewports verified with 0 exceptions.');
  } finally {
    browser.kill();
    server.close();
    await new Promise((r) => setTimeout(r, 300));
    try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch (_) {}
  }
}

run().catch((err) => {
  console.error(err);
  process.exit(1);
});
