import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';

export function resolveGatewayBinary() {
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

export const FIXTURES = {
  pngA: Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
    'base64'
  ),
};

export const toDataUrl = (mime, buf) => `data:${mime};base64,${buf.toString('base64')}`;

function makeWsAccept(key) {
  return crypto
    .createHash('sha1')
    .update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11')
    .digest('base64');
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

export async function getFreePort() {
  const srv = http.createServer();
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  const port = srv.address().port;
  await new Promise((r) => srv.close(r));
  return port;
}

export function listMmTempDirs(tmpRoot) {
  if (!fs.existsSync(tmpRoot)) return [];
  return fs.readdirSync(tmpRoot).filter((n) => n.startsWith('gemini-bridge-mm-') || n.startsWith('gemini-bridge-prompt-'));
}

export async function waitForTempClean(tmpRoot, timeoutMs = 4000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (listMmTempDirs(tmpRoot).length === 0) return true;
    await new Promise((r) => setTimeout(r, 80));
  }
  return listMmTempDirs(tmpRoot).length === 0;
}

export async function startMockGateway(options = {}) {
  const bin = resolveGatewayBinary();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt4-'));
  const browserVersion = options.browserVersion || 'Chrome/135.0.0.0';
  const extraArgs = options.extraArgs || [];
  let cdpPort = 0;
  let tabSeq = 1;
  const tabs = [];

  if (options.accountsJson) {
    for (const dir of [
      path.join(tmpRoot, 'gemini-bridge'),
      path.join(tmpRoot, '.gemini-bridge'),
    ]) {
      fs.mkdirSync(dir, { recursive: true });
      fs.writeFileSync(path.join(dir, 'accounts.json'), JSON.stringify(options.accountsJson, null, 2));
    }
  }

  let scenario = null;
  const events = {
    createdTabs: [],
    navigations: [],
    uploads: [],
    domSendClicks: [],
    cdpMouseClicks: [],
    cdpKeyEvents: [],
    tempChatDomClicks: [],
    tempChatStatusChecks: [],
    newChatResets: [],
    thinkingHookCalls: [],
    wireThinkingPolls: [],
    capturedScripts: {},
    domSnapshots: [],
    replyPolls: [],
  };

  function resetEvents() {
    for (const k of Object.keys(events)) {
      if (Array.isArray(events[k])) events[k].length = 0;
      else events[k] = {};
    }
  }

  const sessState = new Map();
  function getSess(sid, tabUrl) {
    if (!sessState.has(sid)) {
      const m = String(tabUrl || '').match(/\/u\/(\d+)\//);
      sessState.set(sid, {
        sid,
        url: tabUrl || 'https://gemini.google.com/u/0/app',
        accountIndex: m ? Number(m[1]) : 0,
        attemptIndex: 0,
        sendAttemptCount: 0,
        lastSendClickAt: 0,
        tempChatClickedAt: 0,
        tempChatActive: true,
        replyPollCount: 0,
        snapshotCount: 0,
        uploadedFiles: 0,
        editorFilled: false,
        custom: {},
      });
    }
    return sessState.get(sid);
  }
  const targetUrlById = new Map();
  const sessToTarget = new Map();

  const cdpServer = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    if (req.url === '/json/version') {
      res.end(JSON.stringify({
        Browser: browserVersion,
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
      const sid = msg.sessionId || 'default';
      const targetId = sessToTarget.get(sid);
      const st = getSess(sid, targetId ? targetUrlById.get(targetId) : undefined);
      const now = Date.now();
      const expr = String(msg.params?.expression || '');

      const sendOk = (result) => {
        const reply = { id: msg.id, result };
        if (msg.sessionId) reply.sessionId = msg.sessionId;
        try { sendWsText(socket, JSON.stringify(reply)); } catch {}
      };
      const sendErr = (message) => {
        const reply = { id: msg.id, error: { code: -32000, message } };
        if (msg.sessionId) reply.sessionId = msg.sessionId;
        try { sendWsText(socket, JSON.stringify(reply)); } catch {}
      };

      if (msg.method === 'Target.createTarget') {
        const id = `tab-${++tabSeq}`;
        const url = msg.params?.url || 'https://gemini.google.com/u/0/app';
        targetUrlById.set(id, url);
        tabs.push({
          id,
          type: 'page',
          title: 'Google Gemini',
          url,
          webSocketDebuggerUrl: `ws://127.0.0.1:${cdpPort}/devtools/page/${id}`,
        });
        events.createdTabs.push({ t: now, id, url });
        return sendOk({ targetId: id });
      }
      if (msg.method === 'Target.attachToTarget') {
        const tid = msg.params?.targetId || 'tab-1';
        const newSid = `sess-${tid}`;
        sessToTarget.set(newSid, tid);
        getSess(newSid, targetUrlById.get(tid));
        return sendOk({ sessionId: newSid });
      }
      if (msg.method === 'Target.closeTarget') {
        const idx = tabs.findIndex((t) => t.id === msg.params?.targetId);
        if (idx >= 0) tabs.splice(idx, 1);
        return sendOk({ success: true });
      }
      if (msg.method === 'Page.navigate') {
        const url = msg.params?.url || '';
        st.url = url;
        const m = url.match(/\/u\/(\d+)\//);
        if (m) st.accountIndex = Number(m[1]);
        st.attemptIndex++;
        st.replyPollCount = 0;
        st.snapshotCount = 0;
        st.lastSendClickAt = 0;
        st.tempChatClickedAt = 0;
        events.navigations.push({ t: now, sid, url });
        if (scenario?.onNavigate) scenario.onNavigate(st, url);
        return sendOk({ frameId: 'frame-1' });
      }
      if (msg.method === 'DOM.getDocument') return sendOk({ root: { nodeId: 1 } });
      if (msg.method === 'DOM.querySelector') return sendOk({ nodeId: 42 });
      if (msg.method === 'DOM.setFileInputFiles') {
        const files = msg.params?.files || [];
        st.uploadedFiles = files.length;
        events.uploads.push({ t: now, sid, accountIndex: st.accountIndex, count: files.length, names: files.map((f) => path.basename(f)) });
        if (scenario?.onUpload) {
          const r = scenario.onUpload(st, files);
          if (r?.error) return sendErr(r.error);
        }
        return sendOk({});
      }
      if (msg.method === 'Input.dispatchMouseEvent') {
        if (msg.params?.type === 'mousePressed') {
          events.cdpMouseClicks.push({ t: now, sid, accountIndex: st.accountIndex, x: msg.params.x, y: msg.params.y });
          if (scenario?.onCdpMouseClick) scenario.onCdpMouseClick(st, msg.params, now);
        }
        return sendOk({});
      }
      if (msg.method === 'Input.dispatchKeyEvent') {
        if (msg.params?.type === 'keyDown' || msg.params?.type === 'rawKeyDown') {
          events.cdpKeyEvents.push({ t: now, sid, accountIndex: st.accountIndex, key: msg.params.key, code: msg.params.code });
          if (scenario?.onCdpKey) scenario.onCdpKey(st, msg.params, now);
        }
        return sendOk({});
      }
      if (msg.method === 'Input.insertText') {
        st.editorFilled = true;
        st.lastSendClickAt = 0;
        if (scenario?.onInsertText) scenario.onInsertText(st, msg.params?.text || '');
        return sendOk({});
      }

      if (msg.method === 'Runtime.evaluate') {
        // 1. Login / ready check
        if (expr.includes('loginRequired') && expr.includes('captcha')) {
          const val = scenario?.onReadyCheck
            ? scenario.onReadyCheck(st, now)
            : { ready: true, captcha: false, loginRequired: false, reason: '' };
          return sendOk({ result: { type: 'object', value: val } });
        }
        if (expr.trim() === 'document.readyState') {
          return sendOk({ result: { type: 'string', value: 'complete' } });
        }
        // 2. Thinking protocol hook install
        if (expr.includes('__gbThinkingHookInstalled')) {
          const allowWrite = expr.includes('window.__gbAllowThinkingWrite = true');
          const modeKey = allowWrite ? 'thinkingHookTask' : 'thinkingHookChat';
          events.capturedScripts[modeKey] = expr;
          events.capturedScripts.lastThinkingHook = expr;
          events.thinkingHookCalls.push({ t: now, sid, allowWrite });
          return sendOk({ result: { type: 'number', value: 0 } });
        }
        // 3. Wire thinking enum poll
        if (expr.includes('__gbLastSentThinkingEnum') && expr.length < 300) {
          const val = scenario?.onWireThinkingPoll ? scenario.onWireThinkingPoll(st, now) : 0;
          events.wireThinkingPolls.push({ t: now, sid, val });
          return sendOk({ result: { type: 'number', value: val } });
        }
        // 4. Native model/thinking menu selector
        if (expr.includes('const thinking =') && expr.includes('bard-mode-menu-button')) {
          events.capturedScripts.selectModelAndThinking = expr;
          return sendOk({ result: { type: 'boolean', value: true } });
        }
        // 5. Task mode toggle check/click
        if (expr.includes('任务模式') || expr.includes('Task mode') || expr.includes('task-mode')) {
          events.capturedScripts.taskMode = expr;
          const val = scenario?.onTaskModeEval ? scenario.onTaskModeEval(st, expr) : { active: true, switched: true, ok: true };
          return sendOk({ result: { type: typeof val === 'boolean' ? 'boolean' : 'object', value: val } });
        }
        // 6. Temp chat status check (returns boolean)
        if (expr.includes('temp-chat-button') && expr.includes('won\'t appear in recent')) {
          events.capturedScripts.tempChatStatus = expr;
          const active = scenario?.onTempChatStatus ? scenario.onTempChatStatus(st, now) : true;
          events.tempChatStatusChecks.push({ t: now, sid, active });
          return sendOk({ result: { type: 'boolean', value: Boolean(active) } });
        }
        // 7. Temp chat DOM click (returns {clicked, x, y, w, h})
        if (expr.includes('temp-chat-button') && expr.includes('clickTarget')) {
          events.capturedScripts.tempChatClick = expr;
          st.tempChatClickedAt = now;
          const val = scenario?.onTempChatClick
            ? scenario.onTempChatClick(st, now)
            : { clicked: true, x: 100, y: 120, w: 40, h: 32 };
          events.tempChatDomClicks.push({ t: now, sid, val });
          return sendOk({ result: { type: 'object', value: val } });
        }
        // 8. Side nav menu expand
        if (expr.includes('side-nav-menu-button')) {
          return sendOk({ result: { type: 'boolean', value: false } });
        }
        // 9. Model picker label read
        if (expr.includes('bard-mode-menu-button') && expr.length < 1500) {
          return sendOk({ result: { type: 'string', value: 'Pro' } });
        }
        // 10. Simple model-response count
        if (expr.includes('model-response') && expr.includes('nodes.length') && expr.length < 250) {
          const val = scenario?.onModelCount ? scenario.onModelCount(st, now) : 0;
          return sendOk({ result: { type: 'number', value: val } });
        }
        // 11. Focus composer input
        if (expr.includes('.cdk-overlay-backdrop') && expr.includes('ql-editor') && expr.length < 1200) {
          st.lastSendClickAt = 0;
          st.replyPollCount = 0;
          return sendOk({ result: { type: 'boolean', value: true } });
        }
        // 12. Attachment readiness check
        if (expr.includes('previewSel') && expr.includes('loadingSel')) {
          return sendOk({
            result: {
              type: 'object',
              value: { ready: true, count: st.uploadedFiles, loading: false, error: '' },
            },
          });
        }
        // 13. Triple DOM / Send Snapshot probe
        if (expr.includes('pendingAttachmentChips') && expr.includes('sendButtonAvailable')) {
          events.capturedScripts.domSnapshotProbe = expr;
          st.snapshotCount++;
          const elapsed = st.lastSendClickAt ? now - st.lastSendClickAt : 0;
          if (scenario?.onDomSnapshot) {
            const res = scenario.onDomSnapshot(st, elapsed, now);
            if (res?.cdpError) {
              events.domSnapshots.push({ t: now, sid, elapsed, cdpError: res.cdpError });
              return sendErr(res.cdpError);
            }
            events.domSnapshots.push({ t: now, sid, elapsed, val: res });
            return sendOk({ result: { type: 'object', value: res } });
          }
          const cleared = st.lastSendClickAt > 0;
          const snap = {
            editorPresent: true,
            editorEmpty: cleared,
            hasText: !cleared,
            pendingAttachmentChips: cleared ? 0 : st.uploadedFiles,
            stopVisible: false,
            thinkingOrBusy: false,
            userQueryCount: cleared ? st.sendAttemptCount : Math.max(0, st.sendAttemptCount - 1),
            latestUserQueryText: cleared ? 'prompt' : '',
            modelResponseCount: 0,
            sendButtonAvailable: !cleared,
            sendX: 500, sendY: 600, sendW: 40, sendH: 40,
          };
          events.domSnapshots.push({ t: now, sid, elapsed, val: snap });
          return sendOk({ result: { type: 'object', value: snap } });
        }
        // 14. Send DOM click script
        if (expr.includes('findSendButton') && expr.includes('target.click()')) {
          events.capturedScripts.sendClick = expr;
          const val = scenario?.onDomSendClick
            ? scenario.onDomSendClick(st, now)
            : { clicked: true, stopVisible: false, editorEmpty: false, x: 500, y: 600, w: 40, h: 40 };
          if (val?.cdpError) {
            st.sendAttemptCount++;
            st.lastSendClickAt = now;
            events.domSendClicks.push({ t: now, sid, accountIndex: st.accountIndex, cdpError: val.cdpError });
            return sendErr(val.cdpError);
          }
          if (val?.clicked) {
            st.sendAttemptCount++;
            st.lastSendClickAt = now;
          }
          events.domSendClicks.push({ t: now, sid, accountIndex: st.accountIndex, val });
          return sendOk({ result: { type: 'object', value: val } });
        }
        // 15. Reply stream poll
        if (expr.includes('pendingCard') || expr.includes('waitingInput') || (expr.includes('quotaExceeded') && expr.includes('hasCopyBtn'))) {
          events.capturedScripts.replyPoll = expr;
          st.replyPollCount++;
          const val = scenario?.onReplyPoll
            ? scenario.onReplyPoll(st, st.replyPollCount, now)
            : {
                hasNew: true, count: 1, text: 'DEFAULT_OK', markdown: 'DEFAULT_OK', html: '<p>DEFAULT_OK</p>',
                streaming: false, generating: false, waitingInput: false, pendingCard: null,
                settled: true, done: true, thinking: false, hasCopyBtn: true, stopped: true,
                quotaExceeded: false, errorText: '',
              };
          if (val?.cdpError) return sendErr(val.cdpError);
          events.replyPolls.push({ t: now, sid, accountIndex: st.accountIndex, poll: st.replyPollCount, text: val.text, settled: val.settled, quotaExceeded: val.quotaExceeded });
          return sendOk({ result: { type: 'object', value: val } });
        }
        // 16. Fallback evaluate (e.g. set editor text via JS or new chat button)
        if (expr.includes('new-chat-button') || expr.includes('New chat') || expr.includes('发起新对话')) {
          st.attemptIndex++;
          st.replyPollCount = 0;
          st.snapshotCount = 0;
          st.lastSendClickAt = 0;
          events.newChatResets.push({ t: now, sid, accountIndex: st.accountIndex });
          if (scenario?.onNewChatReset) scenario.onNewChatReset(st, now);
          return sendOk({ result: { type: 'boolean', value: true } });
        }
        return sendOk({ result: { type: 'boolean', value: true } });
      }

      sendOk({});
    };

    socket.on('error', () => {});
    socket.on('data', createWsParser(onMsg));
  });

  cdpPort = await getFreePort();
  await new Promise((r) => cdpServer.listen(cdpPort, '127.0.0.1', r));
  const gwPort = await getFreePort();

  const stderrLines = [];
  const child = spawn(
    bin,
    ['serve', '--port', String(gwPort), '--cdp-port', String(cdpPort), '--permission-mode', 'bypass', ...extraArgs],
    {
      env: { ...process.env, TEMP: tmpRoot, TMP: tmpRoot, USERPROFILE: tmpRoot, HOME: tmpRoot, APPDATA: tmpRoot, LOCALAPPDATA: tmpRoot },
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
    }
  );
  child.stderr.on('data', (d) => stderrLines.push(d.toString('utf8')));
  child.stdout.on('data', (d) => stderrLines.push(d.toString('utf8')));

  const gwUrl = `http://127.0.0.1:${gwPort}`;
  let ready = false;
  const deadline = Date.now() + 15000;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(`${gwUrl}/api/status`);
      if (r.ok) { ready = true; break; }
    } catch {}
    await new Promise((r) => setTimeout(r, 120));
  }
  if (!ready) {
    child.kill();
    cdpServer.close();
    throw new Error(`gateway did not become ready. logs:\n${stderrLines.join('')}`);
  }

  return {
    gwUrl,
    tmpRoot,
    events,
    stderrLines,
    setScenario(sc) {
      scenario = sc;
      resetEvents();
      sessState.clear();
    },
    async close() {
      child.kill();
      await new Promise((r) => setTimeout(r, 200));
      cdpServer.close();
      try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
    },
  };
}
