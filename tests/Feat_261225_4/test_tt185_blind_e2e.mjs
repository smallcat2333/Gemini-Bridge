import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

const REPO_ROOT = path.resolve(import.meta.dirname, '..', '..');
const EVIDENCE_DIR = path.join(REPO_ROOT, 'docs', 'feat', 'evidence', 'Feat_261225_4');
fs.mkdirSync(EVIDENCE_DIR, { recursive: true });

function resolveGatewayBinary() {
  const candidates = [
    process.env.GB_BIN,
    path.join(REPO_ROOT, 'target', 'tt185', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, 'target', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, '..', '..', 'target', 'debug', 'gemini-bridge.exe'),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`gemini-bridge.exe not found in: ${candidates.join(', ')}`);
}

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

function findFileRecursive(dir, targetName) {
  if (!fs.existsSync(dir)) return null;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      const found = findFileRecursive(full, targetName);
      if (found) return found;
    } else if (entry.name === targetName) {
      return full;
    }
  }
  return null;
}

function makeWsAccept(key) {
  return crypto.createHash('sha1').update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
}

function sendWsText(socket, text) {
  const payload = Buffer.from(text, 'utf8');
  let header;
  if (payload.length < 126) {
    header = Buffer.from([0x81, payload.length]);
  } else if (payload.length < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(payload.length, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(payload.length), 2);
  }
  socket.write(Buffer.concat([header, payload]));
}

function createWsParser(onMessage) {
  let buf = Buffer.alloc(0);
  return (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 2) {
      const b0 = buf[0];
      const b1 = buf[1];
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let len = b1 & 0x7f;
      let offset = 2;
      if (len === 126) {
        if (buf.length < 4) return;
        len = buf.readUInt16BE(2);
        offset = 4;
      } else if (len === 127) {
        if (buf.length < 10) return;
        len = Number(buf.readBigUInt64BE(2));
        offset = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (buf.length < offset + maskLen + len) return;
      let payload = buf.subarray(offset + maskLen, offset + maskLen + len);
      if (masked) {
        const mask = buf.subarray(offset, offset + 4);
        const unmasked = Buffer.alloc(len);
        for (let i = 0; i < len; i++) unmasked[i] = payload[i] ^ mask[i % 4];
        payload = unmasked;
      }
      buf = buf.subarray(offset + maskLen + len);
      if (opcode === 0x1) onMessage(payload.toString('utf8'));
    }
  };
}

async function createMockCdp(initialTabs = []) {
  let cdpPort = 0;
  let tabSeq = 200;
  const tabs = initialTabs.map((t) => ({ ...t }));
  const state = {
    createdTargets: [],
    navigations: [],
    chatAuthUsers: [],
    quotaErrorOnAuthUser: null,
    slowReplyMs: 0,
    probeBehavior: {}, // authuser -> { loginRequired, models: [{ label, status, detail }], banners: [] }
  };
  const sessionToTarget = new Map();
  const targetToUrl = new Map();
  for (const t of tabs) targetToUrl.set(t.id, t.url);
  const sendCounts = new Map();

  const server = http.createServer((req, res) => {
    if (req.url === '/json/version') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        Browser: 'Chrome/135.0.0.0',
        'Protocol-Version': '1.3',
        'User-Agent': 'Mozilla/5.0 Chrome/135.0.0.0',
        webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/browser/1`,
      }));
      return;
    }
    if (req.url === '/json/list' || req.url === '/json') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(tabs.map((t) => ({
        ...t,
        webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/page/${t.id}`,
      }))));
      return;
    }
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end('{}');
  });

  const openSockets = new Set();
  server.on('upgrade', (req, socket) => {
    openSockets.add(socket);
    socket.on('close', () => openSockets.delete(socket));
    const key = req.headers['sec-websocket-key'];
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\n' +
      'Upgrade: websocket\r\n' +
      'Connection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${makeWsAccept(key)}\r\n\r\n`,
    );
    const urlPath = req.url || '';
    const pageMatch = urlPath.match(/\/devtools\/page\/([^/?]+)/);
    const directTargetId = pageMatch ? pageMatch[1] : null;

    const parse = createWsParser(async (raw) => {
      const msg = JSON.parse(raw);
      const sid = msg.sessionId || directTargetId || 'default';
      const targetId = sessionToTarget.get(sid) || directTargetId || 'default';
      const tabRec = tabs.find((t) => t.id === targetId);
      const currentUrl = targetToUrl.get(targetId) || tabRec?.url || 'https://gemini.google.com/u/0/app';
      const authMatch = currentUrl.match(/\/u\/(\d+)\//);
      const authuser = authMatch ? Number(authMatch[1]) : 0;
      const expr = String(msg.params?.expression || '');

      let result = {};
      if (msg.method === 'Target.createTarget') {
        const id = `tab-${++tabSeq}`;
        const u = msg.params?.url || 'https://gemini.google.com/u/0/app';
        state.createdTargets.push(u);
        tabs.push({ id, type: 'page', title: 'Google Gemini', url: u });
        targetToUrl.set(id, u);
        result = { targetId: id };
      } else if (msg.method === 'Target.closeTarget') {
        const idx = tabs.findIndex((t) => t.id === msg.params?.targetId);
        if (idx >= 0) tabs.splice(idx, 1);
        result = { success: true };
      } else if (msg.method === 'Target.attachToTarget') {
        const newSid = `sess-${msg.params?.targetId || '1'}`;
        sessionToTarget.set(newSid, msg.params?.targetId || '1');
        result = { sessionId: newSid };
      } else if (msg.method === 'Page.navigate') {
        const u = msg.params?.url || '';
        state.navigations.push(u);
        targetToUrl.set(targetId, u);
        const tab = tabs.find((t) => t.id === targetId);
        if (tab) tab.url = u;
        result = { frameId: 'f1' };
      } else if (msg.method === 'Runtime.evaluate') {
        const pb = state.probeBehavior[authuser];
        if (expr.trim() === 'document.readyState') {
          result = { result: { type: 'string', value: 'complete' } };
        } else if (expr.trim() === 'window.location.href' || expr.trim() === 'location.href' || (expr.includes('location.href') && expr.length < 80)) {
          const href = pb?.loginRequired ? 'https://accounts.google.com/ServiceLogin' : currentUrl;
          result = { result: { type: 'string', value: href } };
        } else if (expr.includes('planTier') && expr.includes('banners')) {
          result = {
            result: {
              type: 'object',
              value: {
                loggedIn: !(pb?.loginRequired),
                logged_in: !(pb?.loginRequired),
                email: pb?.loginRequired ? null : `u${authuser}@test.com`,
                planTier: authuser === 0 ? 'AI Ultra' : 'AI Pro',
                banners: pb?.banners || [],
                models: pb?.models || [],
              },
            },
          };
        } else if (expr.includes('div.ql-editor') && !expr.includes('loginRequired') && !expr.includes('getEditorText')) {
          result = { result: { type: 'boolean', value: !(pb?.loginRequired) } };
        } else if (expr.includes('loginRequired')) {
          result = {
            result: {
              type: 'object',
              value: {
                ready: !(pb?.loginRequired),
                captcha: false,
                loginRequired: Boolean(pb?.loginRequired),
                reason: pb?.loginRequired ? 'login required' : '',
              },
            },
          };
        } else if (expr.includes('nodes.length') && expr.includes('model-response')) {
          result = { result: { type: 'number', value: sendCounts.get(targetId) || 0 } };
        } else if (expr.includes('getEditorText') && expr.includes('isEnabled')) {
          const n = (sendCounts.get(targetId) || 0) + 1;
          sendCounts.set(targetId, n);
          state.chatAuthUsers.push(authuser);
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('settleMs') || expr.includes('model-response') || expr.includes('message-content') || expr.includes('markdown')) {
          if (state.slowReplyMs > 0) await new Promise((r) => setTimeout(r, state.slowReplyMs));
          const n = sendCounts.get(targetId) || 1;
          const quotaErr = state.quotaErrorOnAuthUser === authuser;
          const errMsg = "You've reached your limit. Try again after 20:00.";
          const txt = quotaErr ? errMsg : `OK_FROM_U${authuser}_#${n}`;
          result = {
            result: {
              type: 'object',
              value: {
                hasNew: true,
                count: n,
                text: txt,
                markdown: txt,
                html: `<p>${txt}</p>`,
                streaming: false,
                generating: false,
                waitingInput: false,
                pendingCard: null,
                settled: true,
                done: true,
                thinking: false,
                hasCopyBtn: !quotaErr,
                stopped: true,
                quotaExceeded: quotaErr,
                errorText: quotaErr ? errMsg : '',
              },
            },
          };
        } else if (expr.includes('el.focus()') || expr.includes('const expected =')) {
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('bard-mode-menu-button')) {
          result = { result: { type: 'string', value: 'Fast' } };
        } else if (expr.includes('__gbThinkingHookInstalled')) {
          result = { result: { type: 'number', value: 0 } };
        } else if (expr.includes('temp-chat-button')) {
          result = { result: { type: 'boolean', value: false } };
        } else {
          result = { result: { type: 'boolean', value: true } };
        }
      }

      const reply = { id: msg.id, result };
      if (msg.sessionId) reply.sessionId = msg.sessionId;
      try { sendWsText(socket, JSON.stringify(reply)); } catch {}
    });
    socket.on('error', () => {});
    socket.on('data', parse);
  });

  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  cdpPort = server.address().port;
  return {
    port: cdpPort,
    tabs,
    state,
    close: () => new Promise((r) => {
      for (const s of openSockets) { try { s.destroy(); } catch {} }
      openSockets.clear();
      server.closeAllConnections?.();
      server.close(r);
    }),
  };
}

async function startGateway({ tmpRoot, cdpPort, apiKey = null, extraArgs = [] }) {
  const bin = resolveGatewayBinary();
  const gwPort = await getFreePort();
  const args = ['serve', '--port', String(gwPort), '--cdp-port', String(cdpPort), '--permission-mode', 'bypass'];
  if (apiKey) args.push('--api-key', apiKey);
  args.push(...extraArgs);

  const child = spawn(bin, args, {
    env: {
      ...process.env,
      USERPROFILE: tmpRoot,
      HOME: tmpRoot,
      APPDATA: tmpRoot,
      LOCALAPPDATA: tmpRoot,
      TEMP: tmpRoot,
      TMP: tmpRoot,
    },
    windowsHide: true,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stderrBuf = '';
  child.stderr.on('data', (d) => { stderrBuf += d.toString('utf8'); });

  const headers = apiKey ? { Authorization: `Bearer ${apiKey}` } : {};
  let ready = false;
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${gwPort}/api/status`, { headers });
      if (r.status === 200 || r.status === 401) { ready = true; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  if (!ready) {
    child.kill();
    throw new Error(`Gateway failed to start on ${gwPort}: ${stderrBuf}`);
  }
  return {
    port: gwPort,
    baseUrl: `http://127.0.0.1:${gwPort}`,
    getStderr: () => stderrBuf,
    stop: async () => {
      try { child.kill(); } catch {}
      await new Promise((r) => setTimeout(r, 250));
    },
  };
}

async function apiJson(gw, method, ep, body = null, headers = {}, timeoutMs = 25000) {
  const h = { ...headers };
  if (body !== null) h['Content-Type'] = 'application/json';
  let resp;
  try {
    resp = await fetch(`${gw.baseUrl}${ep}`, {
      method,
      headers: h,
      body: body !== null ? JSON.stringify(body) : undefined,
      signal: AbortSignal.timeout(timeoutMs),
    });
  } catch (e) {
    throw new Error(`apiJson ${method} ${ep} (${JSON.stringify(body)?.slice(0, 120)}) failed: ${e?.name}: ${e?.message} | stderr=${gw.getStderr().slice(-400)}`);
  }
  const text = await resp.text();
  let json = null;
  try { json = JSON.parse(text); } catch {}
  return { status: resp.status, json, text };
}

test('TT185-1 [AC1]: v1 compat, atomic persistence, cooldown/model-limit restart recovery & expiry cleanup', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt185-persist-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const r0 = await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    assert.equal(r0.status, 200);
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    assert.ok(accountsPath, `accounts.json not found under ${tmpRoot}`);
    const accountsDir = path.dirname(accountsPath);

    // Zero leftover temp files
    const tmpFiles0 = fs.readdirSync(accountsDir).filter((f) => f !== 'accounts.json' && (f.includes('.tmp') || f.includes('accounts.json.')));
    assert.equal(tmpFiles0.length, 0, `Temp files left: ${tmpFiles0.join(', ')}`);

    // Strict v1 schema with auto_relay=false
    fs.writeFileSync(accountsPath, JSON.stringify({
      accounts: [
        { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@example.com', plan_tier: 'AI Ultra', enabled: true, priority: 0 },
        { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@example.com', plan_tier: 'AI Pro', enabled: true, priority: 1 },
      ],
      active_account_id: 'u1',
      auto_relay: false,
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const v1Acc = await apiJson(gw, 'GET', '/api/accounts');
    assert.equal(v1Acc.status, 200);
    assert.equal(v1Acc.json.active_account_id, 'u1');
    assert.equal(v1Acc.json.auto_relay, false);
    assert.equal(v1Acc.json.strategy, 'relay');
    assert.equal(v1Acc.json.patrol.enabled, false);
    assert.equal(v1Acc.json.patrol.interval_secs, 600);
    assert.equal(v1Acc.json.patrol.only_when_idle, true);

    // Seed both account-level cooldown (u0 unexpired) + expired cooldown/model (u1) -> restart
    await gw.stop();
    const now = Math.floor(Date.now() / 1000);
    const disk = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
    disk.runtime_states = {
      u0: {
        status: 'cooldown',
        cooldown_until_ts: now + 1800,
        exhausted_models: {
          'gemini-4-carbon': { until_ts: now + 1200, reset_hint: '预计 21:00 重置' },
          'gemini-4-helium': { until_ts: now - 600, reset_hint: '已过期' },
        },
        reset_hint: '预计 21:00 重置',
      },
      u1: {
        status: 'cooldown',
        cooldown_until_ts: now - 300,
        exhausted_models: {
          'gemini-4-neon': { until_ts: now - 100, reset_hint: '已过期' },
        },
        reset_hint: '已过期',
      },
    };
    fs.writeFileSync(accountsPath, JSON.stringify(disk, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const accRestored = await apiJson(gw, 'GET', '/api/accounts');
    assert.equal(accRestored.status, 200);
    const u0R = accRestored.json.accounts.find((a) => a.id === 'u0');
    const u1R = accRestored.json.accounts.find((a) => a.id === 'u1');
    assert.equal(u0R.status, 'cooldown', `u0 should stay in cooldown, got ${u0R.status}`);
    assert.ok((u0R.cooldown_remaining_secs || 0) > 0, 'u0 cooldown_remaining_secs should be > 0');
    assert.deepEqual(u0R.exhausted_models, ['gemini-4-carbon'], 'u0 should keep only unexpired exhausted model');
    assert.equal(u1R.status, 'ready', `u1 with expired cooldown must recover to ready, got ${u1R.status}`);
    assert.equal((u1R.exhausted_models || []).length, 0, 'u1 expired models must be cleaned');
    assert.equal(u1R.cooldown_remaining_secs || 0, 0);

    // Reset u0 quota & verify atomic persistence across restart
    const reset = await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u0' });
    assert.equal(reset.status, 200);
    const tmpFiles1 = fs.readdirSync(accountsDir).filter((f) => f !== 'accounts.json' && (f.includes('.tmp') || f.includes('accounts.json.')));
    assert.equal(tmpFiles1.length, 0, `Temp files left after reset: ${tmpFiles1.join(', ')}`);

    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const accAfterReset = await apiJson(gw, 'GET', '/api/accounts');
    const u0AfterReset = accAfterReset.json.accounts.find((a) => a.id === 'u0');
    assert.equal(u0AfterReset.status, 'ready');
    assert.equal((u0AfterReset.exhausted_models || []).length, 0);
    assert.equal(u0AfterReset.cooldown_remaining_secs || 0, 0);
    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT185-2 [AC2]: model_routing (exact + gemini-web-auto + *), single-model isolation, auto_relay fallback & concurrent load_balance', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt185-sched-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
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
      strategy: 'relay',
      model_routes: {},
      runtime_states: {},
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    // Validation
    assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'bogus' })).status, 400);
    assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'missing-acc' },
    })).status, 400);

    // Save exact + gemini-web-auto + wildcard * routes and verify restart persistence
    const setMr = await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'u1', 'gemini-web-auto': 'u0', '*': 'u1' },
    });
    assert.equal(setMr.status, 200, `set model_routing failed: ${setMr.text}`);

    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const strat = await apiJson(gw, 'GET', '/api/accounts/strategy');
    assert.equal(strat.status, 200);
    assert.equal(strat.json.strategy, 'model_routing');
    assert.equal(strat.json.model_routes['gemini-4-carbon'], 'u1');
    assert.equal(strat.json.model_routes['gemini-web-auto'], 'u0');
    assert.equal(strat.json.model_routes['*'], 'u1');

    // Exact route -> u1, unmapped model hits wildcard * -> u1, gemini-web-auto -> u0
    cdp.state.chatAuthUsers.length = 0;
    const rAuto = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: 'auto route' }],
    }, { 'x-session-id': 'tt185-auto' });
    assert.equal(rAuto.status, 200, `rAuto failed: ${rAuto.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'gemini-web-auto should route to u0');

    const rWild = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-helium',
      messages: [{ role: 'user', content: 'wildcard route' }],
    }, { 'x-session-id': 'tt185-wild' });
    assert.equal(rWild.status, 200, `rWild failed: ${rWild.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 1, 'unmapped model should hit wildcard * -> u1');

    // Single-model exhaustion on u1 (gemini-4-carbon): fallback to u0 when auto_relay=true, block when false, keep neon on u1
    await gw.stop();
    const disk = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
    disk.runtime_states = {
      u1: {
        status: 'ready',
        cooldown_until_ts: null,
        exhausted_models: { 'gemini-4-carbon': { until_ts: Math.floor(Date.now() / 1000) + 3600, reset_hint: 'limit' } },
      },
    };
    fs.writeFileSync(accountsPath, JSON.stringify(disk, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    cdp.state.chatAuthUsers.length = 0;
    const rFb = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'fallback' }],
    }, { 'x-session-id': 'tt185-fb' });
    assert.equal(rFb.status, 200, `rFb failed: ${rFb.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'exhausted u1 carbon with auto_relay=true must fallback to u0');

    const rNeon = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-neon',
      messages: [{ role: 'user', content: 'neon on u1' }],
    }, { 'x-session-id': 'tt185-neon' });
    assert.equal(rNeon.status, 200, `rNeon failed: ${rNeon.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 1, 'healthy neon on u1 must still route to u1 via *');

    await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: false });
    cdp.state.chatAuthUsers.length = 0;
    const rNoRelay = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'no relay' }],
    }, { 'x-session-id': 'tt185-norelay' });
    assert.notEqual(cdp.state.chatAuthUsers.at(-1), 0, `auto_relay=false must not silently relay to u0 (status=${rNoRelay.status})`);
    await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: true });

    // Concurrent load_balance: 2 simultaneous slow requests should split 1 on u0 and 1 on u1, then in_flight -> 0
    await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u1' });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'load_balance' });
    cdp.state.chatAuthUsers.length = 0;
    cdp.state.slowReplyMs = 600;
    const t0 = Date.now();
    const [c1, c2] = await Promise.all([
      apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-helium',
        messages: [{ role: 'user', content: 'concurrent 1' }],
      }, { 'x-session-id': 'tt185-conc-1' }).catch((e) => ({ status: 0, err: String(e), ms: Date.now() - t0 })),
      apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-helium',
        messages: [{ role: 'user', content: 'concurrent 2' }],
      }, { 'x-session-id': 'tt185-conc-2' }).catch((e) => ({ status: 0, err: String(e), ms: Date.now() - t0 })),
    ]);
    cdp.state.slowReplyMs = 0;
    if (c1.status !== 200 || c2.status !== 200) {
      console.log('TT185-2 conc failure:', JSON.stringify({ c1, c2, chatAuthUsers: cdp.state.chatAuthUsers, stderr: gw.getStderr().slice(-600) }));
    }
    assert.equal(c1.status, 200, `c1 failed: ${JSON.stringify(c1)}`);
    assert.equal(c2.status, 200, `c2 failed: ${JSON.stringify(c2)}`);
    const sortedHits = [...cdp.state.chatAuthUsers].sort();
    assert.deepEqual(sortedHits, [0, 1], `2 concurrent load_balance requests should hit both u0 and u1, got ${JSON.stringify(cdp.state.chatAuthUsers)}`);

    const postConc = await apiJson(gw, 'GET', '/api/accounts');
    for (const acc of postConc.json.accounts) {
      assert.equal(acc.in_flight, 0, `account ${acc.id} in_flight must return to 0 after completion`);
    }

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT185-3 [AC3]: Proactive patrol validation, zero-flash reuse, model_limited/recovery/login_required alerts & busy skip', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt185-patrol-'));
  const cdp = await createMockCdp([]);
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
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
      strategy: 'relay',
      model_routes: {},
      runtime_states: {},
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    // Boundary validation
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 59 })).status, 400);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 86401 })).status, 400);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 60 })).status, 200);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 86400 })).status, 200);
    assert.equal((await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: true, interval_secs: 300, only_when_idle: true })).status, 200);

    // Persistence across restart
    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const pAfter = await apiJson(gw, 'GET', '/api/quota/patrol');
    const pObj = pAfter.json.patrol || pAfter.json;
    assert.equal(pObj.enabled, true);
    assert.equal(pObj.interval_secs, 300);
    assert.equal(pObj.only_when_idle, true);

    // Zero open tabs -> silent patrol does NOT create new targets (no flashing)
    cdp.state.createdTargets.length = 0;
    const runNoTab = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(runNoTab.status, 200);
    assert.equal(cdp.state.createdTargets.length, 0, 'Headed silent patrol must not create targets when 0 idle tabs exist');

    // Add idle Gemini tabs for u0 and u1 -> patrol reuses them without Target.createTarget
    cdp.tabs.push(
      { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
      { id: 'idle-1', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/1/app' },
    );
    cdp.state.createdTargets.length = 0;
    // Simulate u0 having Pro (gemini-4-carbon) limited & u1 needing login
    cdp.state.probeBehavior[0] = {
      loginRequired: false,
      models: [
        { label: 'Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 21:00' },
        { label: 'Fast', modelId: 'gemini-4-helium', status: 'available', note: null },
      ],
    };
    cdp.state.probeBehavior[1] = {
      loginRequired: true,
      models: [],
    };
    const run1 = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(run1.status, 200);
    assert.equal(cdp.state.createdTargets.length, 0, 'Patrol with idle tabs must reuse tabs without creating targets');
    const acc1 = await apiJson(gw, 'GET', '/api/accounts');
    const u0After1 = acc1.json.accounts.find((a) => a.id === 'u0');
    const u1After1 = acc1.json.accounts.find((a) => a.id === 'u1');
    assert.ok(
      (u0After1.exhausted_models || []).length >= 1 && (acc1.json.alerts || []).some((al) => al.account_id === 'u0'),
      `u0 limited model should reflect in exhausted_models and alerts, got u0=${JSON.stringify(u0After1)}, alerts=${JSON.stringify(acc1.json.alerts)}`,
    );
    assert.ok(
      u1After1.status === 'login_required' || (acc1.json.alerts || []).some((al) => al.kind === 'login_required'),
      `u1 loginRequired should reflect in status or alerts, got status=${u1After1.status}, alerts=${JSON.stringify(acc1.json.alerts)}`,
    );

    // Now simulate u0 recovering all models to available + u1 logged in -> patrol should emit recovery / clear limit
    cdp.state.probeBehavior[0] = {
      loginRequired: false,
      models: [
        { label: 'Pro', modelId: 'gemini-4-carbon', status: 'available', note: null },
        { label: 'Fast', modelId: 'gemini-4-helium', status: 'available', note: null },
      ],
    };
    cdp.state.probeBehavior[1] = {
      loginRequired: false,
      models: [
        { label: 'Pro', modelId: 'gemini-4-carbon', status: 'available', note: null },
        { label: 'Fast', modelId: 'gemini-4-helium', status: 'available', note: null },
      ],
    };
    const run2 = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(run2.status, 200);
    const acc2 = await apiJson(gw, 'GET', '/api/accounts');
    const u0After2 = acc2.json.accounts.find((a) => a.id === 'u0');
    const u1After2 = acc2.json.accounts.find((a) => a.id === 'u1');
    assert.equal(u0After2.status, 'ready', `u0 should recover to ready, got ${u0After2.status}`);
    assert.equal((u0After2.exhausted_models || []).length, 0, 'u0 exhausted_models should clear on recovery');
    assert.equal(u1After2.status, 'ready', `u1 should recover to ready, got ${u1After2.status}`);

    // Ack all alerts -> unread count becomes 0 and persists across restart
    const ack = await apiJson(gw, 'POST', '/api/quota/alerts/ack', {});
    assert.equal(ack.status, 200);
    assert.equal((await apiJson(gw, 'GET', '/api/status')).json.stats.quota_alert_count, 0);
    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    assert.equal((await apiJson(gw, 'GET', '/api/status')).json.stats.quota_alert_count, 0);

    // Busy skip while chat is in flight
    cdp.state.slowReplyMs = 1800;
    const inflight = apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-helium',
      messages: [{ role: 'user', content: 'busy skip test' }],
    }, { 'x-session-id': 'tt185-busy' });
    await new Promise((r) => setTimeout(r, 400));
    const busyRun = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(busyRun.status, 200);
    const outcome = String(busyRun.json.outcome || busyRun.json.patrol?.last_outcome || '');
    assert.ok(outcome.includes('busy') || outcome.includes('skip'), `Expected busy/skip outcome, got: ${JSON.stringify(busyRun.json)}`);
    assert.equal((await inflight).status, 200);

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT185-4 [AC4]: Auth matrix + Real Gateway (--api-key) Headless Edge UI E2E (route preservation, unknown badge, desktop & narrow)', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt185-ui-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
  ]);
  const apiKey = 'tt185-secret-key-2026';

  let gw = await startGateway({ tmpRoot, cdpPort: cdp.port, apiKey });
  try {
    // 1. Auth matrix
    const st = await apiJson(gw, 'GET', '/api/status');
    assert.equal(st.status, 200);
    assert.equal(st.json.auth_required, true);

    const endpoints = [
      ['GET', '/api/accounts', null],
      ['GET', '/api/quota', null],
      ['GET', '/api/accounts/strategy', null],
      ['POST', '/api/accounts/strategy', { strategy: 'relay' }],
      ['GET', '/api/quota/patrol', null],
      ['POST', '/api/quota/patrol', { enabled: false, interval_secs: 600, only_when_idle: true }],
      ['POST', '/api/quota/patrol/run', {}],
      ['POST', '/api/quota/alerts/ack', {}],
    ];
    for (const [method, ep, body] of endpoints) {
      assert.equal((await apiJson(gw, method, ep, body)).status, 401, `${method} ${ep} no key -> 401`);
      assert.equal((await apiJson(gw, method, ep, body, { Authorization: 'Bearer bad' })).status, 401, `${method} ${ep} bad key -> 401`);
      assert.equal((await apiJson(gw, method, ep, body, { Authorization: `Bearer ${apiKey}` })).status, 200, `${method} ${ep} Bearer -> 200`);
      assert.equal((await apiJson(gw, method, ep, body, { 'x-api-key': apiKey })).status, 200, `${method} ${ep} x-api-key -> 200`);
    }

    const browserBin = findBrowser();
    if (!browserBin) return;

    // Seed accounts with gemini-web-auto & * routes + unknown quota_report model + exhausted model + unread alert
    await gw.stop();
    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    const futureTs = Math.floor(Date.now() / 1000) + 1800;
    fs.writeFileSync(accountsPath, JSON.stringify({
      version: 2,
      accounts: [
        { id: 'u0', label: '主账号', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'main@example.com', plan_tier: 'AI Ultra', enabled: true, priority: 0 },
        { id: 'u1', label: '备账号', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'backup@example.com', plan_tier: 'AI Pro', enabled: true, priority: 1 },
      ],
      active_account_id: 'u0',
      auto_relay: true,
      strategy: 'model_routing',
      model_routes: { 'gemini-web-auto': 'u0', '*': 'u1', 'gemini-4-carbon': 'u1' },
      patrol: { enabled: false, interval_secs: 600, only_when_idle: true },
      runtime_states: {
        u0: {
          status: 'cooldown',
          cooldown_until_ts: null,
          exhausted_models: { 'gemini-4-carbon': { until_ts: futureTs, reset_hint: '预计 21:00 重置' } },
          reset_hint: '预计 21:00 重置',
          quota_report: {
            account_id: 'u0',
            authuser: 0,
            checked_at: Math.floor(Date.now() / 1000) - 10,
            logged_in: true,
            email: 'main@example.com',
            plan_tier: 'AI Ultra',
            active_model: 'gemini-4-carbon',
            models: [
              { label: 'Gemini 4 Carbon', model_id: 'gemini-4-carbon', status: 'limited', note: '预计 21:00 重置' },
              { label: 'Gemini 4 Neon', model_id: 'gemini-4-neon', status: 'unknown', note: '未检测到明确配额标记' },
            ],
            banners: [],
            reset_hint: '预计 21:00 重置',
          },
        },
      },
      alerts: [
        {
          id: 'tt185-al-1',
          ts: Math.floor(Date.now() / 1000) - 20,
          level: 'warn',
          kind: 'model_limited',
          account_id: 'u0',
          account_display: 'main@example.com',
          model: 'gemini-4-carbon',
          message: '主账号 gemini-4-carbon 触发限额冷却',
          reset_hint: '预计 21:00 重置',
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
    const browserProfile = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt185-edge-'));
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
      assert.ok(pageWs, 'headless browser CDP did not start');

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

      const desktopRes = await evalJson(`(async () => {
        document.getElementById('gwPort').value = '${gw.port}';
        const keyInput = document.getElementById('gwApiKeyInput') || document.querySelector('[data-testid="gw-api-key-input"]');
        if (keyInput) {
          keyInput.value = '${apiKey}';
          keyInput.dispatchEvent(new Event('input', { bubbles: true }));
          keyInput.dispatchEvent(new Event('change', { bubbles: true }));
        }
        if (typeof saveGwApiKey === 'function') await saveGwApiKey();
        switchTab('accounts', document.getElementById('navAccountsBtn'));
        await refreshStatus();
        await refreshAccounts();

        // Verify modelRoutingBox displays gemini-web-auto and * and preserves them when saving a single model route
        const mrHtml = document.getElementById('modelRoutingBox').innerText;
        const selHelium = document.querySelector('#modelRoutingBox select[data-model="gemini-4-helium"]');
        if (selHelium) {
          selHelium.value = 'u0';
          selHelium.dispatchEvent(new Event('change', { bubbles: true }));
        }
        if (typeof saveModelRoutes === 'function') await saveModelRoutes();

        await toggleQuotaPatrol();
        toggleQuotaAlertList();

        const fullTabText = document.getElementById('tab-accounts').innerText;
        return {
          mrVisible: document.getElementById('modelRoutingBox').style.display !== 'none',
          mrDisplay: document.getElementById('modelRoutingBox').style.display,
          kpiStrategy: document.getElementById('accKpiStrategy').textContent,
          mrHasAuto: mrHtml.includes('gemini-web-auto') || mrHtml.includes('默认'),
          mrHasWildcard: mrHtml.includes('*') || mrHtml.includes('通配'),
          hasUnknownBadge: fullTabText.includes('待确认') || fullTabText.includes('unknown'),
          hasExhausted: document.getElementById('accountsBody').innerText.includes('gemini-4-carbon'),
          overflowDesktop: document.documentElement.scrollWidth > window.innerWidth + 2,
          accCountText: document.getElementById('accKpiCount').textContent,
          exceptionsCount: window.__gbErrs || 0,
        };
      })()`);

      assert.equal(desktopRes.mrVisible, true, `modelRoutingBox not visible: ${JSON.stringify(desktopRes)}`);
      assert.equal(desktopRes.hasExhausted, true);
      assert.equal(desktopRes.hasUnknownBadge, true, 'unknown model quota status should render 待确认 badge');
      assert.equal(desktopRes.overflowDesktop, false, 'desktop 1280x820 must have 0 horizontal overflow');

      // Verify backend preserved gemini-web-auto & * routes after UI saveModelRoutes()!
      const stratAfterUiSave = await apiJson(gw, 'GET', '/api/accounts/strategy', null, { Authorization: `Bearer ${apiKey}` });
      assert.equal(stratAfterUiSave.json.model_routes['gemini-web-auto'], 'u0', 'UI saveModelRoutes must preserve gemini-web-auto route');
      assert.equal(stratAfterUiSave.json.model_routes['*'], 'u1', 'UI saveModelRoutes must preserve * wildcard route');

      const shotDesktop = await send('Page.captureScreenshot', { format: 'png' });
      fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt185_real_gw_desktop.png'), Buffer.from(shotDesktop.data, 'base64'));

      // Narrow viewport 820x720 + ack alerts
      await send('Emulation.setDeviceMetricsOverride', { width: 820, height: 720, deviceScaleFactor: 1, mobile: false });
      await new Promise((r) => setTimeout(r, 250));
      const narrowRes = await evalJson(`(async () => {
        await ackQuotaAlerts(null);
        return {
          overflowNarrow: document.documentElement.scrollWidth > window.innerWidth + 2,
        };
      })()`);
      assert.equal(narrowRes.overflowNarrow, false, 'narrow 820x720 must have 0 horizontal overflow');
      const shotNarrow = await send('Page.captureScreenshot', { format: 'png' });
      fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt185_real_gw_narrow.png'), Buffer.from(shotNarrow.data, 'base64'));

      const statusAfterAck = await apiJson(gw, 'GET', '/api/status', null, { Authorization: `Bearer ${apiKey}` });
      assert.equal(statusAfterAck.json.stats.quota_alert_count, 0);
      assert.equal(exceptions.length, 0, `Browser exceptions: ${exceptions.join('; ')}`);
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
