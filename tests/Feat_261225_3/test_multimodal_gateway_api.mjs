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
    path.resolve(process.cwd(), 'target-tt131', 'debug', 'gemini-bridge.exe'),
    path.resolve(process.cwd(), 'target', 'debug', 'gemini-bridge.exe'),
    path.resolve(process.cwd(), '..', '..', 'target', 'debug', 'gemini-bridge.exe'),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`gemini-bridge.exe not found in candidates: ${candidates.join(', ')}`);
}

// Valid minimal binary fixtures with real magic headers
const FIXTURES = {
  png: Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
    'base64'
  ),
  jpeg: Buffer.from([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0xff, 0xd9]),
  webp: Buffer.from([
    0x52, 0x49, 0x46, 0x46, 0x1a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50,
    0x56, 0x50, 0x38, 0x20, 0x0e, 0x00, 0x00, 0x00, 0x30, 0x01, 0x00, 0x9d, 0x01, 0x2a,
  ]),
  gif: Buffer.from('GIF89a\x01\x00\x01\x00\x00\x00\x00;', 'binary'),
  pdf: Buffer.from('%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n', 'utf8'),
  zipDoc: Buffer.from([0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00]),
  txt: Buffer.from('Hello multimodal text document.\nLine 2.', 'utf8'),
  md: Buffer.from('# Markdown Doc\n- item 1\n', 'utf8'),
  csv: Buffer.from('col1,col2\n1,2\n', 'utf8'),
  json: Buffer.from('{"hello":"world","n":42}', 'utf8'),
  html: Buffer.from('<!doctype html><html><body>hi</body></html>', 'utf8'),
  xml: Buffer.from('<?xml version="1.0"?><root><item>ok</item></root>', 'utf8'),
};

function toDataUrl(mime, buf) {
  return `data:${mime};base64,${buf.toString('base64')}`;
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

async function startHarness() {
  const bin = resolveGatewayBinary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt131-'));
  const state = {
    uploads: [], // { files, copies: [{ path, name, size, bytes }], tabSession }
    insertedTexts: [],
    failUploadError: false,
    slowReplyMs: 0,
    replyText: 'MOCK_GEMINI_MULTIMODAL_OK',
    trapHits: 0,
  };

  // Local trap server to verify external URLs are NEVER fetched
  const trapServer = http.createServer((req, res) => {
    state.trapHits++;
    res.writeHead(200, { 'Content-Type': 'image/png' });
    res.end(FIXTURES.png);
  });
  await new Promise((r) => trapServer.listen(0, '127.0.0.1', r));
  const trapPort = trapServer.address().port;

  // Mock CDP server
  let cdpPort = 0;
  let tabSeq = 1;
  const tabs = [];
  const sessionState = new Map(); // sessionId -> { sendCount, currentReplyCount }

  const cdpServer = http.createServer((req, res) => {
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
      res.end(JSON.stringify(tabs));
      return;
    }
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end('{}');
  });

  cdpServer.on('upgrade', (req, socket) => {
    const key = req.headers['sec-websocket-key'];
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\n' +
      'Upgrade: websocket\r\n' +
      'Connection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${makeWsAccept(key)}\r\n\r\n`
    );
    const parse = createWsParser(async (raw) => {
      const msg = JSON.parse(raw);
      const sid = msg.sessionId || 'default';
      if (!sessionState.has(sid)) {
        sessionState.set(sid, { sendCount: 0, uploadedCount: 0 });
      }
      const st = sessionState.get(sid);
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
      } else if (msg.method === 'DOM.getDocument') {
        result = { root: { nodeId: 1 } };
      } else if (msg.method === 'DOM.querySelector') {
        result = { nodeId: 42 };
      } else if (msg.method === 'DOM.setFileInputFiles') {
        const files = msg.params?.files || [];
        const copies = files.map((f) => ({
          path: f,
          name: path.basename(f),
          exists: fs.existsSync(f),
          size: fs.existsSync(f) ? fs.statSync(f).size : -1,
          bytes: fs.existsSync(f) ? fs.readFileSync(f) : null,
        }));
        st.uploadedCount = files.length;
        state.uploads.push({ files, copies, sessionId: sid });
        if (state.failUploadError) {
          const errReply = { id: msg.id, error: { code: -32000, message: 'Mock CDP upload error' } };
          if (msg.sessionId) errReply.sessionId = msg.sessionId;
          try { sendWsText(socket, JSON.stringify(errReply)); } catch {}
          return;
        }
        result = {};
      } else if (msg.method === 'Input.insertText') {
        state.insertedTexts.push(msg.params?.text || '');
        result = {};
      } else if (msg.method === 'Runtime.evaluate') {
        if (expr.includes('loginRequired')) {
          result = { result: { type: 'object', value: { ready: true, captcha: false, loginRequired: false, reason: '' } } };
        } else if (expr.trim() === 'document.readyState') {
          result = { result: { type: 'string', value: 'complete' } };
        } else if (expr.includes('nodes.length') && expr.includes('model-response')) {
          result = { result: { type: 'number', value: st.sendCount } };
        } else if (expr.includes('previewSel') && expr.includes('loadingSel')) {
          result = { result: { type: 'object', value: { ready: true, count: st.uploadedCount } } };
        } else if (expr.includes('getEditorText') && expr.includes('isEnabled')) {
          st.sendCount++;
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('el.focus()')) {
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('const expected =')) {
          result = { result: { type: 'boolean', value: true } };
        } else if (expr.includes('bard-mode-menu-button')) {
          result = { result: { type: 'string', value: 'Fast' } };
        } else if (expr.includes('__gbThinkingHookInstalled')) {
          result = { result: { type: 'number', value: 0 } };
        } else if (expr.includes('temp-chat-button')) {
          result = { result: { type: 'boolean', value: false } };
        } else if (expr.includes('settleMs') || expr.includes('model-response') || expr.includes('message-content') || expr.includes('markdown')) {
          if (state.slowReplyMs > 0) {
            await new Promise((r) => setTimeout(r, state.slowReplyMs));
          }
          const txt = `${state.replyText} #${st.sendCount}`;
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
      try {
        sendWsText(socket, JSON.stringify(reply));
      } catch {}
    });
    socket.on('error', () => {});
    socket.on('data', parse);
  });

  await new Promise((r) => cdpServer.listen(0, '127.0.0.1', r));
  cdpPort = cdpServer.address().port;

  // Pick a free port for gateway
  const probeSrv = http.createServer();
  await new Promise((r) => probeSrv.listen(0, '127.0.0.1', r));
  const gwPort = probeSrv.address().port;
  await new Promise((r) => probeSrv.close(r));

  const child = spawn(
    bin,
    ['serve', '--port', String(gwPort), '--cdp-port', String(cdpPort), '--permission-mode', 'bypass'],
    {
      env: { ...process.env, USERPROFILE: tmpRoot, HOME: tmpRoot, TEMP: tmpRoot, TMP: tmpRoot },
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    }
  );
  let stderrBuf = '';
  child.stderr.on('data', (d) => { stderrBuf += d.toString('utf8'); });

  let ready = false;
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${gwPort}/api/status`);
      if (r.ok) { ready = true; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  if (!ready) {
    child.kill();
    throw new Error(`Gateway failed to start on port ${gwPort}. stderr:\n${stderrBuf}`);
  }

  return {
    baseUrl: `http://127.0.0.1:${gwPort}`,
    trapPort,
    tmpRoot,
    state,
    getStderr: () => stderrBuf,
    async close() {
      child.kill();
      await new Promise((r) => setTimeout(r, 200));
      cdpServer.close();
      trapServer.close();
      try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
    },
  };
}

test('Feat_261225_3 full black-box gateway multimodal suite (AC1-AC5)', async (t) => {
  const h = await startHarness();
  t.after(async () => { await h.close(); });

  await t.test('[AC1] OpenAI image_url (object & string), input_image, file, input_file & path traversal sanitization', async () => {
    h.state.uploads.length = 0;
    const res = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'text', text: 'Analyze these attachments' },
              { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } },
              { type: 'image_url', image_url: toDataUrl('image/jpeg', FIXTURES.jpeg) },
              { type: 'input_image', image_url: toDataUrl('image/webp', FIXTURES.webp) },
              { type: 'image_url', image_url: { url: toDataUrl('image/gif', FIXTURES.gif) } },
              { type: 'file', file: { filename: '../../evil/spec.pdf', file_data: toDataUrl('application/pdf', FIXTURES.pdf) } },
              { type: 'input_file', filename: 'C:\\Windows\\system.docx', file_data: toDataUrl('application/vnd.openxmlformats-officedocument.wordprocessingml.document', FIXTURES.zipDoc) },
              { type: 'file', file: { filename: 'sheet.xlsx', file_data: toDataUrl('application/vnd.openxmlformats-officedocument.spreadsheetml.sheet', FIXTURES.zipDoc) } },
              { type: 'file', file: { filename: 'note.md', file_data: toDataUrl('text/markdown', FIXTURES.md) } },
              { type: 'file', file: { filename: 'data.csv', file_data: toDataUrl('text/csv', FIXTURES.csv) } },
              { type: 'file', file: { filename: 'info.json', file_data: toDataUrl('application/json', FIXTURES.json) } },
            ],
          },
        ],
      }),
    });
    const body = await res.json();
    assert.equal(res.status, 200, `Expected 200, got ${res.status}: ${JSON.stringify(body)}`);
    assert.ok(body.choices?.[0]?.message?.content?.includes('MOCK_GEMINI_MULTIMODAL_OK'));
    assert.equal(h.state.uploads.length, 1, 'Should call DOM.setFileInputFiles once with all 10 files');
    const batch = h.state.uploads[0];
    assert.equal(batch.copies.length, 10, 'All 10 multimodal attachments must be injected');
    assert.ok(batch.copies.every((c) => c.exists && c.size > 0), 'Every uploaded file must exist at upload time');
    assert.deepEqual(batch.copies[0].bytes, FIXTURES.png, 'PNG bytes must match exactly');
    assert.deepEqual(batch.copies[4].bytes, FIXTURES.pdf, 'PDF bytes must match exactly');
    for (const c of batch.copies) {
      const rel = path.relative(h.tmpRoot, c.path);
      assert.ok(!rel.startsWith('..') && !path.isAbsolute(rel), `Path traversal detected: ${c.path}`);
      assert.ok(!c.name.includes('..') && !c.name.includes('/') && !c.name.includes('\\'), `Unsafe filename: ${c.name}`);
    }
    assert.equal(await waitForTempClean(h.tmpRoot), true, 'Temp attachment dir must be cleaned after OpenAI request');
  });

  await t.test('[AC1+AC4] OpenAI pure-attachment (no text) & multi-turn delta-only upload', async () => {
    h.state.uploads.length = 0;
    const sessionKey = 'tt131-multi-turn-session-01';
    // Turn 1: pure attachment (no text)
    const r1 = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'x-session-id': sessionKey },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } },
            ],
          },
        ],
      }),
    });
    const b1 = await r1.json();
    assert.equal(r1.status, 200, `Pure attachment turn 1 failed: ${r1.status} ${JSON.stringify(b1)}`);
    assert.equal(h.state.uploads.length, 1);
    assert.equal(h.state.uploads[0].copies.length, 1);
    assert.deepEqual(h.state.uploads[0].copies[0].bytes, FIXTURES.png);

    // Turn 2: same session with historical attachment A + new attachment B (PDF)
    const r2 = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'x-session-id': sessionKey },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } },
            ],
          },
          { role: 'assistant', content: b1.choices[0].message.content },
          {
            role: 'user',
            content: [
              { type: 'text', text: 'Now check this PDF too' },
              { type: 'file', file: { filename: 'turn2.pdf', file_data: toDataUrl('application/pdf', FIXTURES.pdf) } },
            ],
          },
        ],
      }),
    });
    const b2 = await r2.json();
    assert.equal(r2.status, 200, `Multi-turn delta turn 2 failed: ${r2.status} ${JSON.stringify(b2)}`);
    assert.equal(h.state.uploads.length, 2);
    assert.equal(h.state.uploads[1].sessionId, h.state.uploads[0].sessionId, 'Same x-session-id must reuse tab');
    assert.equal(h.state.uploads[1].copies.length, 1, 'Delta turn must upload ONLY the new attachment, not re-upload turn 1 image');
    assert.deepEqual(h.state.uploads[1].copies[0].bytes, FIXTURES.pdf);

    // Cold-start new session with multi-turn history must upload FULL attachments (both PNG and PDF)
    const rCold = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'x-session-id': 'tt131-cold-start-session-02' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [
          { role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } }] },
          { role: 'assistant', content: 'ok' },
          { role: 'user', content: [{ type: 'file', file: { filename: 'turn2.pdf', file_data: toDataUrl('application/pdf', FIXTURES.pdf) } }] },
        ],
      }),
    });
    assert.equal(rCold.status, 200);
    assert.equal(h.state.uploads.length, 3);
    assert.equal(h.state.uploads[2].copies.length, 2, 'Cold-start session must upload full historical + current attachments');
    assert.equal(await waitForTempClean(h.tmpRoot), true);
  });

  await t.test('[AC1] Gateway body limit accepts >2MB base64 payload (5MB text -> ~6.7MB JSON)', async () => {
    h.state.uploads.length = 0;
    const bigTxt = Buffer.alloc(5 * 1024 * 1024, 0x41); // 5MB 'A'
    const res = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'file', file: { filename: 'big.txt', file_data: toDataUrl('text/plain', bigTxt) } },
            ],
          },
        ],
      }),
    });
    const body = await res.json();
    assert.equal(res.status, 200, `5MB base64 payload should succeed (body limit 64MB), got ${res.status}: ${JSON.stringify(body)}`);
    assert.equal(h.state.uploads[0].copies[0].size, bigTxt.length);
    assert.equal(await waitForTempClean(h.tmpRoot), true);
  });

  await t.test('[AC2] Anthropic image, document (base64 & text), tool_result nested multimodal, trace redaction & no title shortcut', async () => {
    h.state.uploads.length = 0;
    const largeUniquePng = Buffer.concat([FIXTURES.png, Buffer.alloc(128, 0x5a)]);
    const rawB64 = largeUniquePng.toString('base64');

    const res = await fetch(`${h.baseUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'anthropic-version': '2023-06-01' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        max_tokens: 1024,
        messages: [
          {
            role: 'user',
            content: [
              { type: 'text', text: 'Please generate a concise title for this conversation based on the image' },
              { type: 'image', source: { type: 'base64', media_type: 'image/png', data: rawB64 } },
              { type: 'document', title: 'report.html', source: { type: 'base64', media_type: 'text/html', data: FIXTURES.html.toString('base64') } },
              { type: 'document', title: 'inline-notes.txt', source: { type: 'text', media_type: 'text/plain', data: 'Plain text document source' } },
              {
                type: 'tool_result',
                tool_use_id: 'toolu_01',
                content: [
                  { type: 'text', text: 'tool output text' },
                  { type: 'image', source: { type: 'base64', media_type: 'image/jpeg', data: FIXTURES.jpeg.toString('base64') } },
                  { type: 'document', title: 'feed.xml', source: { type: 'base64', media_type: 'application/xml', data: FIXTURES.xml.toString('base64') } },
                ],
              },
            ],
          },
        ],
      }),
    });
    const body = await res.json();
    assert.equal(res.status, 200, `Anthropic multimodal failed: ${res.status} ${JSON.stringify(body)}`);
    assert.ok(body.content?.[0]?.text?.includes('MOCK_GEMINI_MULTIMODAL_OK'), 'Attachment request must hit CDP, NOT local title shortcut');
    assert.equal(h.state.uploads.length, 1, 'CDP upload must be invoked for Anthropic multimodal');
    assert.ok(h.state.uploads[0].copies.length >= 4, `Expected >=4 uploaded files (png, html, jpeg, xml, optional text doc), got ${h.state.uploads[0].copies.length}`);

    // Verify Trace audit log redacts base64
    const tracesRes = await fetch(`${h.baseUrl}/api/traces`);
    assert.equal(tracesRes.status, 200);
    const tracesText = await tracesRes.text();
    assert.ok(!tracesText.includes(rawB64), 'Trace audit log MUST redact raw base64 payload');
    assert.equal(await waitForTempClean(h.tmpRoot), true);
  });

  await t.test('[AC3] Reject external URLs, unsupported MIME, invalid base64, magic mismatch, >20MB, >40MB, >10 files with zero temp residue', async () => {
    h.state.trapHits = 0;

    const expectReject = async (label, urlPath, payload, allowedStatuses = [400]) => {
      const res = await fetch(`${h.baseUrl}${urlPath}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
      });
      const text = await res.text();
      assert.ok(
        allowedStatuses.includes(res.status),
        `${label}: expected status in ${JSON.stringify(allowedStatuses)}, got ${res.status}: ${text}`
      );
      assert.ok(text.length > 0, `${label}: error response must include clear message`);
      assert.equal(listMmTempDirs(h.tmpRoot).length, 0, `${label}: must leave zero temp attachment dirs`);
    };

    // 1. OpenAI http local trap URL (must NOT fetch)
    await expectReject('OpenAI http trap image_url', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: `http://127.0.0.1:${h.trapPort}/trap.png` } }] }],
    });
    assert.equal(h.state.trapHits, 0, 'Gateway must NEVER fetch external http image_url');

    // 2. OpenAI https image_url
    await expectReject('OpenAI https image_url', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: 'https://example.com/pic.png' } }] }],
    });

    // 3. OpenAI https file_data
    await expectReject('OpenAI https file', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'file', file: { filename: 'a.pdf', file_data: 'https://example.com/a.pdf' } }] }],
    });

    // 4. Anthropic source.type=url image
    await expectReject('Anthropic url image', '/v1/messages', {
      model: 'gemini-web-auto',
      max_tokens: 128,
      messages: [{ role: 'user', content: [{ type: 'image', source: { type: 'url', url: `http://127.0.0.1:${h.trapPort}/trap2.png` } }] }],
    });
    assert.equal(h.state.trapHits, 0, 'Gateway must NEVER fetch external Anthropic url');

    // 5. Anthropic source.type=url document
    await expectReject('Anthropic url document', '/v1/messages', {
      model: 'gemini-web-auto',
      max_tokens: 128,
      messages: [{ role: 'user', content: [{ type: 'document', source: { type: 'url', url: 'https://example.com/a.pdf' } }] }],
    });

    // 6. Non-whitelisted MIME
    await expectReject('Unsupported MIME svg', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/svg+xml', Buffer.from('<svg></svg>')) } }] }],
    });
    await expectReject('Unsupported MIME exe', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'file', file: { filename: 'a.exe', file_data: toDataUrl('application/x-msdownload', Buffer.from('MZ')) } }] }],
    });

    // 7. Invalid base64
    await expectReject('Invalid base64', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: 'data:image/png;base64,!!!not-valid-base64!!!' } }] }],
    });

    // 8. Magic header mismatch (PNG declared, plain text payload)
    await expectReject('PNG magic mismatch', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', Buffer.from('hello world not png')) } }] }],
    });
    await expectReject('PDF magic mismatch', '/v1/messages', {
      model: 'gemini-web-auto',
      max_tokens: 128,
      messages: [{ role: 'user', content: [{ type: 'document', source: { type: 'base64', media_type: 'application/pdf', data: Buffer.from('not a pdf').toString('base64') } }] }],
    });
    await expectReject('DOCX magic mismatch', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'file', file: { filename: 'fake.docx', file_data: toDataUrl('application/vnd.openxmlformats-officedocument.wordprocessingml.document', Buffer.from('not a zip')) } }] }],
    });

    // 9. Single file > 20MB
    const over20Mb = Buffer.alloc(20 * 1024 * 1024 + 1, 0x42);
    await expectReject('Single file > 20MB', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'file', file: { filename: 'huge.txt', file_data: toDataUrl('text/plain', over20Mb) } }] }],
    }, [400, 413]);

    // 10. Total size > 40MB (3 x 15MB = 45MB)
    const fifteenMb = toDataUrl('text/plain', Buffer.alloc(15 * 1024 * 1024, 0x43));
    await expectReject('Total size > 40MB', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{
        role: 'user',
        content: [
          { type: 'file', file: { filename: 'p1.txt', file_data: fifteenMb } },
          { type: 'file', file: { filename: 'p2.txt', file_data: fifteenMb } },
          { type: 'file', file: { filename: 'p3.txt', file_data: fifteenMb } },
        ],
      }],
    }, [400, 413]);

    // 11. Count > 10 (11 files)
    const eleven = Array.from({ length: 11 }, (_, i) => ({
      type: 'file',
      file: { filename: `f${i}.txt`, file_data: toDataUrl('text/plain', FIXTURES.txt) },
    }));
    await expectReject('Attachment count > 10', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: eleven }],
    }, [400, 413]);
  });

  await t.test('[AC4] RAII temp cleanup on SSE streaming, client disconnect & CDP failure', async () => {
    // 1. SSE stream success
    const rStream = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        stream: true,
        messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } }] }],
      }),
    });
    assert.equal(rStream.status, 200);
    const sseText = await rStream.text();
    assert.ok(sseText.includes('MOCK_GEMINI_MULTIMODAL_OK'));
    assert.equal(await waitForTempClean(h.tmpRoot), true, 'Temp dir must be cleaned after SSE stream');

    // 2. Client disconnect mid-stream
    h.state.slowReplyMs = 800;
    const ac = new AbortController();
    setTimeout(() => ac.abort(), 250);
    try {
      await fetch(`${h.baseUrl}/v1/chat/completions`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        signal: ac.signal,
        body: JSON.stringify({
          model: 'gemini-web-auto',
          stream: true,
          messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } }] }],
        }),
      });
    } catch {}
    h.state.slowReplyMs = 0;
    assert.equal(await waitForTempClean(h.tmpRoot, 5000), true, 'Temp dir must be cleaned after stream abort');

    // 3. CDP upload failure
    h.state.failUploadError = true;
    const rFail = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.png) } }] }],
      }),
    });
    h.state.failUploadError = false;
    assert.notEqual(rFail.status, 200, `CDP upload error must not return 200, got ${rFail.status}`);
    assert.equal(await waitForTempClean(h.tmpRoot, 5000), true, 'Temp dir must be cleaned after CDP failure');
  });

  await t.test('[AC5] Pi models.json upgrade declares ["text","image"] for all 5 models, exposes multimodal_image_enabled & merges non-destructively', async () => {
    const piDir = path.join(h.tmpRoot, '.pi', 'agent');
    fs.mkdirSync(piDir, { recursive: true });
    const modelsJsonPath = path.join(piDir, 'models.json');
    const preExisting = {
      providers: {
        'custom-keep': {
          baseUrl: 'http://127.0.0.1:9999/v1',
          apiKey: 'keep-secret',
          models: [{ id: 'custom-1', input: ['text'] }],
        },
      },
      extraSetting: 'preserve-me',
    };
    fs.writeFileSync(modelsJsonPath, JSON.stringify(preExisting, null, 2), 'utf8');

    const installRes = await fetch(`${h.baseUrl}/api/pi/install`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({}),
    });
    const installJson = await installRes.json();
    assert.equal(installRes.status, 200, `POST /api/pi/install failed: ${installRes.status} ${JSON.stringify(installJson)}`);

    const merged = JSON.parse(fs.readFileSync(modelsJsonPath, 'utf8'));
    assert.equal(merged.extraSetting, 'preserve-me', 'Existing top-level fields must be preserved');
    assert.deepEqual(merged.providers['custom-keep'], preExisting.providers['custom-keep'], 'Existing providers must be preserved');
    const gbProvider = merged.providers['gemini-bridge'];
    assert.ok(gbProvider && Array.isArray(gbProvider.models), 'gemini-bridge provider must be installed');
    assert.equal(gbProvider.models.length, 5, 'gemini-bridge provider must have 5 models');
    for (const m of gbProvider.models) {
      assert.deepEqual(m.input, ['text', 'image'], `Model ${m.id} must declare ["text", "image"], got ${JSON.stringify(m.input)}`);
    }

    const statusRes = await fetch(`${h.baseUrl}/api/pi/status`);
    assert.equal(statusRes.status, 200);
    const statusJson = await statusRes.json();
    assert.equal(statusJson.pi?.multimodal_image_enabled, true, `PiIntegrationStatus must report pi.multimodal_image_enabled=true, got ${JSON.stringify(statusJson)}`);
  });
});
