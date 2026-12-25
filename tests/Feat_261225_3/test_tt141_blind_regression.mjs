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
  pngB: Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAADklEQVQI12Ng+M9ADwACAwEAAb/4gAAAAABJRU5ErkJggg==',
    'base64'
  ),
  pdfA: Buffer.from('%PDF-1.4\n%TT141-A\n%%EOF\n', 'utf8'),
  pdfB: Buffer.from('%PDF-1.4\n%TT141-B\n%%EOF\n', 'utf8'),
  txtA: Buffer.from('TT141 doc A content', 'utf8'),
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

async function startHarness() {
  const bin = resolveGatewayBinary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt141-'));
  const uploads = [];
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
        webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/browser/tt141`,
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
      const msg = JSON.parse(raw);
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
      } else if (msg.method === 'Page.navigate') {
        result = { frameId: 'frame-1' };
      } else if (msg.method === 'DOM.getDocument') {
        result = { root: { nodeId: 1 } };
      } else if (msg.method === 'DOM.querySelector') {
        result = { nodeId: 42 };
      } else if (msg.method === 'DOM.setFileInputFiles') {
        const files = msg.params?.files || [];
        const items = files.map((fp) => ({
          path: fp,
          name: path.basename(fp),
          bytes: fs.existsSync(fp) ? fs.readFileSync(fp) : null,
        }));
        st.uploadedCount = items.length;
        uploads.push({ sessionId: sid, count: items.length, items });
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
          const txt = `TT141_REPLY #${st.sendCount}`;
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
    async close() {
      child.kill();
      await new Promise((r) => setTimeout(r, 200));
      cdpServer.close();
      try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
    },
  };
}

test('Feat_261225_3 TT141 blind regression suite (cold-start history, session limits, 40MB+ body, protocol switch)', async (t) => {
  const h = await startHarness();
  t.after(async () => { await h.close(); });

  await t.test('[AC1+AC4] OpenAI cold-start recovers full multi-turn historical attachments & warm text follow-up uploads 0 files', async () => {
    h.uploads.length = 0;
    const msg1 = {
      role: 'user',
      content: [
        { type: 'text', text: '第1轮两份附件' },
        { type: 'image_url', image_url: { url: toDataUrl('image/png', FIX.pngA) } },
        { type: 'file', file: { filename: 'hist_a.pdf', file_data: toDataUrl('application/pdf', FIX.pdfA) } },
      ],
    };
    const r1 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-oai-warm' },
      body: JSON.stringify({ model: 'gemini-2.5-flash', messages: [msg1] }),
    });
    assert.equal(r1.status, 200);
    assert.equal(h.uploads.length, 1);
    assert.equal(h.uploads[0].count, 2);

    // Turn 2 on SAME session with pure text follow-up: MUST NOT re-upload historical attachments
    const r2 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-oai-warm' },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        messages: [
          msg1,
          { role: 'assistant', content: '已收到两份附件' },
          { role: 'user', content: '请基于上面的附件总结重点' },
        ],
      }),
    });
    assert.equal(r2.status, 200);
    assert.equal(h.uploads.length, 1, 'Warm pure-text follow-up must not re-upload historical attachments');

    // Turn 3 on NEW session (cold start) with historical attachments + pure text follow-up:
    // MUST recover and upload both historical attachments!
    const r3 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-oai-cold-recover' },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        messages: [
          msg1,
          { role: 'assistant', content: '已收到两份附件' },
          { role: 'user', content: '冷启动续聊，继续分析刚才的附件' },
        ],
      }),
    });
    assert.equal(r3.status, 200);
    assert.equal(h.uploads.length, 2, 'Cold start must upload historical attachments');
    assert.equal(h.uploads[1].count, 2);
    assert.deepEqual(h.uploads[1].items[0].bytes, FIX.pngA);
    assert.deepEqual(h.uploads[1].items[1].bytes, FIX.pdfA);

    // Turn 4 on ANOTHER new session with 2 historical + 1 current attachment = 3 total
    const r4 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-oai-cold-3files' },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        messages: [
          msg1,
          { role: 'assistant', content: '收到' },
          {
            role: 'user',
            content: [
              { type: 'text', text: '再加一张新图' },
              { type: 'image_url', image_url: { url: toDataUrl('image/png', FIX.pngB) } },
            ],
          },
        ],
      }),
    });
    assert.equal(r4.status, 200);
    assert.equal(h.uploads.length, 3);
    assert.equal(h.uploads[2].count, 3, 'Cold start must include all historical + current attachments');
    assert.deepEqual(h.uploads[2].items[2].bytes, FIX.pngB);
    assert.ok(await waitForTempClean(h.tmpRoot), 'Temp dirs must clean up completely');
  });

  await t.test('[AC2+AC4] Anthropic cold-start recovers historical image + nested tool_result document & warm follow-up uploads 0', async () => {
    h.uploads.length = 0;
    const histMsg = {
      role: 'user',
      content: [
        { type: 'image', source: { type: 'base64', media_type: 'image/png', data: FIX.pngA.toString('base64') } },
        {
          type: 'tool_result',
          tool_use_id: 'tu_hist_1',
          content: [
            { type: 'document', title: 'tool_doc.pdf', source: { type: 'base64', media_type: 'application/pdf', data: FIX.pdfB.toString('base64') } },
          ],
        },
      ],
    };

    const r1 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-ant-warm' },
      body: JSON.stringify({ model: 'claude-3-7-sonnet', max_tokens: 128, messages: [histMsg] }),
    });
    assert.equal(r1.status, 200);
    assert.equal(h.uploads.length, 1);
    assert.equal(h.uploads[0].count, 2);

    // Warm follow-up pure text -> 0 upload
    const r2 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-ant-warm' },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 128,
        messages: [
          histMsg,
          { role: 'assistant', content: [{ type: 'text', text: '明白' }] },
          { role: 'user', content: '继续解释一下' },
        ],
      }),
    });
    assert.equal(r2.status, 200);
    assert.equal(h.uploads.length, 1, 'Anthropic warm text follow-up must not re-upload');

    // Cold start on new session -> recovers all 2 historical attachments
    const r3 = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-ant-cold' },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 128,
        messages: [
          histMsg,
          { role: 'assistant', content: [{ type: 'text', text: '明白' }] },
          { role: 'user', content: '冷启动追问' },
        ],
      }),
    });
    assert.equal(r3.status, 200);
    assert.equal(h.uploads.length, 2);
    assert.equal(h.uploads[1].count, 2);
    assert.deepEqual(h.uploads[1].items[0].bytes, FIX.pngA);
    assert.deepEqual(h.uploads[1].items[1].bytes, FIX.pdfB);
    assert.ok(await waitForTempClean(h.tmpRoot));
  });

  await t.test('[AC1+AC3] Session-level multi-turn cumulative limit (10 pass, 11 reject), >40MB base64 JSON body acceptance & scheme rejections', async () => {
    h.uploads.length = 0;
    const makePngItems = (n) =>
      Array.from({ length: n }, () => ({
        type: 'image_url',
        image_url: { url: toDataUrl('image/png', FIX.pngA) },
      }));

    // 5 historical + 5 current = 10 -> MUST PASS
    const r10 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-limit-10' },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        messages: [
          { role: 'user', content: makePngItems(5) },
          { role: 'assistant', content: 'ok' },
          { role: 'user', content: makePngItems(5) },
        ],
      }),
    });
    assert.equal(r10.status, 200, 'Cumulative 10 attachments across turns must succeed');
    assert.equal(h.uploads[h.uploads.length - 1].count, 10);

    // 6 historical + 5 current = 11 -> MUST REJECT (400/413) with 0 temp residue
    const r11 = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-limit-11' },
      body: JSON.stringify({
        model: 'gemini-2.5-flash',
        messages: [
          { role: 'user', content: makePngItems(6) },
          { role: 'assistant', content: 'ok' },
          { role: 'user', content: makePngItems(5) },
        ],
      }),
    });
    assert.ok([400, 413].includes(r11.status), `Cumulative 11 attachments must be rejected, got ${r11.status}`);
    assert.ok(await waitForTempClean(h.tmpRoot));

    // >40MB base64 JSON payload (2 x 16MB raw TXT = 32MB raw <= 40MB, ~42.7MB base64 JSON <= 64MB)
    const big16M = Buffer.alloc(16 * 1024 * 1024, 0x61); // 'a'
    const bigDataUrl = toDataUrl('text/plain', big16M);
    const bigBody = JSON.stringify({
      model: 'gemini-2.5-flash',
      messages: [
        {
          role: 'user',
          content: [
            { type: 'file', file: { filename: 'part1.txt', file_data: bigDataUrl } },
            { type: 'file', file: { filename: 'part2.txt', file_data: bigDataUrl } },
          ],
        },
      ],
    });
    assert.ok(Buffer.byteLength(bigBody) > 40 * 1024 * 1024, 'JSON body must exceed 40MB');
    const rBig = await fetch(`${h.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt141-big-42mb' },
      body: bigBody,
    });
    assert.equal(rBig.status, 200, `42.7MB base64 JSON payload must be accepted by 64MB body limit, got ${rBig.status}`);
    assert.ok(await waitForTempClean(h.tmpRoot));

    // Non-data schemes (file://, ftp://, javascript:) & Anthropic document source.type=url
    for (const badUrl of ['file:///C:/Windows/win.ini', 'ftp://example.com/a.png', 'javascript:alert(1)']) {
      const rBad = await fetch(`${h.gwUrl}/v1/chat/completions`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          model: 'gemini-2.5-flash',
          messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: badUrl } }] }],
        }),
      });
      assert.equal(rBad.status, 400, `Scheme ${badUrl} must return 400`);
    }

    const rAntDocUrl = await fetch(`${h.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        model: 'claude-3-7-sonnet',
        max_tokens: 64,
        messages: [
          {
            role: 'user',
            content: [{ type: 'document', source: { type: 'url', url: 'https://example.com/secret.pdf' } }],
          },
        ],
      }),
    });
    assert.equal(rAntDocUrl.status, 400, 'Anthropic document source.type=url must return 400');
    assert.ok(await waitForTempClean(h.tmpRoot));
  });
});

test('Feat_261225_3 TT141 Playground browser E2E: valid drop, protocol switch re-serialization & clear chat clears attachments', async (t) => {
  const browserPath = resolveBrowserBinary();
  const capturedBodies = [];

  // Lightweight HTTP stub capturing exact Playground outgoing OpenAI/Anthropic payloads
  const consoleHtml = fs.readFileSync(path.resolve(process.cwd(), 'src', 'web', 'console.html'), 'utf8');
  const stubServer = http.createServer(async (req, res) => {
    if (req.method === 'GET' && req.url === '/') {
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      res.end(consoleHtml);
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
      const body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      capturedBodies.push({ url: req.url, body });
      if (body.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', 'cache-control': 'no-cache' });
        if (req.url === '/v1/chat/completions') {
          res.write(`data: ${JSON.stringify({ id: 'chatcmpl-tt141', object: 'chat.completion.chunk', choices: [{ index: 0, delta: { content: 'STUB_OAI_OK' } }] })}\n\n`);
          res.write('data: [DONE]\n\n');
        } else {
          res.write(`event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'STUB_ANT_OK' } })}\n\n`);
          res.write(`event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`);
        }
        res.end();
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      if (req.url === '/v1/chat/completions') {
        res.end(JSON.stringify({
          id: 'chatcmpl-tt141',
          object: 'chat.completion',
          choices: [{ index: 0, message: { role: 'assistant', content: 'STUB_OAI_OK' }, finish_reason: 'stop' }],
        }));
      } else {
        res.end(JSON.stringify({
          id: 'msg-tt141',
          type: 'message',
          role: 'assistant',
          content: [{ type: 'text', text: 'STUB_ANT_OK' }],
          stop_reason: 'end_turn',
        }));
      }
      return;
    }
    res.writeHead(404);
    res.end();
  });

  const stubPort = await getFreePort();
  await new Promise((r) => stubServer.listen(stubPort, '127.0.0.1', r));
  const cdpPort = await getFreePort();
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt141-edge-'));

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
    fs.rmSync(userDataDir, { recursive: true, force: true });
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
  assert.ok(wsUrl, 'Headless browser CDP failed to start');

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
    throw new Error(`waitFor timeout: ${expr}`);
  };

  await send('Page.enable');
  await send('Runtime.enable');
  await send('Page.navigate', { url: `http://127.0.0.1:${stubPort}/` });
  await waitFor(`document.readyState === 'complete' && !!document.getElementById('pgDropZone')`);
  await evalJs(`switchTab('playground', document.querySelector("button[onclick*=playground]"))`);
  await waitFor(`document.getElementById('tab-playground').classList.contains('active')`);

  // 1. Valid file drop onto #pgDropZone adds PNG + PDF chips
  await evalJs(`(() => {
    const mk = (b64, name, type) => {
      const bin = atob(b64);
      const u8 = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
      return new File([u8], name, { type });
    };
    const dt = new DataTransfer();
    dt.items.add(mk(${JSON.stringify(FIX.pngA.toString('base64'))}, 'dropped.png', 'image/png'));
    dt.items.add(mk(${JSON.stringify(FIX.pdfA.toString('base64'))}, 'dropped.pdf', 'application/pdf'));
    document.getElementById('pgDropZone').dispatchEvent(new DragEvent('drop', { dataTransfer: dt, bubbles: true, cancelable: true }));
  })()`);
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);

  // 2. Send via OpenAI
  await evalJs(`(() => {
    document.getElementById('pgProto').value = 'openai';
    document.getElementById('pgInput').value = '第1轮图文';
    document.getElementById('pgSendBtn').click();
  })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('STUB_OAI_OK')`);
  assert.equal(capturedBodies.length, 1);
  assert.equal(capturedBodies[0].url, '/v1/chat/completions');
  const oaiUserContent = capturedBodies[0].body.messages[0].content;
  assert.ok(Array.isArray(oaiUserContent) && oaiUserContent.some((p) => p.type === 'image_url') && oaiUserContent.some((p) => p.type === 'file'));

  // 3. Switch mid-conversation to Anthropic and send follow-up -> historical user message MUST re-serialize as Anthropic image & document blocks!
  await evalJs(`(() => {
    document.getElementById('pgProto').value = 'anthropic';
    document.getElementById('pgInput').value = '切换协议追问';
    document.getElementById('pgSendBtn').click();
  })()`);
  await waitFor(`document.getElementById('chatBox').innerText.includes('STUB_ANT_OK')`);
  assert.equal(capturedBodies.length, 2);
  assert.equal(capturedBodies[1].url, '/v1/messages');
  const antHistContent = capturedBodies[1].body.messages[0].content;
  assert.ok(Array.isArray(antHistContent), 'Anthropic re-serialized historical content must be array');
  assert.ok(antHistContent.some((p) => p.type === 'image' && p.source?.type === 'base64'), 'Historical PNG must re-serialize to Anthropic image block');
  assert.ok(antHistContent.some((p) => p.type === 'document' && p.source?.type === 'base64'), 'Historical PDF must re-serialize to Anthropic document block');
  assert.ok(!antHistContent.some((p) => p.type === 'image_url' || p.type === 'file'), 'Must not leak OpenAI block types into Anthropic payload');

  // 4. Add attachment then click real "清空" button -> pending attachments must also clear
  await evalJs(`(() => {
    const dt = new DataTransfer();
    dt.items.add(new File(['hello'], 'note.txt', { type: 'text/plain' }));
    document.getElementById('pgDropZone').dispatchEvent(new DragEvent('drop', { dataTransfer: dt, bubbles: true, cancelable: true }));
  })()`);
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 1`);
  const clickedClear = await evalJs(`(() => {
    const btns = Array.from(document.querySelectorAll('#tab-playground button'));
    const target = btns.find((b) => (b.textContent || '').trim() === '清空');
    if (!target) return '';
    target.click();
    return target.textContent.trim();
  })()`);
  assert.equal(clickedClear, '清空');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 0`);

  // 5. Add attachment then click real "新会话" button -> pending attachments must also clear
  await evalJs(`(() => {
    const dt = new DataTransfer();
    dt.items.add(new File(['hello2'], 'note2.txt', { type: 'text/plain' }));
    document.getElementById('pgDropZone').dispatchEvent(new DragEvent('drop', { dataTransfer: dt, bubbles: true, cancelable: true }));
  })()`);
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 1`);
  const clickedNew = await evalJs(`(() => {
    const btns = Array.from(document.querySelectorAll('#tab-playground button'));
    const target = btns.find((b) => (b.textContent || '').trim() === '新会话');
    if (!target) return '';
    target.click();
    return target.textContent.trim();
  })()`);
  assert.equal(clickedNew, '新会话');
  await waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 0`);

  ws.close();
});
