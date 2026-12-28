import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

function resolveGatewayBinary() {
  const candidates = [
    process.env.GB_BIN,
    path.resolve(process.cwd(), 'target', 'debug', 'gemini-bridge.exe'),
    path.resolve(process.cwd(), '..', '..', 'target', 'debug', 'gemini-bridge.exe'),
    'D:/Project/Github/smallcat/.flow-coding-worktrees/Gemini-Bridge-53bee1/target/debug/gemini-bridge.exe',
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`gemini-bridge.exe not found in: ${candidates.join(', ')}`);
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
      const opcode = buf[0] & 0x0f;
      const masked = (buf[1] & 0x80) !== 0;
      let len = buf[1] & 0x7f;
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

async function getFreePort() {
  const srv = http.createServer();
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  const port = srv.address().port;
  await new Promise((r) => srv.close(r));
  return port;
}

async function runProbe() {
  const bin = resolveGatewayBinary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt4-probe2-'));
  let cdpPort = 0;
  let tabSeq = 1;
  const tabs = [];
  const log = [];
  let sent = false;

  const cdpServer = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    if (req.url === '/json/version') {
      res.end(JSON.stringify({
        Browser: 'Chrome/135.0.0.0',
        'Protocol-Version': '1.3',
        webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/browser/tt4`,
      }));
      return;
    }
    if (req.url === '/json/list' || req.url === '/json') {
      res.end(JSON.stringify(tabs));
      return;
    }
    res.end('{}');
  });

  cdpServer.on('upgrade', (req, socket) => {
    const accept = makeWsAccept(req.headers['sec-websocket-key']);
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\n' +
      'Upgrade: websocket\r\n' +
      'Connection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`
    );
    const onMsg = (raw) => {
      let msg;
      try { msg = JSON.parse(raw); } catch { return; }
      const expr = String(msg.params?.expression || '');
      const entry = {
        idx: log.length,
        method: msg.method,
        exprLen: expr.length,
        exprHead: expr ? expr.slice(0, 260).replace(/\s+/g, ' ') : undefined,
        exprTail: expr && expr.length > 260 ? expr.slice(-260).replace(/\s+/g, ' ') : undefined,
        params: msg.method !== 'Runtime.evaluate' ? msg.params : undefined,
      };
      log.push(entry);

      let result = {};
      if (msg.method === 'Target.createTarget') {
        const id = `tab-${++tabSeq}`;
        tabs.push({
          id,
          type: 'page',
          title: 'Google Gemini',
          url: msg.params?.url || 'https://gemini.google.com/u/0/app',
          webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/page/${id}`,
        });
        result = { targetId: id };
      } else if (msg.method === 'Target.attachToTarget') {
        result = { sessionId: `sess-${msg.params?.targetId || '1'}` };
      } else if (msg.method === 'Target.closeTarget') {
        result = { success: true };
      } else if (msg.method === 'Runtime.evaluate') {
        if (expr.includes('loginRequired')) {
          result = { result: { type: 'object', value: { ready: true, captcha: false, loginRequired: false, reason: '' } } };
        } else if (expr.trim() === 'document.readyState') {
          result = { result: { type: 'string', value: 'complete' } };
        } else if (expr.includes('model-response') && expr.includes('length') && expr.length < 250) {
          result = { result: { type: 'number', value: sent ? 1 : 0 } };
        } else if (expr.includes('temp-chat-button') && expr.includes('active')) {
          result = { result: { type: 'object', value: { active: true, ready: true, count: 0, hasBtn: true } } };
        } else if (expr.includes('bard-mode-menu-button') && expr.length < 1500) {
          result = { result: { type: 'string', value: 'Pro' } };
        } else if (expr.includes('__gbThinkingHookInstalled')) {
          result = { result: { type: 'number', value: 0 } };
        } else if (expr.includes('__gbLastSentThinkingEnum')) {
          result = { result: { type: 'number', value: 2 } };
        } else if (expr.includes('.cdk-overlay-backdrop') && expr.includes('ql-editor')) {
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('pendingCard') || expr.includes('waitingInput')) {
          result = {
            result: {
              type: 'object',
              value: {
                hasNew: true, count: 1, text: 'PROBE_OK', markdown: 'PROBE_OK', html: '<p>PROBE_OK</p>',
                streaming: false, generating: false, waitingInput: false, pendingCard: null,
                settled: true, done: true, thinking: false, hasCopyBtn: true, stopped: true,
                quotaExceeded: false, errorText: '',
              },
            },
          };
        } else if (expr.includes('userMessages') || expr.includes('userCount') || expr.includes('hasStop') || expr.includes('editorLen') || expr.includes('editorEmpty') || expr.includes('sendBtn')) {
          // Print full expression for inspection
          console.log(`\n--- EXPR [${entry.idx}] (len=${expr.length}) ---\n${expr}\n--- END ---\n`);
          result = { result: { type: 'boolean', value: true } };
        } else {
          result = { result: { type: 'boolean', value: true } };
        }
      }
      const reply = { id: msg.id, result };
      if (msg.sessionId) reply.sessionId = msg.sessionId;
      try { sendWsText(socket, JSON.stringify(reply)); } catch {}
    };
    socket.on('error', () => {});
    socket.on('data', createWsParser(onMsg));
  });

  cdpPort = await getFreePort();
  await new Promise((r) => cdpServer.listen(cdpPort, '127.0.0.1', r));
  const gwPort = await getFreePort();
  const child = spawn(bin, ['serve', '--port', String(gwPort), '--cdp-port', String(cdpPort), '--permission-mode', 'bypass'], {
    env: { ...process.env, TEMP: tmpRoot, TMP: tmpRoot, USERPROFILE: tmpRoot, HOME: tmpRoot },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });

  const gwUrl = `http://127.0.0.1:${gwPort}`;
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`${gwUrl}/api/status`);
      if (r.ok) break;
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }

  const resp = await fetch(`${gwUrl}/v1/chat/completions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-session-id': 'probe-2' },
    body: JSON.stringify({ model: 'gemini-2.5-pro', reasoning_effort: 'high', stream: false, messages: [{ role: 'user', content: 'Hello probe 2' }] }),
  });
  const body = await resp.text();
  console.log('HTTP status:', resp.status, 'body:', body.slice(0, 400));
  for (const e of log) {
    console.log(`[${e.idx}] ${e.method} len=${e.exprLen} :: ${e.exprHead || JSON.stringify(e.params)}`);
    if (e.exprTail) console.log(`    ...TAIL: ${e.exprTail}`);
  }

  child.kill();
  cdpServer.close();
  try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
}

runProbe().catch((err) => { console.error(err); process.exit(1); });
