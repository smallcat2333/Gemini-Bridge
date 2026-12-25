import test from 'node:test';
import assert from 'node:assert/strict';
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
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`gemini-bridge.exe not found in: ${candidates.join(', ')}`);
}

function resolveBrowserBinary() {
  for (const p of [
    'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Google/Chrome/Application/chrome.exe',
  ]) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error('No Chromium/Edge browser found');
}

const FIX = {
  pngA: Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
    'base64'
  ),
  pdfA: Buffer.from('%PDF-1.4\n%TT145-A\n%%EOF\n', 'utf8'),
};

const toDataUrl = (mime, buf) => `data:${mime};base64,${buf.toString('base64')}`;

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

function listMmTempDirs(tmpRoot) {
  if (!fs.existsSync(tmpRoot)) return [];
  return fs.readdirSync(tmpRoot).filter((name) => name.startsWith('gemini-bridge-mm-'));
}

async function waitForTempClean(tmpRoot, timeoutMs = 4000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (listMmTempDirs(tmpRoot).length === 0) return true;
    await new Promise((r) => setTimeout(r, 80));
  }
  return listMmTempDirs(tmpRoot).length === 0;
}

async function getFreePort() {
  const srv = http.createServer();
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  const port = srv.address().port;
  await new Promise((r) => srv.close(r));
  return port;
}

async function startGatewayHarness() {
  const bin = resolveGatewayBinary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt145-'));
  const uploads = [];
  let failNextSetFiles = false;
  let cdpPort = 0;
  let tabSeq = 1;
  const tabs = [];
  const sessState = new Map();

  const cdpServer = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    if (req.url === '/json/version') {
      res.end(JSON.stringify({
        Browser: 'Chrome/135.0.0.0',
        'Protocol-Version': '1.3',
        webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/browser/tt145`,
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
      const sid = msg.sessionId || 'default';
      if (!sessState.has(sid)) {
        sessState.set(sid, { sendCount: 0, uploadedCount: 0 });
      }
      const st = sessState.get(sid);
      const expr = String(msg.params?.expression || '');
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
        const idx = tabs.findIndex((t) => t.id === msg.params?.targetId);
        if (idx >= 0) tabs.splice(idx, 1);
        result = { success: true };
      } else if (msg.method === 'Page.navigate') {
        result = { frameId: 'frame-1' };
      } else if (msg.method === 'DOM.getDocument') {
        result = { root: { nodeId: 1 } };
      } else if (msg.method === 'DOM.querySelector') {
        result = { nodeId: 42 };
      } else if (msg.method === 'DOM.setFileInputFiles') {
        if (failNextSetFiles) {
          const errReply = { id: msg.id, error: { code: -32000, message: 'TT145 injected CDP file upload error' } };
          if (msg.sessionId) errReply.sessionId = msg.sessionId;
          try { sendWsText(socket, JSON.stringify(errReply)); } catch {}
          return;
        }
        const files = msg.params?.files || [];
        uploads.push({
          sid,
          count: files.length,
          names: files.map((f) => path.basename(f)),
        });
        st.uploadedCount = files.length;
        result = {};
      } else if (msg.method === 'Runtime.evaluate') {
        if (expr.includes('loginRequired')) {
          result = { result: { type: 'object', value: { ready: true, captcha: false, loginRequired: false, reason: '' } } };
        } else if (expr.trim() === 'document.readyState') {
          result = { result: { type: 'string', value: 'complete' } };
        } else if (expr.includes('nodes.length') && expr.includes('model-response')) {
          result = { result: { type: 'number', value: st.sendCount } };
        } else if (expr.includes('previewSel') && expr.includes('loadingSel')) {
          result = {
            result: {
              type: 'object',
              value: { ready: true, count: st.uploadedCount, loading: false, error: '' },
            },
          };
        } else if (expr.includes('getEditorText') && expr.includes('isEnabled')) {
          st.sendCount++;
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('bard-mode-menu-button')) {
          result = { result: { type: 'string', value: 'Fast' } };
        } else if (expr.includes('__gbThinkingHookInstalled')) {
          result = { result: { type: 'number', value: 0 } };
        } else if (expr.includes('temp-chat-button')) {
          result = { result: { type: 'boolean', value: false } };
        } else if (expr.includes('settleMs') || expr.includes('model-response') || expr.includes('markdown')) {
          const txt = `TT145_REPLY #${st.sendCount}`;
          result = {
            result: {
              type: 'object',
              value: {
                hasNew: true,
                count: st.sendCount,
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
                hasCopyBtn: true,
                stopped: true,
                quotaExceeded: false,
                errorText: '',
              },
            },
          };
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
  const deadline = Date.now() + 15000;
  let ready = false;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(`${gwUrl}/api/status`);
      if (r.ok) { ready = true; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  assert.ok(ready, 'gateway did not become ready');

  return {
    gwUrl,
    tmpRoot,
    uploads,
    setFailNextUpload(v) { failNextSetFiles = v; },
    async close() {
      child.kill();
      await new Promise((r) => setTimeout(r, 200));
      cdpServer.close();
      try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
    },
  };
}

test('Feat_261225_3 TT145 gateway blind tests: SSE error recovery, Anthropic cumulative limits & parameterized data URL', async (t) => {
  const h = await startGatewayHarness();
  t.after(async () => { await h.close(); });

  await t.test('[AC1+AC4] OpenAI stream:true CDP upload error returns error, cleans temp dir & allows same-session recovery', async () => {
    h.uploads.length = 0;
    const sid = 'tt145-oai-sse-recover';
    const msg1 = {
      role: 'user',
      content: [
        { type: 'text', text: '第1轮图片' },
        { type: 'image_url', image_url: { url: toDataUrl('image/png', FIX.pngA) } },
      ],
    };
    const r1 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': sid },
      body: JSON.stringify({ model: 'gemini-2.5-flash', stream: true, messages: [msg1] }),
    });
    assert.equal(r1.status, 200);
    const t1 = await r1.text();
    assert.ok(t1.includes('[DONE]'), 'Turn 1 SSE should complete');
    assert.equal(h.uploads.length, 1);

    // Turn 2: inject persistent CDP upload failure under stream:true
    h.setFailNextUpload(true);
    const msg2 = {
      role: 'user',
      content: [
        { type: 'text', text: '第2轮PDF上传失败' },
        { type: 'file', file: { filename: 'fail.pdf', file_data: toDataUrl('application/pdf', FIX.pdfA) } },
      ],
    };
    const r2 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': sid },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        stream: true,
        messages: [msg1, { role: 'assistant', content: 'ok' }, msg2],
      }),
    });
    const t2 = await r2.text();
    h.setFailNextUpload(false);
    assert.ok(r2.status >= 400 || t2.toLowerCase().includes('error'), `Expected error status or SSE error event, got ${r2.status}: ${t2.slice(0, 200)}`);
    assert.ok(await waitForTempClean(h.tmpRoot), 'Temp dir must be cleaned after SSE CDP failure');

    // Turn 3: retry same session -> must recover cleanly
    const r3 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': sid },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        stream: true,
        messages: [msg1, { role: 'assistant', content: 'ok' }, msg2],
      }),
    });
    assert.equal(r3.status, 200);
    const t3 = await r3.text();
    assert.ok(t3.includes('[DONE]'), 'Turn 3 recovery SSE should succeed');
    assert.ok(await waitForTempClean(h.tmpRoot));
  });

  await t.test('[AC2+AC3+AC4] Anthropic stream:true CDP error recovery, cumulative 10/11 limits & pure text-document', async () => {
    h.uploads.length = 0;
    const sid = 'tt145-ant-sse-recover';
    const r1 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': sid },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 128,
        stream: true,
        messages: [{
          role: 'user',
          content: [{ type: 'document', title: 'pure.txt', source: { type: 'text', media_type: 'text/plain', data: 'pure text doc without prompt' } }],
        }],
      }),
    });
    assert.equal(r1.status, 200);
    const t1 = await r1.text();
    assert.ok(t1.includes('message_stop'), 'Anthropic pure text document SSE should complete');
    assert.equal(h.uploads.length, 1);

    // Inject persistent CDP error on turn 2
    h.setFailNextUpload(true);
    const r2 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': sid },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 128,
        stream: true,
        messages: [
          { role: 'user', content: [{ type: 'document', title: 'pure.txt', source: { type: 'text', media_type: 'text/plain', data: 'pure text doc' } }] },
          { role: 'assistant', content: [{ type: 'text', text: 'ok' }] },
          { role: 'user', content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: FIX.pngA.toString('base64') } }] },
        ],
      }),
    });
    const t2 = await r2.text();
    h.setFailNextUpload(false);
    assert.ok(r2.status >= 400 || t2.toLowerCase().includes('error'), `Anthropic SSE error expected, got ${r2.status}: ${t2.slice(0, 200)}`);
    assert.ok(await waitForTempClean(h.tmpRoot));

    // Anthropic multi-turn cumulative limit: 5 + 5 = 10 pass, 6 + 5 = 11 reject
    const makeAntImgs = (n) => Array.from({ length: n }, () => ({
      type: 'image',
      source: { type: 'base64', media_type: 'image/png', data: FIX.pngA.toString('base64') },
    }));
    const r10 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt145-ant-10' },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 64,
        messages: [
          { role: 'user', content: makeAntImgs(5) },
          { role: 'assistant', content: [{ type: 'text', text: 'ok' }] },
          { role: 'user', content: makeAntImgs(5) },
        ],
      }),
    });
    assert.equal(r10.status, 200, 'Anthropic cumulative 10 images must pass');

    const r11 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt145-ant-11' },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 64,
        messages: [
          { role: 'user', content: makeAntImgs(6) },
          { role: 'assistant', content: [{ type: 'text', text: 'ok' }] },
          { role: 'user', content: makeAntImgs(5) },
        ],
      }),
    });
    assert.ok([400, 413].includes(r11.status), `Anthropic cumulative 11 images must be rejected, got ${r11.status}`);
    assert.ok(await waitForTempClean(h.tmpRoot));
  });
});

async function runPlaygroundSseRollbackSuite(t, label, htmlPath, isHarness) {
  const browserPath = resolveBrowserBinary();
  let mode = 'ok';
  const captured = [];

  let rawHtml = fs.readFileSync(path.resolve(process.cwd(), htmlPath), 'utf8');
  const stubPort = await getFreePort();
  if (isHarness) {
    // Inject Tauri stub and route gateway HTTP calls to our local stub server without touching source files
    const inject = `<script>
      window.__invokedCmds = [];
      window.__listenEvents = {};
      window.__fetchUrls = [];
      window.__TAURI__ = {
        core: {
          invoke: async (cmd, rawArgs) => {
            const args = (rawArgs && rawArgs.args) ? rawArgs.args : (rawArgs || {});
            window.__invokedCmds.push({ cmd, args });
            if (cmd === 'gateway_http_stream') {
              const p = args.path || args.url || '/v1/chat/completions';
              const method = args.method || 'POST';
              const rawBody = args.body ?? args.bodyJson ?? args.body_json ?? args.payload ?? args.data;
              const body = rawBody !== undefined ? (typeof rawBody === 'string' ? rawBody : JSON.stringify(rawBody)) : undefined;
              const headers = Object.assign({ 'content-type': 'application/json' }, args.headers || {});
              const res = await fetch('http://127.0.0.1:${stubPort}' + p, { method, headers, body });
              const text = await res.text();
              const reqId = args.req_id || args.stream_id || args.streamId || args.request_id || args.id || '';
              const cbs = window.__listenEvents['gateway-stream-line'] || [];
              for (const line of text.split(/\\r?\\n/)) {
                for (const cb of cbs) {
                  cb({ event: 'gateway-stream-line', payload: { req_id: reqId, stream_id: reqId, id: reqId, line } });
                }
              }
              return { status: res.status, ok: res.ok, body: text, elapsed_ms: 5, latency_ms: 5 };
            }
            if (cmd === 'gateway_http') {
              const p = args.path || args.url || '/api/status';
              const method = args.method || 'GET';
              const rawBody = args.body ?? args.bodyJson ?? args.body_json;
              const body = rawBody !== undefined ? (typeof rawBody === 'string' ? rawBody : JSON.stringify(rawBody)) : undefined;
              const headers = Object.assign({ 'content-type': 'application/json' }, args.headers || {});
              const res = await fetch('http://127.0.0.1:${stubPort}' + p, { method, headers, body });
              const text = await res.text();
              return { status: res.status, ok: res.ok, body: text, elapsed_ms: 5, latency_ms: 5 };
            }
            return { running: true, port: ${stubPort}, gateway_port: ${stubPort}, ok: true };
          }
        },
        event: {
          listen: async (evName, cb) => {
            if (!window.__listenEvents[evName]) window.__listenEvents[evName] = [];
            window.__listenEvents[evName].push(cb);
            return () => {
              window.__listenEvents[evName] = (window.__listenEvents[evName] || []).filter((x) => x !== cb);
            };
          }
        }
      };
    </script>`;
    rawHtml = rawHtml.replace('<head>', `<head>${inject}`);
  }

  const stubServer = http.createServer(async (req, res) => {
    if (req.method === 'GET' && req.url === '/') {
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      res.end(rawHtml);
      return;
    }
    if (req.method === 'GET' && req.url.startsWith('/api/')) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, accounts: [], sessions: [], traces: [] }));
      return;
    }
    if (req.method === 'POST' && (req.url === '/v1/chat/completions' || req.url === '/v1/messages')) {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const rawStr = Buffer.concat(chunks).toString('utf8');
      const body = rawStr ? JSON.parse(rawStr) : {};
      captured.push({ url: req.url, mode, body });

      if (mode === 'http500') {
        res.writeHead(500, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: { message: 'MOCK_HTTP_500_FAIL' } }));
        return;
      }

      if (mode === 'sse_oai_error') {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
        res.write(`data: ${JSON.stringify({ error: { message: 'MOCK_OAI_SSE_ERR', type: 'server_error' } })}\n\n`);
        res.write('data: [DONE]\n\n');
        res.end();
        return;
      }

      if (mode === 'sse_ant_error') {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
        res.write(`event: error\ndata: ${JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'MOCK_ANT_SSE_ERR' } })}\n\n`);
        res.end();
        return;
      }

      // Normal success response
      if (body.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
        if (req.url === '/v1/chat/completions') {
          res.write(`data: ${JSON.stringify({ id: 'c1', object: 'chat.completion.chunk', choices: [{ index: 0, delta: { content: 'OK_OAI_' + captured.length } }] })}\n\n`);
          res.write('data: [DONE]\n\n');
        } else {
          res.write(`event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'OK_ANT_' + captured.length } })}\n\n`);
          res.write(`event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`);
        }
        res.end();
        return;
      }

      res.writeHead(200, { 'content-type': 'application/json' });
      if (req.url === '/v1/chat/completions') {
        res.end(JSON.stringify({ id: 'c1', choices: [{ index: 0, message: { role: 'assistant', content: 'OK_OAI_SYNC_' + captured.length }, finish_reason: 'stop' }] }));
      } else {
        res.end(JSON.stringify({ id: 'm1', type: 'message', role: 'assistant', content: [{ type: 'text', text: 'OK_ANT_SYNC_' + captured.length }] }));
      }
      return;
    }
    res.writeHead(404);
    res.end();
  });

  await new Promise((r) => stubServer.listen(stubPort, '127.0.0.1', r));
  const cdpPort = await getFreePort();
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt145-edge-'));

  const proc = spawn(browserPath, [
    '--headless=new',
    '--disable-gpu',
    '--no-first-run',
    '--no-default-browser-check',
    `--remote-debugging-port=${cdpPort}`,
    `--user-data-dir=${userDataDir}`,
    'about:blank',
  ], { stdio: 'ignore', windowsHide: true });

  t.after(async () => {
    proc.kill();
    await new Promise((r) => proc.once('exit', r));
    await new Promise((r) => stubServer.close(r));
    try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch {}
  });

  let wsUrl = null;
  const dl = Date.now() + 15000;
  while (Date.now() < dl) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${cdpPort}/json/list`)).json();
      const page = list.find((x) => x.type === 'page' && x.webSocketDebuggerUrl);
      if (page) { wsUrl = page.webSocketDebuggerUrl; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  assert.ok(wsUrl, `${label}: Headless browser CDP failed to start`);

  const ws = new WebSocket(wsUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let nextId = 1;
  const pending = new Map();
  ws.onmessage = (ev) => {
    const m = JSON.parse(ev.data);
    if (m.id && pending.has(m.id)) {
      const p = pending.get(m.id);
      pending.delete(m.id);
      if (m.error) p.reject(new Error(m.error.message));
      else p.resolve(m.result);
    }
  };
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evalJs = async (expression) => {
    const r = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(JSON.stringify(r.exceptionDetails));
    return r.result?.value;
  };
  const waitFor = async (expr, timeout = 8000) => {
    const end = Date.now() + timeout;
    while (Date.now() < end) {
      const v = await evalJs(expr);
      if (v) return v;
      await new Promise((r) => setTimeout(r, 100));
    }
    const diag = await evalJs(`JSON.stringify({
      chat: document.getElementById('chatBox')?.innerText?.slice(0, 300),
      notice: document.getElementById('pgAttachNotice')?.textContent,
      listenKeys: Object.keys(window.__listenEvents || {}),
      streamArgsKeys: Object.keys(((window.__invokedCmds || []).find(x => x.cmd === 'gateway_http_stream') || {}).args || {})
    })`).catch(() => '');
    throw new Error(`${label} waitFor timeout: ${expr} | diag=${diag}`);
  };

  await send('Page.enable');
  await send('Runtime.enable');
  await send('Page.navigate', { url: `http://127.0.0.1:${stubPort}/` });
  await waitFor(`document.readyState === 'complete' && !!document.getElementById('pgDropZone')`);
  await evalJs(`switchTab('playground', document.querySelector("button[onclick*=playground]"))`);
  await waitFor(`document.getElementById('tab-playground').classList.contains('active')`);

  const dropFiles = async (count, prefix) => {
    await evalJs(`(() => {
      const b64 = ${JSON.stringify(FIX.pngA.toString('base64'))};
      const bin = atob(b64);
      const u8 = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
      const dt = new DataTransfer();
      for (let i = 0; i < ${count}; i++) {
        dt.items.add(new File([u8], '${prefix}_' + i + '.png', { type: 'image/png' }));
      }
      document.getElementById('pgDropZone').dispatchEvent(new DragEvent('drop', { dataTransfer: dt, bubbles: true, cancelable: true }));
    })()`);
  };

  // --- Scenario A: OpenAI HTTP 200 SSE stream error rollback ---
  await evalJs(`(() => {
    document.getElementById('pgProto').value = 'openai';
    const st = document.getElementById('pgStream');
    if (st) st.checked = true;
  })()`);
  await dropFiles(8, 'oai_t1');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 8`);
  mode = 'ok';
  await evalJs(`(() => { document.getElementById('pgInput').value = 'OAI_TURN_1'; document.getElementById('pgSendBtn').click(); })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('OK_OAI_1')`);
  await waitFor(`!document.getElementById('pgSendBtn').disabled`);

  // Turn 2: 2 attachments -> server returns HTTP 200 SSE error
  await dropFiles(2, 'oai_t2_fail');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);
  mode = 'sse_oai_error';
  await evalJs(`(() => { document.getElementById('pgInput').value = 'OAI_TURN_2_SHOULD_ROLLBACK'; document.getElementById('pgSendBtn').click(); })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('MOCK_OAI_SSE_ERR') && !document.getElementById('pgSendBtn').disabled`);

  // Turn 3: quota must be rolled back (8 used, 2 available), so adding 2 more MUST succeed!
  await evalJs(`if (window.__pgMultimodal) window.__pgMultimodal.clearPgAttachments();`);
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 0`);
  await dropFiles(2, 'oai_t3_ok');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);
  mode = 'ok';
  await evalJs(`(() => { document.getElementById('pgInput').value = 'OAI_TURN_3_FINAL'; document.getElementById('pgSendBtn').click(); })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('OK_OAI_3')`);

  // Verify captured Turn 3 payload has NO trace of failed Turn 2
  const oaiTurn3 = captured[captured.length - 1];
  assert.equal(oaiTurn3.url, '/v1/chat/completions');
  const oaiUserMsgs = oaiTurn3.body.messages.filter((m) => m.role === 'user');
  assert.equal(oaiUserMsgs.length, 2, `${label}: OpenAI failed Turn 2 must be rolled back from history (got ${oaiUserMsgs.length} user turns)`);
  assert.ok(!JSON.stringify(oaiTurn3.body.messages).includes('OAI_TURN_2_SHOULD_ROLLBACK'), `${label}: failed Turn 2 text must not remain in history`);

  // --- Scenario B: Anthropic HTTP 200 SSE stream error rollback ---
  await evalJs(`(() => {
    const btns = Array.from(document.querySelectorAll('#tab-playground button'));
    const clr = btns.find((b) => (b.textContent || '').trim() === '清空');
    if (clr) clr.click();
    document.getElementById('pgProto').value = 'anthropic';
    const st = document.getElementById('pgStream');
    if (st) st.checked = true;
  })()`);
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 0`);

  await dropFiles(8, 'ant_t1');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 8`);
  mode = 'ok';
  await evalJs(`(() => { document.getElementById('pgInput').value = 'ANT_TURN_1'; document.getElementById('pgSendBtn').click(); })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('OK_ANT_4')`);
  await waitFor(`!document.getElementById('pgSendBtn').disabled`);

  // Turn 2: 2 attachments -> HTTP 200 Anthropic SSE event:error
  await dropFiles(2, 'ant_t2_fail');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);
  mode = 'sse_ant_error';
  await evalJs(`(() => { document.getElementById('pgInput').value = 'ANT_TURN_2_SHOULD_ROLLBACK'; document.getElementById('pgSendBtn').click(); })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('MOCK_ANT_SSE_ERR') && !document.getElementById('pgSendBtn').disabled`);

  // Turn 3: quota rolled back -> can still add 2 attachments and send cleanly
  await evalJs(`if (window.__pgMultimodal) window.__pgMultimodal.clearPgAttachments();`);
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 0`);
  await dropFiles(2, 'ant_t3_ok');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);
  mode = 'ok';
  await evalJs(`(() => { document.getElementById('pgInput').value = 'ANT_TURN_3_FINAL'; document.getElementById('pgSendBtn').click(); })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('OK_ANT_6')`);

  const antTurn3 = captured[captured.length - 1];
  assert.equal(antTurn3.url, '/v1/messages');
  const antUserMsgs = antTurn3.body.messages.filter((m) => m.role === 'user');
  assert.equal(antUserMsgs.length, 2, `${label}: Anthropic failed Turn 2 must be rolled back from history (got ${antUserMsgs.length} user turns)`);
  assert.ok(!JSON.stringify(antTurn3.body.messages).includes('ANT_TURN_2_SHOULD_ROLLBACK'), `${label}: Anthropic failed Turn 2 text must not remain in history`);

  ws.close();
}

test('Feat_261225_3 TT145 Playground E2E (console.html): OpenAI & Anthropic HTTP 200 SSE error rollback + session quota rollback', async (t) => {
  await runPlaygroundSseRollbackSuite(t, 'console.html', 'src/web/console.html', false);
});

test('Feat_261225_3 TT145 Playground E2E (harness/ui/index.html): OpenAI & Anthropic HTTP 200 SSE error rollback + session quota rollback', async (t) => {
  await runPlaygroundSseRollbackSuite(t, 'harness/ui/index.html', 'harness/ui/index.html', true);
});
