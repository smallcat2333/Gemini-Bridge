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
    path.resolve(process.cwd(), 'target-tt131', 'debug', 'gemini-bridge.exe'),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`gemini-bridge.exe not found in candidates: ${candidates.join(', ')}`);
}

const FIXTURES = {
  pngA: Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
    'base64'
  ),
  pngB: Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAADklEQVQI12Ng+M9ADwACAwEAAb/4gAAAAABJRU5ErkJggg==',
    'base64'
  ),
  jpeg: Buffer.from([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0xff, 0xd9]),
  webp: Buffer.from([
    0x52, 0x49, 0x46, 0x46, 0x1a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50,
    0x56, 0x50, 0x38, 0x20, 0x0e, 0x00, 0x00, 0x00, 0x30, 0x01, 0x00, 0x9d, 0x01, 0x2a,
  ]),
  gif: Buffer.from('GIF89a\x01\x00\x01\x00\x00\x00\x00;', 'binary'),
  pdf: Buffer.from('%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n', 'utf8'),
  html: Buffer.from('<!doctype html><html><body>edge</body></html>', 'utf8'),
  xml: Buffer.from('<?xml version="1.0"?><edge>ok</edge>', 'utf8'),
  txt: Buffer.from('edge text payload', 'utf8'),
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

async function startHarness() {
  const bin = resolveGatewayBinary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt137-edge-'));
  const state = {
    uploads: [],
    navigations: [],
    trapHits: 0,
    previewError: false,
  };

  const trapServer = http.createServer((req, res) => {
    state.trapHits++;
    res.writeHead(200, { 'Content-Type': 'image/png' });
    res.end(FIXTURES.pngA);
  });
  await new Promise((r) => trapServer.listen(0, '127.0.0.1', r));
  const trapPort = trapServer.address().port;

  let cdpPort = 0;
  let tabSeq = 1;
  const tabs = [];
  const sessionState = new Map();

  const cdpServer = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    if (req.url === '/json/version') {
      res.end(JSON.stringify({
        Browser: 'Chrome/135.0.0.0',
        'Protocol-Version': '1.3',
        webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/browser/1`,
      }));
    } else if (req.url === '/json/list' || req.url === '/json') {
      res.end(JSON.stringify(tabs));
    } else {
      res.end('{}');
    }
  });

  cdpServer.on('upgrade', (req, socket) => {
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${makeWsAccept(req.headers['sec-websocket-key'])}\r\n\r\n`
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
      } else if (msg.method === 'Page.navigate') {
        state.navigations.push({ sessionId: sid, url: msg.params?.url || '' });
        result = { frameId: 'frame-1' };
      } else if (msg.method === 'DOM.getDocument') {
        result = { root: { nodeId: 1 } };
      } else if (msg.method === 'DOM.querySelector') {
        result = { nodeId: 42 };
      } else if (msg.method === 'DOM.setFileInputFiles') {
        const files = msg.params?.files || [];
        const copies = files.map((f) => ({
          path: f,
          name: path.basename(f),
          size: fs.existsSync(f) ? fs.statSync(f).size : -1,
          bytes: fs.existsSync(f) ? fs.readFileSync(f) : null,
        }));
        st.uploadedCount = files.length;
        state.uploads.push({ files, copies, sessionId: sid });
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
              value: state.previewError
                ? { ready: false, count: 0, loading: false, error: 'Unsupported file upload error' }
                : { ready: true, count: st.uploadedCount, loading: false, error: '' },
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
          const txt = `EDGE_OK #${st.sendCount} (sid=${sid})`;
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
    });
    socket.on('error', () => {});
    socket.on('data', parse);
  });

  await new Promise((r) => cdpServer.listen(0, '127.0.0.1', r));
  cdpPort = cdpServer.address().port;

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
    async close() {
      child.kill();
      await new Promise((r) => setTimeout(r, 200));
      cdpServer.close();
      trapServer.close();
      try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
    },
  };
}

test('Feat_261225_3 TT137 independent edge-case suite (AC1-AC5)', async (t) => {
  const h = await startHarness();
  t.after(async () => { await h.close(); });

  await t.test('[AC1] OpenAI HTML/XML/TXT documents, trace redaction & no local title shortcut with attachment', async () => {
    h.state.uploads.length = 0;
    const uniquePng = Buffer.concat([FIXTURES.pngA, Buffer.alloc(96, 0x6b)]);
    const rawB64 = uniquePng.toString('base64');

    const res = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'text', text: 'Generate a short title for this chat' },
              { type: 'image_url', image_url: { url: `data:image/png;base64,${rawB64}` } },
              { type: 'file', file: { filename: 'page.html', file_data: toDataUrl('text/html', FIXTURES.html) } },
              { type: 'file', file: { filename: 'data.xml', file_data: toDataUrl('application/xml', FIXTURES.xml) } },
              { type: 'file', file: { filename: 'plain.txt', file_data: toDataUrl('text/plain', FIXTURES.txt) } },
            ],
          },
        ],
      }),
    });
    const body = await res.json();
    assert.equal(res.status, 200, `Expected 200, got ${res.status}: ${JSON.stringify(body)}`);
    assert.ok(body.choices?.[0]?.message?.content?.includes('EDGE_OK'), 'OpenAI attachment request must not hit local title shortcut');
    assert.equal(h.state.uploads.length, 1);
    assert.equal(h.state.uploads[0].copies.length, 4);

    const tracesText = await (await fetch(`${h.baseUrl}/api/traces`)).text();
    assert.ok(!tracesText.includes(rawB64), 'OpenAI trace must redact raw base64');
    assert.equal(await waitForTempClean(h.tmpRoot), true);
  });

  await t.test('[AC1+AC4] Implicit session (no x-session-id): distinct pure-attachment requests get distinct session keys or reset tab', async () => {
    h.state.uploads.length = 0;
    h.state.navigations.length = 0;
    const rA = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } }] }],
      }),
    });
    assert.equal(rA.status, 200);
    const sessionsAfterA = await (await fetch(`${h.baseUrl}/api/sessions`)).json();

    const navCountBeforeB = h.state.navigations.length;
    const rB = await fetch(`${h.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngB) } }] }],
      }),
    });
    assert.equal(rB.status, 200);
    const sessionsAfterB = await (await fetch(`${h.baseUrl}/api/sessions`)).json();
    assert.equal(h.state.uploads.length, 2);

    const keyA = JSON.stringify(sessionsAfterA);
    const keyB = JSON.stringify(sessionsAfterB);
    const isolated =
      h.state.uploads[0].sessionId !== h.state.uploads[1].sessionId ||
      h.state.navigations.length > navCountBeforeB ||
      keyA !== keyB;
    assert.ok(
      isolated,
      `Distinct pure-attachment requests without x-session-id collided without tab reset or new session key! sessionsA=${keyA} sessionsB=${keyB} navs=${JSON.stringify(h.state.navigations)}`
    );
    assert.equal(await waitForTempClean(h.tmpRoot), true);
  });

  await t.test('[AC2+AC4] Anthropic multi-turn delta upload & SSE streaming cleanup', async () => {
    h.state.uploads.length = 0;
    const sid = 'tt137-ant-delta-01';
    const r1 = await fetch(`${h.baseUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'anthropic-version': '2023-06-01', 'x-session-id': sid },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        max_tokens: 256,
        messages: [
          {
            role: 'user',
            content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: FIXTURES.pngA.toString('base64') } }],
          },
        ],
      }),
    });
    const b1 = await r1.json();
    assert.equal(r1.status, 200, `Anthropic turn 1 failed: ${r1.status} ${JSON.stringify(b1)}`);
    assert.equal(h.state.uploads.length, 1);
    assert.equal(h.state.uploads[0].copies.length, 1);

    // Turn 2: streaming with historical image + new PDF
    const r2 = await fetch(`${h.baseUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'anthropic-version': '2023-06-01', 'x-session-id': sid },
      body: JSON.stringify({
        model: 'gemini-web-auto',
        max_tokens: 256,
        stream: true,
        messages: [
          {
            role: 'user',
            content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: FIXTURES.pngA.toString('base64') } }],
          },
          { role: 'assistant', content: b1.content?.[0]?.text || 'ok' },
          {
            role: 'user',
            content: [
              { type: 'text', text: 'Check PDF in turn 2' },
              { type: 'document', title: 't2.pdf', source: { type: 'base64', media_type: 'application/pdf', data: FIXTURES.pdf.toString('base64') } },
            ],
          },
        ],
      }),
    });
    assert.equal(r2.status, 200);
    const sse = await r2.text();
    assert.ok(sse.includes('EDGE_OK'));
    assert.equal(h.state.uploads.length, 2);
    assert.equal(h.state.uploads[1].sessionId, h.state.uploads[0].sessionId, 'Anthropic delta turn should reuse session tab');
    assert.equal(h.state.uploads[1].copies.length, 1, 'Anthropic delta turn must upload only the new PDF');
    assert.deepEqual(h.state.uploads[1].copies[0].bytes, FIXTURES.pdf);
    assert.equal(await waitForTempClean(h.tmpRoot), true);
  });

  await t.test('[AC3] Reject input_image/input_file/nested tool_result URLs, empty payloads & extra magic mismatches', async () => {
    h.state.trapHits = 0;
    const expect400 = async (label, urlPath, payload) => {
      const res = await fetch(`${h.baseUrl}${urlPath}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
      });
      const text = await res.text();
      assert.ok([400, 413].includes(res.status), `${label}: expected 400/413, got ${res.status}: ${text}`);
      assert.equal(listMmTempDirs(h.tmpRoot).length, 0, `${label}: zero temp residue`);
    };

    await expect400('OpenAI input_image http trap', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'input_image', image_url: `http://127.0.0.1:${h.trapPort}/a.png` }] }],
    });
    await expect400('OpenAI input_file https', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'input_file', filename: 'a.pdf', file_data: 'https://example.com/a.pdf' }] }],
    });
    await expect400('Anthropic nested tool_result url', '/v1/messages', {
      model: 'gemini-web-auto',
      max_tokens: 64,
      messages: [{
        role: 'user',
        content: [{
          type: 'tool_result',
          tool_use_id: 'toolu_url',
          content: [{ type: 'image', source: { type: 'url', url: `http://127.0.0.1:${h.trapPort}/nested.png` } }],
        }],
      }],
    });
    assert.equal(h.state.trapHits, 0, 'External URLs in input_image/input_file/tool_result must NEVER be fetched');

    await expect400('Empty base64 payload', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: 'data:image/png;base64,' } }] }],
    });
    await expect400('JPEG magic mismatch', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/jpeg', Buffer.from('not jpeg')) } }] }],
    });
    await expect400('WebP magic mismatch', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/webp', Buffer.from('RIFFxxxxNOTW')) } }] }],
    });
    await expect400('GIF magic mismatch', '/v1/chat/completions', {
      model: 'gemini-web-auto',
      messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/gif', Buffer.from('NOTGIF')) } }] }],
    });
  });

  await t.test('[AC4] Concurrent multimodal requests isolate temp dirs & clean up completely', async () => {
    h.state.uploads.length = 0;
    const reqs = [FIXTURES.pngA, FIXTURES.pngB].map((buf, idx) =>
      fetch(`${h.baseUrl}/v1/chat/completions`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'x-session-id': `tt137-concurrent-${idx}` },
        body: JSON.stringify({
          model: 'gemini-web-auto',
          messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', buf) } }] }],
        }),
      })
    );
    const resList = await Promise.all(reqs);
    for (const r of resList) {
      assert.equal(r.status, 200);
    }
    assert.equal(h.state.uploads.length, 2);
    assert.equal(await waitForTempClean(h.tmpRoot, 5000), true, 'All concurrent temp dirs must be cleaned');
  });

  await t.test('[AC5] Pi status before/after install & atomic write leaves no temp files in .pi/agent', async () => {
    const piDir = path.join(h.tmpRoot, '.pi', 'agent');
    fs.mkdirSync(piDir, { recursive: true });
    const modelsJsonPath = path.join(piDir, 'models.json');
    // Seed legacy text-only config
    fs.writeFileSync(modelsJsonPath, JSON.stringify({
      providers: {
        'gemini-bridge': {
          baseUrl: 'http://127.0.0.1:14328/v1',
          models: [{ id: 'gemini-web-auto', input: ['text'] }],
        },
      },
    }, null, 2), 'utf8');

    const beforeStatus = await (await fetch(`${h.baseUrl}/api/pi/status`)).json();
    assert.equal(beforeStatus.pi?.multimodal_image_enabled, false, 'Legacy text-only config must report multimodal_image_enabled=false');

    const installRes = await fetch(`${h.baseUrl}/api/pi/install`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({}),
    });
    assert.equal(installRes.status, 200);

    const afterStatus = await (await fetch(`${h.baseUrl}/api/pi/status`)).json();
    assert.equal(afterStatus.pi?.multimodal_image_enabled, true, 'Upgraded config must report multimodal_image_enabled=true');

    const files = fs.readdirSync(piDir);
    assert.deepEqual(files, ['models.json'], `Atomic write must not leave stray temp files in .pi/agent, found: ${JSON.stringify(files)}`);
  });
});
