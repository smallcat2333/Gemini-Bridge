import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { spawn } from 'node:child_process';

export const REPO_ROOT = path.resolve(import.meta.dirname, '..', '..');
export const EVIDENCE_DIR = path.join(REPO_ROOT, 'docs', 'feat', 'evidence', 'Feat_261225_4');
fs.mkdirSync(EVIDENCE_DIR, { recursive: true });

export function resolveGatewayBinary() {
  const candidates = [
    process.env.GB_BIN,
    path.join(REPO_ROOT, 'target', 'tt194', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, 'target', 'tt191', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, 'target', 'tt185', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, 'target', 'debug', 'gemini-bridge.exe'),
    path.join(REPO_ROOT, '..', '..', 'target', 'debug', 'gemini-bridge.exe'),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`gemini-bridge.exe not found in: ${candidates.join(', ')}`);
}

export function findBrowser() {
  for (const p of [
    'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Google/Chrome/Application/chrome.exe',
  ]) {
    if (fs.existsSync(p)) return p;
  }
  return null;
}

export async function getFreePort() {
  const srv = http.createServer();
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  const { port } = srv.address();
  await new Promise((r) => srv.close(r));
  return port;
}

export function findFileRecursive(dir, targetName) {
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

export async function createMockCdp(initialTabs = []) {
  let cdpPort = 0;
  let tabSeq = 300;
  const tabs = initialTabs.map((t) => ({ ...t }));
  const state = {
    createdTargets: [],
    closedTargets: [],
    navigations: [],
    chatAuthUsers: [],
    quotaErrorAuthUsers: new Set(),
    slowReplyMs: 0,
    probeBehavior: {}, // authuser -> { loginRequired, models: [...], banners: [...] }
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
        state.closedTargets.push(msg.params?.targetId);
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
          const quotaErr = state.quotaErrorAuthUsers.has(authuser);
          const errMsg = "You've reached your limit. Try again after 22:00.";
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

export async function startGateway({ tmpRoot, cdpPort, apiKey = null, extraArgs = [] }) {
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

export async function apiJson(gw, method, ep, body = null, headers = {}, timeoutMs = 25000) {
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
