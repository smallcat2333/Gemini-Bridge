import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

const WORKTREE_ROOT = process.cwd();
const EVIDENCE_DIR = path.resolve(WORKTREE_ROOT, 'docs', 'feat', 'evidence');
fs.mkdirSync(EVIDENCE_DIR, { recursive: true });

function resolveGatewayBinary() {
  const candidates = [
    process.env.GB_BIN,
    path.resolve(WORKTREE_ROOT, 'target', 'debug', 'gemini-bridge.exe'),
    path.resolve(WORKTREE_ROOT, '..', '..', 'target', 'debug', 'gemini-bridge.exe'),
    path.resolve(WORKTREE_ROOT, 'target-tt131', 'debug', 'gemini-bridge.exe'),
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error('gemini-bridge.exe not found');
}

function resolveBrowserBinary() {
  for (const p of [
    'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Google/Chrome/Application/chrome.exe',
  ]) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error('No Chromium/Edge browser found for headless E2E');
}

const PNG_BYTES = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAADklEQVQI12Ng+M9ADwACAwEAAb/4gAAAAABJRU5ErkJggg==',
  'base64'
);
const PDF_BYTES = Buffer.from('%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n', 'utf8');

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

async function startMockCdpAndGateway() {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-e2e-'));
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
    const parse = createWsParser((raw) => {
      const msg = JSON.parse(raw);
      const sid = msg.sessionId || 'default';
      if (!sessState.has(sid)) sessState.set(sid, { sendCount: 0, uploadedCount: 0 });
      const st = sessState.get(sid);
      const expr = String(msg.params?.expression || '');
      let result = {};
      if (msg.method === 'Target.createTarget') {
        const id = `tab-${++tabSeq}`;
        tabs.push({ id, type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app', webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/page/${id}` });
        result = { targetId: id };
      } else if (msg.method === 'Target.attachToTarget') {
        result = { sessionId: `sess-${msg.params?.targetId || '1'}` };
      } else if (msg.method === 'DOM.getDocument') {
        result = { root: { nodeId: 1 } };
      } else if (msg.method === 'DOM.querySelector') {
        result = { nodeId: 42 };
      } else if (msg.method === 'DOM.setFileInputFiles') {
        const files = msg.params?.files || [];
        st.uploadedCount = files.length;
        uploads.push({ files: files.map((f) => path.basename(f)), count: files.length });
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
        } else if (expr.includes('bard-mode-menu-button')) {
          result = { result: { type: 'string', value: 'Fast' } };
        } else if (expr.includes('__gbThinkingHookInstalled')) {
          result = { result: { type: 'number', value: 0 } };
        } else if (expr.includes('temp-chat-button')) {
          result = { result: { type: 'boolean', value: false } };
        } else if (expr.includes('settleMs') || expr.includes('model-response') || expr.includes('markdown')) {
          const txt = `E2E_MULTIMODAL_REPLY #${st.sendCount} (files=${st.uploadedCount})`;
          result = {
            result: {
              type: 'object',
              value: {
                hasNew: true, count: st.sendCount, text: txt, markdown: txt, html: `<p>${txt}</p>`,
                streaming: false, generating: false, waitingInput: false, pendingCard: null,
                settled: true, done: true, thinking: false, hasCopyBtn: true, stopped: true,
                quotaExceeded: false, errorText: '',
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
  const gwPort = await getFreePort();

  const child = spawn(
    resolveGatewayBinary(),
    ['serve', '--port', String(gwPort), '--cdp-port', String(cdpPort), '--permission-mode', 'bypass'],
    {
      env: { ...process.env, USERPROFILE: tmpRoot, HOME: tmpRoot, TEMP: tmpRoot, TMP: tmpRoot },
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    }
  );
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${gwPort}/api/status`);
      if (r.ok) break;
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  return {
    gwUrl: `http://127.0.0.1:${gwPort}`,
    tmpRoot,
    uploads,
    async close() {
      child.kill();
      await new Promise((r) => setTimeout(r, 150));
      cdpServer.close();
      try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
    },
  };
}

async function launchHeadlessBrowser() {
  const debugPort = await getFreePort();
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-edge-e2e-'));
  const proc = spawn(
    resolveBrowserBinary(),
    [
      '--headless=new',
      '--disable-gpu',
      '--no-first-run',
      '--no-default-browser-check',
      '--window-size=1280,860',
      `--remote-debugging-port=${debugPort}`,
      `--user-data-dir=${profileDir}`,
      'about:blank',
    ],
    { windowsHide: true, stdio: 'ignore' }
  );

  let wsUrl = '';
  for (let i = 0; i < 50; i++) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${debugPort}/json/list`)).json();
      const page = list.find((t) => t.type === 'page' && t.webSocketDebuggerUrl);
      if (page) { wsUrl = page.webSocketDebuggerUrl; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  if (!wsUrl) {
    proc.kill();
    throw new Error('Failed to connect to headless Edge CDP');
  }

  const ws = new WebSocket(wsUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });

  let seq = 1;
  const pending = new Map();
  ws.addEventListener('message', (ev) => {
    const data = JSON.parse(String(ev.data));
    if (data.id && pending.has(data.id)) {
      const { resolve, reject } = pending.get(data.id);
      pending.delete(data.id);
      if (data.error) reject(new Error(data.error.message || JSON.stringify(data.error)));
      else resolve(data.result);
    }
  });

  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = seq++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });

  await send('Page.enable');
  await send('DOM.enable');
  await send('Runtime.enable');
  await send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 860, deviceScaleFactor: 1, mobile: false });

  const evalJs = async (expression) => {
    const r = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.text || JSON.stringify(r.exceptionDetails));
    return r.result?.value;
  };

  const waitFor = async (expression, timeoutMs = 10000) => {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const val = await evalJs(expression);
      if (val) return val;
      await new Promise((r) => setTimeout(r, 120));
    }
    throw new Error(`waitFor timeout: ${expression}`);
  };

  const screenshot = async (filename) => {
    const { data } = await send('Page.captureScreenshot', { format: 'png' });
    const out = path.join(EVIDENCE_DIR, filename);
    fs.writeFileSync(out, Buffer.from(data, 'base64'));
    return out;
  };

  return {
    send,
    evalJs,
    waitFor,
    screenshot,
    async close() {
      try { ws.close(); } catch {}
      proc.kill();
      await new Promise((r) => setTimeout(r, 200));
      try { fs.rmSync(profileDir, { recursive: true, force: true }); } catch {}
    },
  };
}

test('Feat_261225_3 §4.1.2 Real-browser Playground E2E & screenshots (AC6 + OpenAI/Anthropic)', async (t) => {
  const gw = await startMockCdpAndGateway();
  const browser = await launchHeadlessBrowser();
  const fixturePng = path.join(gw.tmpRoot, 'sample.png');
  const fixturePdf = path.join(gw.tmpRoot, 'spec.pdf');
  fs.writeFileSync(fixturePng, PNG_BYTES);
  fs.writeFileSync(fixturePdf, PDF_BYTES);

  t.after(async () => {
    await browser.close();
    await gw.close();
  });

  await t.test('[E2E-1] Built-in console.html: file picker, paste, invalid drop notice, OpenAI & Anthropic send', async () => {
    await browser.send('Page.navigate', { url: `${gw.gwUrl}/` });
    await browser.waitFor(`document.readyState === 'complete' && !!document.getElementById('pgFileInput')`);

    // Switch to Playground tab
    await browser.evalJs(`switchTab('playground', document.querySelector("button[onclick*=playground]"))`);
    await browser.waitFor(`document.getElementById('tab-playground').classList.contains('active')`);

    // Attach PNG + PDF via real DOM.setFileInputFiles on #pgFileInput
    const { root } = await browser.send('DOM.getDocument', { depth: -1 });
    const { nodeId } = await browser.send('DOM.querySelector', { nodeId: root.nodeId, selector: '#pgFileInput' });
    assert.ok(nodeId > 0, '#pgFileInput must exist in real DOM');
    await browser.send('DOM.setFileInputFiles', { nodeId, files: [fixturePng, fixturePdf] });

    await browser.waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);
    const previewState = await browser.evalJs(`({
      barVisible: getComputedStyle(document.getElementById('pgAttachmentBar')).display !== 'none',
      chips: document.querySelectorAll('[data-testid="pg-att-chip"]').length,
      hasImgThumb: !!document.querySelector('#pgAttachmentBar img'),
      barText: document.getElementById('pgAttachmentBar').innerText,
    })`);
    assert.equal(previewState.barVisible, true);
    assert.equal(previewState.chips, 2);
    assert.equal(previewState.hasImgThumb, true);
    assert.ok(previewState.barText.includes('sample.png') && previewState.barText.includes('spec.pdf'));
    await browser.screenshot('Feat_261225_3_playground_attachments.png');

    // Remove 1 chip via UI button
    await browser.evalJs(`document.querySelector('[data-testid="pg-att-remove"]').click()`);
    await browser.waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 1`);

    // Paste an image via ClipboardEvent on #pgInput + test unsupported .exe rejection notice
    await browser.evalJs(`(async () => {
      const b64 = ${JSON.stringify(PNG_BYTES.toString('base64'))};
      const bin = atob(b64);
      const bytes = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
      const dt = new DataTransfer();
      dt.items.add(new File([bytes], 'pasted.png', { type: 'image/png' }));
      const ev = new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true });
      document.getElementById('pgInput').dispatchEvent(ev);
    })()`);
    await browser.waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);

    // Unsupported .exe via drop should show non-blocking notice without altering 2 valid chips
    await browser.evalJs(`(() => {
      const dt = new DataTransfer();
      dt.items.add(new File(['MZ'], 'malware.exe', { type: 'application/x-msdownload' }));
      const ev = new DragEvent('drop', { dataTransfer: dt, bubbles: true, cancelable: true });
      document.getElementById('pgDropZone').dispatchEvent(ev);
    })()`);
    const noticeText = await browser.waitFor(`document.getElementById('pgAttachNotice').textContent.trim()`);
    assert.ok(noticeText.length > 0, 'Unsupported drop must display non-blocking Chinese notice');
    assert.equal(await browser.evalJs(`document.querySelectorAll('[data-testid="pg-att-chip"]').length`), 2);

    // Send OpenAI mixed text + attachments to REAL gateway
    await browser.evalJs(`(() => {
      document.getElementById('pgProto').value = 'openai';
      document.getElementById('pgInput').value = '请帮我分析这两份附件';
      document.getElementById('pgSendBtn').click();
    })()`);
    await browser.waitFor(`document.getElementById('chatBox').innerText.includes('E2E_MULTIMODAL_REPLY #1')`, 15000);
    assert.equal(gw.uploads.length, 1);
    assert.equal(gw.uploads[0].count, 2);
    assert.equal(await browser.evalJs(`document.querySelectorAll('[data-testid="pg-att-chip"]').length`), 0, 'Pending attachments must clear after send');
    await browser.screenshot('Feat_261225_3_playground_openai_sent.png');

    // Switch to Anthropic and send PURE attachment (no text)
    await browser.evalJs(`(() => {
      document.getElementById('pgProto').value = 'anthropic';
      document.getElementById('pgInput').value = '';
    })()`);
    await browser.send('DOM.setFileInputFiles', { nodeId, files: [fixturePng] });
    await browser.waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 1`);
    await browser.evalJs(`document.getElementById('pgSendBtn').click()`);
    await browser.waitFor(`document.getElementById('chatBox').innerText.includes('E2E_MULTIMODAL_REPLY #2')`, 15000);
    assert.equal(gw.uploads.length, 2);
    assert.equal(gw.uploads[1].count, 1);
    await browser.screenshot('Feat_261225_3_playground_anthropic_pure.png');
  });

  await t.test('[E2E-2] Desktop harness/ui/index.html renders Playground attachment bar & clear action cleanly', async () => {
    const rawHtml = fs.readFileSync(path.resolve(WORKTREE_ROOT, 'harness', 'ui', 'index.html'), 'utf8');
    const tauriStub = `<script>window.__TAURI__={core:{invoke:async()=>({})},event:{listen:async()=>()=>{}}};</script>`;
    const html = rawHtml.replace('<head>', `<head>${tauriStub}`);
    const srv = http.createServer((req, res) => {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(html);
    });
    await new Promise((r) => srv.listen(0, '127.0.0.1', r));
    const port = srv.address().port;
    try {
      await browser.send('Page.navigate', { url: `http://127.0.0.1:${port}/` });
      await browser.waitFor(`document.readyState === 'complete' && !!document.getElementById('pgFileInput')`);
      await browser.evalJs(`switchTab('playground', document.querySelector("button[onclick*=playground]"))`);
      await browser.waitFor(`document.getElementById('tab-playground').classList.contains('active')`);

      const { root } = await browser.send('DOM.getDocument', { depth: -1 });
      const { nodeId } = await browser.send('DOM.querySelector', { nodeId: root.nodeId, selector: '#pgFileInput' });
      await browser.send('DOM.setFileInputFiles', { nodeId, files: [fixturePng, fixturePdf] });
      await browser.waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 2`);
      await browser.screenshot('Feat_261225_3_harness_playground.png');

      // Test Clear button
      await browser.evalJs(`document.getElementById('pgClearAttBtn').click()`);
      await browser.waitFor(`document.querySelectorAll('[data-testid="pg-att-chip"]').length === 0`);
    } finally {
      srv.close();
    }
  });
});
