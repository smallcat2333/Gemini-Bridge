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
    path.join(REPO_ROOT, 'target', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, '..', '..', 'target', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, 'target', 'release', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, '..', '..', 'target', 'release', 'gemini-bridge.exe'),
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
  let tabSeq = 100;
  const tabs = initialTabs.map((t) => ({ ...t }));
  const state = {
    createdTargets: [],
    navigations: [],
    chatAuthUsers: [],
    quotaErrorOnAuthUser: null,
    slowReplyMs: 0,
    probeBehavior: {}, // authuser (number) -> { loginRequired, models: [{ label, status, detail }] }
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
      `Sec-WebSocket-Accept: ${makeWsAccept(key)}\r\n\r\n`
    );
    const urlPath = req.url || '';
    const pageMatch = urlPath.match(/\/devtools\/page\/([^/?]+)/);
    const directTargetId = pageMatch ? pageMatch[1] : null;

    const parse = createWsParser(async (raw) => {
      const msg = JSON.parse(raw);
      const sid = msg.sessionId || directTargetId || 'default';
      const targetId = sessionToTarget.get(sid) || directTargetId || 'default';
      const currentUrl = targetToUrl.get(targetId) || 'https://gemini.google.com/u/0/app';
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
        if (expr.trim() === 'document.readyState') {
          result = { result: { type: 'string', value: 'complete' } };
        } else if (expr.trim() === 'window.location.href') {
          const pb = state.probeBehavior[authuser];
          const href = pb?.loginRequired ? 'https://accounts.google.com/ServiceLogin' : currentUrl;
          result = { result: { type: 'string', value: href } };
        } else if (expr.includes('accounts.google.com') && expr.includes('loggedIn')) {
          const pb = state.probeBehavior[authuser];
          result = {
            result: {
              type: 'object',
              value: {
                loggedIn: !(pb?.loginRequired),
                email: pb?.loginRequired ? null : `u${authuser}@test.com`,
                planTier: 'AI Pro',
                banners: [],
                models: [],
              },
            },
          };
        } else if (expr.includes('loginRequired')) {
          const pb = state.probeBehavior[authuser];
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

test('TT176-1 [AC4]: API Key auth matrix on all account & patrol management endpoints', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt176-auth-'));
  const cdp = await createMockCdp();
  const apiKey = 'tt176-secret-key-999';
  const gw = await startGateway({ tmpRoot, cdpPort: cdp.port, apiKey });
  try {
    // /api/status is the public health endpoint and must report auth_required: true
    const stResp = await fetch(`${gw.baseUrl}/api/status`);
    assert.equal(stResp.status, 200);
    const stJson = await stResp.json();
    assert.equal(stJson.auth_required, true, '/api/status must report auth_required: true when --api-key is set');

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
      const initBase = {
        method,
        headers: body ? { 'Content-Type': 'application/json' } : {},
        body: body ? JSON.stringify(body) : undefined,
      };
      // 1. Missing key -> 401
      const rNoKey = await fetch(`${gw.baseUrl}${ep}`, initBase);
      assert.equal(rNoKey.status, 401, `${method} ${ep} without key must return 401, got ${rNoKey.status}`);

      // 2. Wrong key -> 401
      const rBadKey = await fetch(`${gw.baseUrl}${ep}`, {
        ...initBase,
        headers: { ...initBase.headers, Authorization: 'Bearer wrong-key' },
      });
      assert.equal(rBadKey.status, 401, `${method} ${ep} with wrong key must return 401, got ${rBadKey.status}`);

      // 3. Valid Bearer -> 200
      const rBearer = await fetch(`${gw.baseUrl}${ep}`, {
        ...initBase,
        headers: { ...initBase.headers, Authorization: `Bearer ${apiKey}` },
      });
      assert.equal(rBearer.status, 200, `${method} ${ep} with Bearer key must return 200, got ${rBearer.status}`);

      // 4. Valid x-api-key -> 200
      const rXKey = await fetch(`${gw.baseUrl}${ep}`, {
        ...initBase,
        headers: { ...initBase.headers, 'x-api-key': apiKey },
      });
      assert.equal(rXKey.status, 200, `${method} ${ep} with x-api-key must return 200, got ${rXKey.status}`);
    }
  } finally {
    await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

async function apiJson(gw, method, ep, body = null, headers = {}, timeoutMs = 12000) {
  const h = { ...headers };
  if (body !== null) h['Content-Type'] = 'application/json';
  const resp = await fetch(`${gw.baseUrl}${ep}`, {
    method,
    headers: h,
    body: body !== null ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await resp.text();
  let json = null;
  try { json = JSON.parse(text); } catch {}
  return { status: resp.status, json, text };
}

test('TT176-2 [AC1]: v1 backward compat, atomic persistence (no .tmp residue), cooldown/model-limit restart recovery & expiry cleanup', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt176-persist-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    // Step A: discover accounts.json location by starting once and saving strategy
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const r0 = await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    assert.equal(r0.status, 200);
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    assert.ok(accountsPath, `accounts.json was not written under ${tmpRoot}`);
    const accountsDir = path.dirname(accountsPath);

    // Check zero leftover temp files in accountsDir
    const leftover0 = fs.readdirSync(accountsDir).filter((f) => f !== 'accounts.json' && (f.includes('.tmp') || f.includes('accounts.json.')));
    assert.equal(leftover0.length, 0, `Unexpected temp files left in ${accountsDir}: ${leftover0.join(', ')}`);

    // Step B: Write a strict v1 accounts.json (NO strategy, model_routes, patrol, runtime_states, alerts; auto_relay: false)
    const v1Payload = {
      accounts: [
        {
          id: 'u0',
          label: 'Alpha',
          authuser: 0,
          app_url: 'https://gemini.google.com/u/0/app',
          email: 'alpha@example.com',
          plan_tier: 'AI Ultra',
          enabled: true,
          priority: 0,
        },
        {
          id: 'u1',
          label: 'Beta',
          authuser: 1,
          app_url: 'https://gemini.google.com/u/1/app',
          email: 'beta@example.com',
          plan_tier: 'AI Pro',
          enabled: true,
          priority: 1,
        },
      ],
      active_account_id: 'u1',
      auto_relay: false,
    };
    fs.writeFileSync(accountsPath, JSON.stringify(v1Payload, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const accV1 = await apiJson(gw, 'GET', '/api/accounts');
    assert.equal(accV1.status, 200);
    assert.equal(accV1.json.accounts.length, 2, 'v1 accounts must be preserved');
    assert.equal(accV1.json.active_account_id, 'u1', 'v1 active_account_id must be preserved');
    assert.equal(accV1.json.auto_relay, false, 'v1 auto_relay=false must be restored on restart');
    assert.equal(accV1.json.strategy, 'relay', 'v1 default strategy should be relay');
    assert.equal(accV1.json.patrol.enabled, false, 'v1 default patrol.enabled should be false');
    assert.equal(accV1.json.patrol.interval_secs, 600, 'v1 default patrol.interval_secs should be 600');
    assert.equal(accV1.json.patrol.only_when_idle, true, 'v1 default patrol.only_when_idle should be true');

    // Step C: Trigger a real quota error on u1 for model gemini-4-carbon via /v1/chat/completions
    cdp.state.quotaErrorOnAuthUser = 1;
    const chatErr = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'trigger quota limit' }],
      stream: false,
    });
    // Regardless of HTTP error status, u1 should now be marked limited/cooldown and persisted to accounts.json
    const accAfterQuota = await apiJson(gw, 'GET', '/api/accounts');
    assert.equal(accAfterQuota.status, 200);
    const u1After = accAfterQuota.json.accounts.find((a) => a.id === 'u1');
    assert.ok(u1After, 'u1 must exist');
    const u1Limited = (u1After.exhausted_models || []).includes('gemini-4-carbon') || (u1After.cooldown_remaining_secs || 0) > 0;
    assert.equal(u1Limited, true, `u1 should be marked exhausted/cooldown after quota error, got: ${JSON.stringify(u1After)} (chatResp=${chatErr.status})`);
    assert.ok((accAfterQuota.json.alerts || []).length >= 1, 'quota error must generate at least 1 alert');

    // Verify atomic write left no temp files
    const leftover1 = fs.readdirSync(accountsDir).filter((f) => f !== 'accounts.json' && (f.includes('.tmp') || f.includes('accounts.json.')));
    assert.equal(leftover1.length, 0, `Temp files left after quota write: ${leftover1.join(', ')}`);

    // Step D: Restart gateway and verify unexpired exhaustion/cooldown is restored
    await gw.stop();
    const persistedRaw = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
    assert.ok(persistedRaw.runtime_states || persistedRaw.version >= 2, 'accounts.json should persist v2 runtime_states');

    cdp.state.quotaErrorOnAuthUser = null;
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const accRestart = await apiJson(gw, 'GET', '/api/accounts');
    assert.equal(accRestart.status, 200);
    const u1Restart = accRestart.json.accounts.find((a) => a.id === 'u1');
    const u1StillLimited = (u1Restart.exhausted_models || []).includes('gemini-4-carbon') || (u1Restart.cooldown_remaining_secs || 0) > 0;
    assert.equal(u1StillLimited, true, `u1 limit must persist across restart, got: ${JSON.stringify(u1Restart)}`);
    if ((u1Restart.exhausted_models || []).includes('gemini-4-carbon')) {
      assert.ok((u1Restart.exhausted_model_details || []).some((d) => d.model_id === 'gemini-4-carbon' && d.remaining_secs > 0), 'exhausted_model_details must include positive remaining_secs');
    }

    // Step E: Seed expired cooldown & expired model limit alongside unexpired one, restart, verify expired cleaned up
    await gw.stop();
    const pastTs = Math.floor(Date.now() / 1000) - 3600;
    const futureTs = Math.floor(Date.now() / 1000) + 3600;
    const diskJson = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
    diskJson.runtime_states = diskJson.runtime_states || {};
    // u0: only expired cooldown + expired model limit -> must recover to ready!
    diskJson.runtime_states.u0 = {
      status: 'cooldown',
      cooldown_until_ts: pastTs,
      exhausted_models: {
        'gemini-4-carbon': { until_ts: pastTs, reset_hint: 'expired hint' },
      },
      reset_hint: 'expired hint',
    };
    // u1: 1 expired model + 1 unexpired model -> expired cleaned, unexpired kept!
    diskJson.runtime_states.u1 = {
      status: 'cooldown',
      cooldown_until_ts: null,
      exhausted_models: {
        'gemini-4-helium': { until_ts: pastTs, reset_hint: 'old' },
        'gemini-4-carbon': { until_ts: futureTs, reset_hint: '预计 21:00 重置' },
      },
      reset_hint: '预计 21:00 重置',
    };
    fs.writeFileSync(accountsPath, JSON.stringify(diskJson, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const accExp = await apiJson(gw, 'GET', '/api/accounts');
    assert.equal(accExp.status, 200);
    const u0Exp = accExp.json.accounts.find((a) => a.id === 'u0');
    const u1Exp = accExp.json.accounts.find((a) => a.id === 'u1');
    assert.equal(u0Exp.status, 'ready', `u0 with expired cooldown must recover to ready, got ${u0Exp.status}`);
    assert.equal((u0Exp.exhausted_models || []).length, 0, 'u0 expired exhausted_models must be cleaned');
    assert.equal(u0Exp.cooldown_remaining_secs || 0, 0, 'u0 expired cooldown must be 0');
    assert.deepEqual(u1Exp.exhausted_models, ['gemini-4-carbon'], `u1 must keep only unexpired model, got ${JSON.stringify(u1Exp.exhausted_models)}`);

    // Step F: Reset u1 quota via API and verify reset persists across restart
    const resetRes = await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u1' });
    assert.equal(resetRes.status, 200, `reset quota failed: ${resetRes.status} ${resetRes.text}`);
    await gw.stop();

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const accPostReset = await apiJson(gw, 'GET', '/api/accounts');
    const u1PostReset = accPostReset.json.accounts.find((a) => a.id === 'u1');
    assert.equal(u1PostReset.status, 'ready', 'u1 must stay ready after reset + restart');
    assert.equal((u1PostReset.exhausted_models || []).length, 0, 'u1 exhausted_models must stay empty after reset + restart');
    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT176-3 [AC2]: Scheduling strategies (relay / model_routing / load_balance), validation, single-model isolation & auto_relay fallback', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt176-sched-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    assert.ok(accountsPath);
    const seed = {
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
    };
    fs.writeFileSync(accountsPath, JSON.stringify(seed, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    // 1. Validation: invalid strategy rejected
    const badStrat = await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'invalid_strat' });
    assert.equal(badStrat.status, 400, `Invalid strategy must return 400, got ${badStrat.status}: ${badStrat.text}`);

    // 2. Validation: model_routes pointing to unknown account rejected
    const badRoute = await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'u999' },
    });
    assert.equal(badRoute.status, 400, `Unknown account in model_routes must return 400, got ${badRoute.status}: ${badRoute.text}`);

    // 3. Valid model_routing saved & persisted across restart
    const setMr = await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'u1', 'gemini-4-helium': 'u0', 'gemini-4-neon': 'u1' },
    });
    assert.equal(setMr.status, 200, `Valid model_routing failed: ${setMr.text}`);

    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const getStrat = await apiJson(gw, 'GET', '/api/accounts/strategy');
    assert.equal(getStrat.status, 200);
    assert.equal(getStrat.json.strategy, 'model_routing');
    assert.equal(getStrat.json.model_routes['gemini-4-carbon'], 'u1');
    assert.equal(getStrat.json.model_routes['gemini-4-helium'], 'u0');

    // 4. Real routing under model_routing
    cdp.state.chatAuthUsers.length = 0;
    const rCarbon = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'hi carbon' }],
    }, { 'x-session-id': 'sess-mr-1' });
    assert.equal(rCarbon.status, 200, `carbon req failed: ${rCarbon.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 1, 'gemini-4-carbon should route to u1');

    const rHelium = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-helium',
      messages: [{ role: 'user', content: 'hi helium' }],
    }, { 'x-session-id': 'sess-mr-2' });
    assert.equal(rHelium.status, 200, `helium req failed: ${rHelium.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'gemini-4-helium should route to u0');

    // 5. Single-model exhaustion on u1 (gemini-4-carbon):
    //    - gemini-4-carbon with auto_relay=true falls back to u0
    //    - gemini-4-neon (healthy model on u1) STILL routes to u1 (no false collateral kill!)
    await gw.stop();
    const disk = JSON.parse(fs.readFileSync(accountsPath, 'utf8'));
    const futureTs = Math.floor(Date.now() / 1000) + 3600;
    disk.runtime_states = {
      u1: {
        status: 'ready',
        cooldown_until_ts: null,
        exhausted_models: { 'gemini-4-carbon': { until_ts: futureTs, reset_hint: 'limit' } },
      },
    };
    fs.writeFileSync(accountsPath, JSON.stringify(disk, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    cdp.state.chatAuthUsers.length = 0;
    const rCarbonFallback = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'carbon fallback' }],
    }, { 'x-session-id': 'sess-mr-fb' });
    assert.equal(rCarbonFallback.status, 200, `carbon fallback failed: ${rCarbonFallback.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'when u1 carbon is exhausted and auto_relay=true, must fallback to u0');

    const rNeonOnU1 = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-neon',
      messages: [{ role: 'user', content: 'neon still on u1' }],
    }, { 'x-session-id': 'sess-mr-neon' });
    assert.equal(rNeonOnU1.status, 200, `neon on u1 failed: ${rNeonOnU1.text}`);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 1, 'single-model exhaustion on u1 must NOT block other healthy models (gemini-4-neon) on u1');

    // 5b. With auto_relay=false and u1 carbon still exhausted, request for gemini-4-carbon must NOT silently relay to u0
    const relayOff = await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: false });
    assert.equal(relayOff.status, 200);
    cdp.state.chatAuthUsers.length = 0;
    const rCarbonNoRelay = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'carbon no relay' }],
    }, { 'x-session-id': 'sess-mr-norelay' });
    assert.notEqual(cdp.state.chatAuthUsers.at(-1), 0, `with auto_relay=false, exhausted u1 carbon must not relay to u0 (status=${rCarbonNoRelay.status})`);
    await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: true });

    // 6. Switch to load_balance (with both u0 and u1 healthy) -> distributes across both u0 and u1
    await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u1' });
    const setLb = await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'load_balance' });
    assert.equal(setLb.status, 200);
    cdp.state.chatAuthUsers.length = 0;
    for (let i = 0; i < 4; i++) {
      const rLb = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-helium',
        messages: [{ role: 'user', content: `lb req ${i}` }],
      }, { 'x-session-id': `sess-lb-${i}` });
      assert.equal(rLb.status, 200, `lb req ${i} failed: ${rLb.text}`);
    }
    const u0Hits = cdp.state.chatAuthUsers.filter((x) => x === 0).length;
    const u1Hits = cdp.state.chatAuthUsers.filter((x) => x === 1).length;
    assert.ok(u0Hits >= 1 && u1Hits >= 1, `load_balance must distribute across u0 & u1, got u0=${u0Hits}, u1=${u1Hits}`);

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT176-4 [AC3]: Proactive patrol config validation/persistence, zero-flash idle-tab reuse, busy skip & alert ack lifecycle', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt176-patrol-'));
  // Start with ZERO open tabs to test headed zero-flash skip first
  const cdp = await createMockCdp([]);
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    assert.ok(accountsPath);
    const seed = {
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
    };
    fs.writeFileSync(accountsPath, JSON.stringify(seed, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    // 1. Default patrol config
    const defPatrol = await apiJson(gw, 'GET', '/api/quota/patrol');
    assert.equal(defPatrol.status, 200);
    const defP = defPatrol.json.patrol || defPatrol.json;
    assert.equal(defP.enabled, false);
    assert.equal(defP.interval_secs, 600);
    assert.equal(defP.only_when_idle, true);

    // 2. Interval boundary validation (<60 and >86400 rejected, 60 and 86400 accepted)
    const badLow = await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 59 });
    assert.equal(badLow.status, 400, `interval_secs=59 must return 400, got ${badLow.status}: ${badLow.text}`);
    const badHigh = await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 86401 });
    assert.equal(badHigh.status, 400, `interval_secs=86401 must return 400, got ${badHigh.status}: ${badHigh.text}`);

    const okMin = await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 60 });
    assert.equal(okMin.status, 200, `interval_secs=60 should succeed: ${okMin.text}`);
    const okMax = await apiJson(gw, 'POST', '/api/quota/patrol', { interval_secs: 86400 });
    assert.equal(okMax.status, 200, `interval_secs=86400 should succeed: ${okMax.text}`);

    // 3. Persist patrol config across restart
    const setPatrol = await apiJson(gw, 'POST', '/api/quota/patrol', {
      enabled: true,
      interval_secs: 300,
      only_when_idle: true,
    });
    assert.equal(setPatrol.status, 200);

    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const afterRestart = await apiJson(gw, 'GET', '/api/quota/patrol');
    assert.equal(afterRestart.status, 200);
    const afterP = afterRestart.json.patrol || afterRestart.json;
    assert.equal(afterP.enabled, true, 'patrol.enabled must persist');
    assert.equal(afterP.interval_secs, 300, 'patrol.interval_secs must persist');
    assert.equal(afterP.only_when_idle, true, 'patrol.only_when_idle must persist');

    // 4. Headed mode with NO open tabs -> patrol run must NOT call Target.createTarget (no flashing!)
    cdp.state.createdTargets.length = 0;
    const runNoTab = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(runNoTab.status, 200, `patrol run failed: ${runNoTab.text}`);
    assert.equal(cdp.state.createdTargets.length, 0, `Headed silent patrol must NOT create new tabs when none exist; created: ${JSON.stringify(cdp.state.createdTargets)}`);

    // 5. Add idle Gemini tab -> patrol run reuses it without calling Target.createTarget
    cdp.tabs.push({ id: 'idle-tab-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' });
    cdp.state.createdTargets.length = 0;
    const runWithTab = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(runWithTab.status, 200, `patrol run with idle tab failed: ${runWithTab.text}`);
    assert.equal(cdp.state.createdTargets.length, 0, 'Patrol should reuse idle tab without creating new targets');

    // 6. Trigger real quota limit on u0 -> emits alert; verify /api/status & /api/accounts & /api/quota expose it; ack clears & persists
    await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: false });
    cdp.state.quotaErrorOnAuthUser = 0;
    await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'trigger alert for patrol test' }],
    }, { 'x-session-id': 'sess-alert-1' });
    cdp.state.quotaErrorOnAuthUser = null;
    await apiJson(gw, 'POST', '/api/accounts/relay', { enabled: true });

    const statusBeforeAck = await apiJson(gw, 'GET', '/api/status');
    assert.equal(statusBeforeAck.status, 200);
    assert.equal(statusBeforeAck.json.stats.patrol_enabled, true);
    assert.equal(statusBeforeAck.json.stats.patrol_interval_secs, 300);
    assert.ok(statusBeforeAck.json.stats.quota_alert_count >= 1, `Expected quota_alert_count >= 1, got ${statusBeforeAck.json.stats.quota_alert_count}`);

    const accBeforeAck = await apiJson(gw, 'GET', '/api/accounts');
    const alerts = accBeforeAck.json.alerts || [];
    assert.ok(alerts.length >= 1, `Expected alert after quota exhaustion, got: ${JSON.stringify(accBeforeAck.json)}`);

    const quotaSnap = await apiJson(gw, 'GET', '/api/quota');
    assert.equal(quotaSnap.status, 200);
    assert.ok(Array.isArray(quotaSnap.json.alerts) || quotaSnap.json.patrol, '/api/quota should expose patrol/alerts');

    // Ack all alerts and verify persistence across restart
    const ackRes = await apiJson(gw, 'POST', '/api/quota/alerts/ack', {});
    assert.equal(ackRes.status, 200, `ack alerts failed: ${ackRes.text}`);

    const statusAfterAck = await apiJson(gw, 'GET', '/api/status');
    assert.equal(statusAfterAck.json.stats.quota_alert_count, 0, 'quota_alert_count must be 0 after ack');

    await gw.stop();
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    const statusAfterRestart = await apiJson(gw, 'GET', '/api/status');
    assert.equal(statusAfterRestart.json.stats.quota_alert_count, 0, 'acknowledged alerts must remain acknowledged after restart');

    // Reset u0 so busy-skip chat runs cleanly on u0
    await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u0' });

    // 7. Busy skip test: while an active slow chat request is in flight and only_when_idle=true, patrol skips
    cdp.state.slowReplyMs = 1800;
    const inflightChat = apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-helium',
      messages: [{ role: 'user', content: 'hold slot busy' }],
    }, { 'x-session-id': 'sess-busy-1' });
    await new Promise((r) => setTimeout(r, 400));
    const busyPatrol = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
    assert.equal(busyPatrol.status, 200);
    const outcome = busyPatrol.json.outcome || busyPatrol.json.patrol?.last_outcome || '';
    assert.ok(
      String(outcome).includes('busy') || String(outcome).includes('skip'),
      `Patrol during active request with only_when_idle=true should skip (busy), got: ${JSON.stringify(busyPatrol.json)}`
    );
    const chatDone = await inflightChat;
    assert.equal(chatDone.status, 200, 'Active chat request must complete undisturbed');

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT176-5 [AC4]: Real Gateway (--api-key) + Headless Browser E2E on harness/ui/index.html (desktop 1280x820 & narrow 820x720)', async () => {
  const browserBin = findBrowser();
  if (!browserBin) {
    console.log('SKIP browser E2E: no local Edge/Chrome found');
    return;
  }
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt176-ui-real-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
  ]);
  const apiKey = 'tt176-ui-key-2026';

  // Seed 2 accounts + 1 exhausted model + 1 unread alert so real UI renders full richness
  let gw = await startGateway({ tmpRoot, cdpPort: cdp.port, apiKey });
  await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' }, { Authorization: `Bearer ${apiKey}` });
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
    strategy: 'relay',
    model_routes: {},
    patrol: { enabled: false, interval_secs: 600, only_when_idle: true },
    runtime_states: {
      u0: {
        status: 'cooldown',
        cooldown_until_ts: null,
        exhausted_models: { 'gemini-4-carbon': { until_ts: futureTs, reset_hint: '预计 20:30 重置' } },
        reset_hint: '预计 20:30 重置',
      },
    },
    alerts: [
      {
        id: 'tt176-al-1',
        ts: Math.floor(Date.now() / 1000) - 30,
        level: 'warn',
        kind: 'model_limited',
        account_id: 'u0',
        account_display: 'main@example.com',
        model: 'gemini-4-carbon',
        message: '主账号 gemini-4-carbon 触发限额冷却',
        reset_hint: '预计 20:30 重置',
        acknowledged: false,
      },
    ],
  }, null, 2), 'utf8');

  gw = await startGateway({ tmpRoot, cdpPort: cdp.port, apiKey });

  // Serve harness/ui/index.html locally and proxy /__proxy/* server-side (matching Tauri native gateway_http without browser CORS)
  const uiServer = http.createServer(async (req, res) => {
    if (req.url && req.url.startsWith('/__proxy/')) {
      const targetPath = req.url.slice('/__proxy'.length);
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const rawBody = Buffer.concat(chunks);
      const fwdHeaders = {};
      if (req.headers['authorization']) fwdHeaders['Authorization'] = req.headers['authorization'];
      if (req.headers['x-api-key']) fwdHeaders['x-api-key'] = req.headers['x-api-key'];
      if (req.headers['x-session-id']) fwdHeaders['x-session-id'] = req.headers['x-session-id'];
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
  const browserProfile = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt176-edge-'));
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

      // Switch to model_routing via UI helper and verify box visible
      await setSchedulingStrategy('model_routing');
      const mrVisible = document.getElementById('modelRoutingBox').style.display !== 'none';

      // Enable patrol via UI
      await toggleQuotaPatrol();
      // Run patrol once via UI
      await runQuotaPatrolNow();

      // Expand alerts
      toggleQuotaAlertList();
      const alertCount = document.querySelectorAll('#quotaAlertList .quota-alert-item').length;
      const bodyText = document.getElementById('accountsBody').innerText;
      const overflowDesktop = document.documentElement.scrollWidth > window.innerWidth + 2;
      return {
        mrVisible,
        kpiStrategy: document.getElementById('accKpiStrategy').textContent,
        patrolBtn: document.getElementById('patrolToggleBtn').textContent,
        alertCount,
        hasExhausted: bodyText.includes('gemini-4-carbon'),
        overflowDesktop,
      };
    })()`);

    assert.equal(desktopRes.mrVisible, true, 'modelRoutingBox should be visible');
    assert.equal(desktopRes.kpiStrategy, '按模型分流');
    assert.equal(desktopRes.patrolBtn, '主动巡检: 开');
    assert.equal(desktopRes.hasExhausted, true, 'real gateway exhausted model should render in accounts table');
    assert.equal(desktopRes.overflowDesktop, false, 'desktop 1280x820 must have 0 horizontal overflow');

    const shotDesktop = await send('Page.captureScreenshot', { format: 'png' });
    fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt176_real_gw_desktop.png'), Buffer.from(shotDesktop.data, 'base64'));

    // Verify real backend actually persisted UI mutations!
    const backendStrat = await apiJson(gw, 'GET', '/api/accounts/strategy', null, { Authorization: `Bearer ${apiKey}` });
    assert.equal(backendStrat.json.strategy, 'model_routing', 'UI strategy switch must persist on real gateway');
    const backendPatrol = await apiJson(gw, 'GET', '/api/quota/patrol', null, { Authorization: `Bearer ${apiKey}` });
    const bp = backendPatrol.json.patrol || backendPatrol.json;
    assert.equal(bp.enabled, true, 'UI patrol toggle must persist on real gateway');

    // Narrow viewport (820x720) + ack alerts
    await send('Emulation.setDeviceMetricsOverride', { width: 820, height: 720, deviceScaleFactor: 1, mobile: false });
    await new Promise((r) => setTimeout(r, 250));
    const narrowRes = await evalJson(`(async () => {
      await ackQuotaAlerts(null);
      return {
        badge: document.getElementById('quotaAlertBadge').textContent,
        overflowNarrow: document.documentElement.scrollWidth > window.innerWidth + 2,
      };
    })()`);
    assert.equal(narrowRes.overflowNarrow, false, 'narrow 820x720 must have 0 horizontal overflow');
    const shotNarrow = await send('Page.captureScreenshot', { format: 'png' });
    fs.writeFileSync(path.join(EVIDENCE_DIR, 'tt176_real_gw_narrow.png'), Buffer.from(shotNarrow.data, 'base64'));

    const backendStatusAfterAck = await apiJson(gw, 'GET', '/api/status', null, { Authorization: `Bearer ${apiKey}` });
    assert.equal(backendStatusAfterAck.json.stats.quota_alert_count, 0, 'UI ack must clear unread alerts on real gateway');
    assert.equal(exceptions.length, 0, `Unexpected browser exceptions: ${exceptions.join('; ')}`);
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
