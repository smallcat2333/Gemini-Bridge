import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { execFileSync } from 'node:child_process';
import { startMockGateway, resolveGatewayBinary, waitForTempClean } from './tt4_cdp_mock.mjs';

function makeEl(spec = {}) {
  const attrs = { ...(spec.attrs || {}) };
  const classes = new Set(spec.classes || []);
  const children = (spec.children || []).map((c) => makeEl(c));
  const el = {
    tagName: (spec.tagName || 'DIV').toUpperCase(),
    innerText: spec.innerText ?? spec.textContent ?? '',
    textContent: spec.textContent ?? spec.innerText ?? '',
    value: spec.value ?? '',
    disabled: Boolean(spec.disabled),
    offsetParent: spec.visible === false ? null : {},
    clicked: 0,
    parentElement: null,
    children,
    classList: {
      contains: (c) => classes.has(c),
    },
    getAttribute: (k) => (k in attrs ? attrs[k] : null),
    getClientRects: () => (spec.visible === false ? [] : [{ left: spec.x ?? 10, top: spec.y ?? 10, width: spec.w ?? 40, height: spec.h ?? 36 }]),
    getBoundingClientRect: () => ({
      left: spec.x ?? 10,
      top: spec.y ?? 10,
      right: (spec.x ?? 10) + (spec.w ?? 40),
      bottom: (spec.y ?? 10) + (spec.h ?? 36),
      width: spec.w ?? 40,
      height: spec.h ?? 36,
    }),
    click() {
      el.clicked++;
      if (typeof spec.onClick === 'function') spec.onClick(el);
    },
    matches(selector) {
      return matchesAny(el, selector);
    },
    closest(selector) {
      let cur = el;
      while (cur) {
        if (matchesAny(cur, selector)) return cur;
        cur = cur.parentElement;
      }
      return null;
    },
    querySelector(selector) {
      return queryAllFrom(el, selector)[0] || null;
    },
    querySelectorAll(selector) {
      return queryAllFrom(el, selector);
    },
  };
  for (const ch of children) ch.parentElement = el;
  return el;
}

function matchesSimple(el, part) {
  let s = part.trim();
  if (!s) return false;
  // Handle :has(...)
  const hasMatch = s.match(/:has\(([^)]+)\)/);
  if (hasMatch) {
    if (!queryAllFrom(el, hasMatch[1]).length) return false;
    s = s.replace(hasMatch[0], '');
  }
  // Extract attribute selectors
  const attrRe = /\[([^\]]+)\]/g;
  let m;
  while ((m = attrRe.exec(s)) !== null) {
    const raw = m[1].trim();
    const opMatch = raw.match(/^([a-zA-Z0-9_-]+)\s*(\*=|=)\s*["']([^"']+)["'](\s+i)?$/);
    if (opMatch) {
      const [, name, op, val, ci] = opMatch;
      const got = el.getAttribute(name);
      if (got === null) return false;
      const a = ci ? got.toLowerCase() : got;
      const b = ci ? val.toLowerCase() : val;
      if (op === '=' && a !== b) return false;
      if (op === '*=' && !a.includes(b)) return false;
    } else {
      if (el.getAttribute(raw) === null) return false;
    }
  }
  const rest = s.replace(attrRe, '');
  const tokens = rest.match(/(\.[a-zA-Z0-9_-]+|[a-zA-Z0-9_-]+)/g) || [];
  for (const t of tokens) {
    if (t.startsWith('.')) {
      if (!el.classList.contains(t.slice(1))) return false;
    } else {
      if (el.tagName !== t.toUpperCase()) return false;
    }
  }
  return true;
}

function matchesSelector(el, sel) {
  const parts = sel.trim().split(/\s+/);
  if (!matchesSimple(el, parts[parts.length - 1])) return false;
  let cur = el.parentElement;
  for (let i = parts.length - 2; i >= 0; i--) {
    let found = false;
    while (cur) {
      if (matchesSimple(cur, parts[i])) { found = true; cur = cur.parentElement; break; }
      cur = cur.parentElement;
    }
    if (!found) return false;
  }
  return true;
}

function matchesAny(el, selector) {
  return selector.split(',').some((s) => matchesSelector(el, s));
}

function walk(root, out) {
  for (const ch of root.children) {
    out.push(ch);
    walk(ch, out);
  }
}

function queryAllFrom(root, selector) {
  const all = [];
  walk(root, all);
  return all.filter((el) => matchesAny(el, selector));
}

function runDomScript(script, rootChildren) {
  const root = makeEl({ tagName: 'BODY', children: rootChildren });
  const document = {
    body: root,
    querySelector: (s) => queryAllFrom(root, s)[0] || null,
    querySelectorAll: (s) => queryAllFrom(root, s),
  };
  return vm.runInNewContext(script, { document, window: { document } });
}

test('TT4-C2 [AC3]: Real captured sendClick & domSnapshotProbe scripts exclude all Stop variants, guard empty editor, count attachment chips, and clean long prompt temp files', async () => {
  const gw = await startMockGateway();
  try {
    // Trigger one normal turn to capture the real injected scripts from gemini-bridge.exe
    const resp = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt4-c2-capture' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', reasoning_effort: 'high', stream: false, messages: [{ role: 'user', content: 'Capture scripts please' }] }),
    });
    assert.equal(resp.status, 200);
    const { sendClick, domSnapshotProbe } = gw.events.capturedScripts;
    assert.ok(sendClick && sendClick.length > 500, 'must capture real sendClick script');
    assert.ok(domSnapshotProbe && domSnapshotProbe.length > 500, 'must capture real domSnapshotProbe script');

    // 1. All Stop button variants must block sendClick & report stopVisible: true
    const stopVariants = [
      { name: 'class stop-button', spec: { tagName: 'BUTTON', classes: ['stop-button'] } },
      { name: 'class send-button stop', spec: { tagName: 'BUTTON', classes: ['send-button', 'stop'] } },
      { name: 'aria-label Stop response', spec: { tagName: 'BUTTON', classes: ['send-button'], attrs: { 'aria-label': 'Stop response' } } },
      { name: 'aria-label 停止回答', spec: { tagName: 'BUTTON', classes: ['send-button'], attrs: { 'aria-label': '停止回答' } } },
      { name: 'mattooltip 停止', spec: { tagName: 'BUTTON', attrs: { mattooltip: '停止生成' } } },
      { name: 'mat-icon fonticon=stop', spec: { tagName: 'BUTTON', classes: ['send-button'], children: [{ tagName: 'MAT-ICON', attrs: { fonticon: 'stop' } }] } },
      { name: 'Chinese text 中止', spec: { tagName: 'BUTTON', innerText: '中止' } },
    ];
    for (const sv of stopVariants) {
      const stopBtn = { ...sv.spec };
      const tree = [
        { tagName: 'DIV', classes: ['ql-editor'], attrs: { contenteditable: 'true' }, innerText: 'Hello world' },
        stopBtn,
      ];
      const snap = runDomScript(domSnapshotProbe, tree);
      assert.equal(snap.stopVisible, true, `${sv.name}: snapshot must detect stopVisible=true`);
      assert.equal(snap.sendButtonAvailable, false, `${sv.name}: snapshot must not report sendButtonAvailable`);
      const clickRes = runDomScript(sendClick, tree);
      assert.equal(clickRes.clicked, false, `${sv.name}: sendClick must refuse to click Stop`);
      assert.equal(clickRes.stopVisible, true, `${sv.name}: sendClick must report stopVisible=true`);
    }

    // 2. Hidden Stop + visible Send -> clicks Send cleanly
    let sendClicked = 0;
    const okTree = [
      { tagName: 'DIV', classes: ['ql-editor'], attrs: { contenteditable: 'true' }, innerText: 'Ready to send' },
      { tagName: 'BUTTON', classes: ['stop-button'], visible: false },
      { tagName: 'BUTTON', classes: ['send-button'], attrs: { 'aria-label': 'Send message' }, onClick: () => { sendClicked++; } },
    ];
    const snapOk = runDomScript(domSnapshotProbe, okTree);
    assert.equal(snapOk.stopVisible, false);
    assert.equal(snapOk.sendButtonAvailable, true);
    assert.equal(snapOk.editorEmpty, false);
    const clickOk = runDomScript(sendClick, okTree);
    assert.equal(clickOk.clicked, true);
    assert.equal(sendClicked, 1);

    // 3. Empty or whitespace-only editor (no attachments) -> refused by sendClick with editorEmpty: true
    for (const emptyTxt of ['', '   \n\t  ']) {
      let emptyClicks = 0;
      const emptyTree = [
        { tagName: 'DIV', classes: ['ql-editor'], attrs: { contenteditable: 'true' }, innerText: emptyTxt },
        { tagName: 'BUTTON', classes: ['send-button'], attrs: { 'aria-label': 'Send' }, onClick: () => { emptyClicks++; } },
      ];
      const resEmpty = runDomScript(sendClick, emptyTree);
      assert.equal(resEmpty.clicked, false, 'empty editor must not be clicked');
      assert.equal(resEmpty.editorEmpty, true, 'empty editor must set editorEmpty=true');
      assert.equal(emptyClicks, 0);
    }

    // 4. Attachment chip detection
    const attTree = [
      { tagName: 'DIV', classes: ['ql-editor'], attrs: { contenteditable: 'true' }, innerText: 'See file' },
      { tagName: 'UPLOADER-FILE-PREVIEW', visible: true },
      { tagName: 'BUTTON', attrs: { 'aria-label': '移除附件' }, visible: true },
      { tagName: 'UPLOADER-FILE-PREVIEW', visible: false },
    ];
    const snapAtt = runDomScript(domSnapshotProbe, attTree);
    assert.equal(snapAtt.pendingAttachmentChips, 2, 'must count only visible attachment chips');

    // 5. Long prompt (>12KB) TempPromptFileGuard RAII cleanup on error
    gw.setScenario({
      onDomSnapshot: () => ({
        editorPresent: true, editorEmpty: true, hasText: false, pendingAttachmentChips: 0,
        stopVisible: false, thinkingOrBusy: false, userQueryCount: 0, latestUserQueryText: '',
        modelResponseCount: 0, sendButtonAvailable: false, sendX: 0, sendY: 0, sendW: 0, sendH: 0,
      }),
      onDomSendClick: () => ({ clicked: false, stopVisible: false, editorEmpty: true }),
    });
    const longPrompt = 'A'.repeat(16000);
    await fetch(`${gw.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt4-c2-long' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', stream: false, messages: [{ role: 'user', content: longPrompt }] }),
    });
    assert.ok(await waitForTempClean(gw.tmpRoot), 'TempPromptFileGuard must clean temp prompt files on error');
  } finally {
    await gw.close();
  }
});

test('TT4-C3 [AC3]: Chat read-only vs Task in-place thinking hook, NO f16 tail-append, same-tab cross-reuse window.__gbAllowThinkingWrite, and native menu reopen', async () => {
  const helpOut = execFileSync(resolveGatewayBinary(), ['serve', '--help'], { encoding: 'utf8', windowsHide: true });
  // Capture Chat hook from Chrome host (Chat mode)
  const gwChat = await startMockGateway({ browserVersion: 'Chrome/135.0.0.0' });
  let chatHookScript = '';
  let nativeMenuScript = '';
  try {
    const r = await fetch(`${gwChat.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt4-c3-chat' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', reasoning_effort: 'high', stream: false, messages: [{ role: 'user', content: 'Chat hook capture' }] }),
    });
    assert.equal(r.status, 200);
    chatHookScript = gwChat.events.capturedScripts.thinkingHookChat || gwChat.events.capturedScripts.lastThinkingHook;
    nativeMenuScript = gwChat.events.capturedScripts.selectModelAndThinking;
    assert.ok(chatHookScript, 'must capture Chat mode thinking hook');
    assert.ok(chatHookScript.includes('window.__gbAllowThinkingWrite = false'), 'Chat mode must set window.__gbAllowThinkingWrite = false');
    assert.ok(nativeMenuScript, 'must capture native selectModelAndThinking script');
  } finally {
    await gwChat.close();
  }

  // Capture Task hook from Gemini Desktop host with task mode enabled
  const taskExtraArgs = helpOut.includes('--mode') ? ['--mode', 'task'] : [];
  const gwTask = await startMockGateway({
    browserVersion: 'Gemini/1.0.0 Electron/31.0.0 Chrome/128.0.0.0',
    extraArgs: taskExtraArgs,
  });
  let taskHookScript = '';
  try {
    const r = await fetch(`${gwTask.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'tt4-c3-task', 'x-gemini-mode': 'task' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', reasoning_effort: 'high', stream: false, messages: [{ role: 'user', content: 'Task hook capture' }] }),
    });
    assert.equal(r.status, 200);
    taskHookScript = gwTask.events.capturedScripts.thinkingHookTask || gwTask.events.capturedScripts.lastThinkingHook;
    assert.ok(taskHookScript, 'must capture Task mode thinking hook');
    assert.ok(taskHookScript.includes('window.__gbAllowThinkingWrite = true'), `Task mode must set window.__gbAllowThinkingWrite = true! captured=${taskHookScript.slice(0, 220)}`);
  } finally {
    await gwTask.close();
  }

  // Execute REAL captured Chat & Task hooks in the SAME window VM across all 3 real wire channels:
  // 1) XHR.open $httpHeaders x-goog-ext-525001261-bin (protobuf f16) — in-place in Task, NO tail-append, read-only in Chat
  // 2) XHR.send processSession req0___data__ (protobuf path [1,8,5,1,81], len > 200) — in-place in Task, read-only in Chat
  // 3) fetch headers x-goog-ext-525001261-jspb (arr[15]) — in-place in Task, read-only in Chat
  // 4) Same-tab cross-reuse Task -> Chat -> Task via window.__gbAllowThinkingWrite (no stale closure!)
  const encodeVarint = (n) => {
    const out = [];
    let v = n >>> 0;
    while (v >= 0x80) { out.push((v & 0x7f) | 0x80); v >>>= 7; }
    out.push(v);
    return out;
  };
  const encodeFieldVarint = (fn, val) => [...encodeVarint((fn << 3) | 0), ...encodeVarint(val)];
  const encodeFieldBytes = (fn, inner) => [...encodeVarint((fn << 3) | 2), ...encodeVarint(inner.length), ...inner];
  const toB64 = (arr) => Buffer.from(arr).toString('base64');
  const fromB64 = (s) => Array.from(Buffer.from(s, 'base64'));

  // Build nested protobuf at path [1, 8, 5, 1, 81] with total bytes > 200
  const buildProcSessionPayload = (f81Val) => {
    const pad = encodeFieldBytes(99, new Array(210).fill(0x61));
    const inner1 = [...encodeFieldVarint(81, f81Val), ...pad];
    const inner5 = encodeFieldBytes(1, inner1);
    const inner8 = encodeFieldBytes(5, inner5);
    const innerTop1 = encodeFieldBytes(8, inner8);
    return encodeFieldBytes(1, innerTop1);
  };

  const sentXhr = [];
  const sentFetch = [];
  class MockXHR {
    open(method, url) { this._method = method; this._url = url; }
    send(body) { sentXhr.push({ method: this._method, url: this._url, body }); }
  }
  const windowObj = {
    URL,
    URLSearchParams,
    Headers,
    Uint8Array,
    ArrayBuffer,
    TextEncoder,
    TextDecoder,
    atob: (s) => Buffer.from(s, 'base64').toString('binary'),
    btoa: (s) => Buffer.from(s, 'binary').toString('base64'),
    fetch: async (url, init) => {
      sentFetch.push({ url, init });
      return { ok: true, status: 200 };
    },
    XMLHttpRequest: MockXHR,
  };
  windowObj.window = windowObj;
  windowObj.globalThis = windowObj;
  const ctx = vm.createContext(windowObj);

  // Step 1: Install in TASK mode
  vm.runInContext(taskHookScript, ctx);
  assert.equal(windowObj.__gbAllowThinkingWrite, true);
  const targetLvl = windowObj.__gbTargetThinkingEnum;
  assert.ok(targetLvl > 0, `expected positive target thinking enum, got ${targetLvl}`);
  const origVal = targetLvl === 1 ? 3 : 1;

  // 1a. XHR.open with existing f16 -> rewrites in-place without changing byte length
  const binWithF16 = [...encodeFieldVarint(1, 7), ...encodeFieldVarint(16, origVal), ...encodeFieldVarint(2, 9)];
  const hdrWithF16 = `x-goog-ext-525001261-bin:${toB64(binWithF16)}\r\n`;
  const urlWithF16 = `https://gemini.google.com/v1/processSession?$httpHeaders=${encodeURIComponent(hdrWithF16)}`;
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlWithF16);
    x.send('');
    const got = sentXhr.pop();
    const m = decodeURIComponent(got.url.split('$httpHeaders=')[1]).match(/x-goog-ext-525001261-bin:([^\r\n]+)/);
    assert.ok(m, 'header must remain present');
    const outBytes = fromB64(m[1]);
    assert.equal(outBytes.length, binWithF16.length, 'Task f16 rewrite must be strictly in-place');
    assert.equal(outBytes[4], targetLvl, `Task f16 should rewrite ${origVal} -> ${targetLvl}`);
  }

  // 1b. XHR.open WITHOUT f16 -> MUST NOT tail-append f16!
  const binNoF16 = [...encodeFieldVarint(1, 7), ...encodeFieldVarint(2, 9)];
  const hdrNoF16 = `x-goog-ext-525001261-bin:${toB64(binNoF16)}\r\n`;
  const urlNoF16 = `https://gemini.google.com/v1/processSession?$httpHeaders=${encodeURIComponent(hdrNoF16)}`;
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlNoF16);
    x.send('');
    const got = sentXhr.pop();
    const m = decodeURIComponent(got.url.split('$httpHeaders=')[1]).match(/x-goog-ext-525001261-bin:([^\r\n]+)/);
    assert.deepEqual(fromB64(m[1]), binNoF16, 'Task mode must NOT append f16 when absent');
  }

  // 1c. XHR.send processSession req0___data__ path [1,8,5,1,81] -> rewrites f81 in-place
  const procBytes = buildProcSessionPayload(origVal);
  const procBody = `req0___data__=${encodeURIComponent(toB64(procBytes))}`;
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', 'https://gemini.google.com/v1/processSession');
    x.send(procBody);
    const got = sentXhr.pop();
    const outB64 = decodeURIComponent(got.body.split('req0___data__=')[1]);
    const outBytes = fromB64(outB64);
    assert.equal(outBytes.length, procBytes.length, 'Task f81 rewrite must be in-place');
    assert.notDeepEqual(outBytes, procBytes, 'Task f81 must actually be rewritten');
    assert.equal(windowObj.__gbLastSentThinkingEnum, targetLvl);
  }

  // 1d. fetch x-goog-ext-525001261-jspb arr[15] -> rewrites in-place in Task mode
  const arrOrig = new Array(18).fill(null);
  arrOrig[15] = origVal;
  {
    const h = new Headers({ 'x-goog-ext-525001261-jspb': JSON.stringify(arrOrig) });
    await windowObj.fetch('https://gemini.google.com/_/BardChatUi/data/StreamGenerate', { method: 'POST', headers: h });
    const got = sentFetch.pop();
    const parsed = JSON.parse(got.init.headers.get('x-goog-ext-525001261-jspb'));
    assert.equal(parsed[15], targetLvl, 'Task mode must rewrite jspb arr[15]');
  }

  // Step 2: Same-tab cross-reuse -> switch SAME window to CHAT mode (strictly read-only!)
  vm.runInContext(chatHookScript, ctx);
  assert.equal(windowObj.__gbAllowThinkingWrite, false, 'same-tab reuse into Chat mode must immediately flip __gbAllowThinkingWrite=false');

  // 2a. XHR.open in Chat mode -> URL bit-for-bit UNCHANGED, STILL observes origVal!
  {
    windowObj.__gbLastSentThinkingEnum = 0;
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlWithF16);
    x.send('');
    const got = sentXhr.pop();
    assert.equal(got.url, urlWithF16, 'Chat mode after Task reuse must NOT mutate XHR URL (no stale closure!)');
    assert.equal(windowObj.__gbLastSentThinkingEnum, origVal, 'Chat mode must still observe real wire f16 enum');
  }

  // 2b. XHR.send processSession in Chat mode -> body bit-for-bit UNCHANGED, STILL observes origVal!
  {
    windowObj.__gbLastSentThinkingEnum = 0;
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', 'https://gemini.google.com/v1/processSession');
    x.send(procBody);
    const got = sentXhr.pop();
    assert.equal(got.body, procBody, 'Chat mode must NOT mutate processSession req0___data__ body');
    assert.equal(windowObj.__gbLastSentThinkingEnum, origVal, 'Chat mode must still observe real wire f81 enum');
  }

  // 2c. fetch x-goog-ext-525001261-jspb in Chat mode -> header bit-for-bit UNCHANGED, STILL observes origVal!
  {
    windowObj.__gbLastSentThinkingEnum = 0;
    const rawJspb = JSON.stringify(arrOrig);
    const h = { 'x-goog-ext-525001261-jspb': rawJspb };
    await windowObj.fetch('https://gemini.google.com/_/BardChatUi/data/StreamGenerate', { method: 'POST', headers: h });
    const got = sentFetch.pop();
    assert.equal(got.init.headers['x-goog-ext-525001261-jspb'], rawJspb, 'Chat mode must NOT mutate fetch jspb header');
    assert.equal(windowObj.__gbLastSentThinkingEnum, origVal, 'Chat mode must still observe real wire arr[15] enum');
  }

  // Step 3: Same-tab cross-reuse back to TASK mode -> rewrite resumes!
  vm.runInContext(taskHookScript, ctx);
  assert.equal(windowObj.__gbAllowThinkingWrite, true);
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlWithF16);
    x.send('');
    const got = sentXhr.pop();
    const m = decodeURIComponent(got.url.split('$httpHeaders=')[1]).match(/x-goog-ext-525001261-bin:([^\r\n]+)/);
    assert.equal(fromB64(m[1])[4], targetLvl, 'Task mode after Chat reuse must resume in-place rewrite');
  }

  // Step 4: Test real captured selectModelAndThinking native menu re-open when menu collapses!
  let menuOpen = false;
  let pickerClicks = 0;
  let highClicked = 0;
  let reopenSimulated = false;
  const makeMenuDom = () => {
    const picker = makeEl({
      tagName: 'BUTTON',
      attrs: { 'data-test-id': 'bard-mode-menu-button' },
      innerText: 'Pro',
      onClick: () => {
        pickerClicks++;
        if (pickerClicks === 1 && !reopenSimulated) {
          // Simulate menu opening then immediately collapsing before thinking lookup (forces reopen!)
          reopenSimulated = true;
          menuOpen = false;
        } else {
          menuOpen = true;
        }
      },
    });
    const highItem = makeEl({
      tagName: 'BUTTON',
      attrs: { role: 'menuitemradio' },
      innerText: '高',
      onClick: () => { highClicked++; menuOpen = false; },
    });
    highItem.cloneNode = () => makeEl({ tagName: 'BUTTON', innerText: '高' });
    const overlay = makeEl({ tagName: 'DIV', classes: ['cdk-overlay-container'], children: [highItem] });
    highItem.parentElement = overlay;
    const root = makeEl({ tagName: 'BODY', children: [picker, overlay] });
    return {
      document: {
        body: root,
        dispatchEvent: () => {},
        querySelector: (s) => {
          const all = menuOpen ? [picker, overlay, highItem] : [picker];
          return all.find((el) => el.matches(s)) || null;
        },
        querySelectorAll: (s) => {
          const all = menuOpen ? [picker, overlay, highItem] : [picker];
          return all.filter((el) => el.matches(s));
        },
      },
      KeyboardEvent: class KeyboardEvent { constructor(t, o) { this.type = t; Object.assign(this, o); } },
    };
  };
  const menuCtx = makeMenuDom();
  const okMenu = await vm.runInNewContext(nativeMenuScript, {
    ...menuCtx,
    setTimeout,
    Promise,
  });
  assert.equal(okMenu, true);
  assert.ok(pickerClicks >= 2, `selectModelAndThinking should reopen collapsed native mode menu (got ${pickerClicks} clicks)`);
  assert.equal(highClicked, 1, 'selectModelAndThinking should click 高/High thinking item via native menu');
});
