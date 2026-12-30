import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { execFileSync } from 'node:child_process';
import { startMockGateway, resolveGatewayBinary, FIXTURES, toDataUrl, waitForTempClean } from './tt4_cdp_mock.mjs';

function makeSnap(overrides = {}) {
  return {
    editorPresent: true,
    editorEmpty: false,
    hasText: true,
    pendingAttachmentChips: 0,
    stopVisible: false,
    thinkingOrBusy: false,
    userQueryCount: 0,
    latestUserQueryText: '',
    modelResponseCount: 0,
    sendButtonAvailable: true,
    sendX: 510,
    sendY: 620,
    sendW: 40,
    sendH: 40,
    ...overrides,
  };
}

function okReply(text = 'OK_REPLY', extra = {}) {
  return {
    hasNew: true, count: 1, text, markdown: text, html: `<p>${text}</p>`,
    streaming: false, generating: false, waitingInput: false, pendingCard: null,
    settled: true, done: true, thinking: false, hasCopyBtn: true, stopped: true,
    quotaExceeded: false, errorText: '', ...extra,
  };
}

test('TT4-ADV1 [AC3]: Attachment-only prompt (OpenAI & Anthropic) — inspect actual inserted text & JS sendClick behavior', async () => {
  const gw = await startMockGateway();
  try {
    const insertedTexts = [];
    gw.setScenario({
      onInsertText(_st, txt) { insertedTexts.push(txt); },
      onDomSnapshot(st) {
        if (st.lastSendClickAt === 0) return makeSnap({ editorEmpty: false, hasText: true, pendingAttachmentChips: 1 });
        return makeSnap({ editorEmpty: true, hasText: false, pendingAttachmentChips: 0, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('IMG_ONLY_WITH_DEFAULT_TEXT'),
    });

    // OpenAI image-only
    const rOpenAi = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv1-oa' },
      body: JSON.stringify({
        model: 'gemini-2.5-pro',
        stream: false,
        messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } }] }],
      }),
    });
    const tOpenAi = await rOpenAi.text();
    assert.equal(rOpenAi.status, 200, `OpenAI image-only failed: ${tOpenAi}`);

    // Anthropic image-only
    const rAnth = await fetch(`${gw.gwUrl}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv1-an', 'anthropic-version': '2023-06-01' },
      body: JSON.stringify({
        model: 'claude-sonnet-4-5',
        max_tokens: 256,
        stream: false,
        messages: [{
          role: 'user',
          content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: FIXTURES.pngA.toString('base64') } }],
        }],
      }),
    });
    const tAnth = await rAnth.text();
    assert.equal(rAnth.status, 200, `Anthropic image-only failed: ${tAnth}`);
    assert.ok(insertedTexts.length >= 2, `expected gateway to insert non-empty prompt text for image-only requests, got ${JSON.stringify(insertedTexts)}`);
    assert.ok(insertedTexts.every((s) => s.trim().length > 0), `inserted texts for image-only must be non-empty: ${JSON.stringify(insertedTexts)}`);
    assert.ok(await waitForTempClean(gw.tmpRoot));
  } finally {
    await gw.close();
  }
});

test('TT4-ADV2 [AC3]: Generic error interception works on OpenAI sync, Anthropic SSE (EN & CN), and NEVER retries after partial content emitted', async (t) => {
  const gw = await startMockGateway();
  try {
    // 2a: OpenAI sync generic error -> clean retry -> 200 with clean answer
    await t.test('2a: OpenAI sync EN generic error clean retry', async () => {
      gw.setScenario({
        onReplyPoll(st) {
          if (st.sendAttemptCount <= 1) return okReply('Something went wrong');
          return okReply('SYNC_OA_CLEAN_OK');
        },
      });
      const rOa = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-session-id': 'adv2-oa-sync' },
        body: JSON.stringify({ model: 'gemini-2.5-pro', stream: false, messages: [{ role: 'user', content: 'OA sync generic err' }] }),
      });
      const jOa = await rOa.json();
      assert.equal(rOa.status, 200);
      assert.equal(jOa.choices?.[0]?.message?.content, 'SYNC_OA_CLEAN_OK');
      assert.equal(gw.events.domSendClicks.length, 2);
    });

    // 2b-en: Anthropic SSE English generic error with prefix -> 0 leak -> clean retry -> streams real answer
    await t.test('2b-en: Anthropic SSE EN generic error pre-interception + clean retry', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) return okReply('Something', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
            return okReply('Something went wrong.');
          }
          return okReply('ANTHROPIC_SSE_EN_CLEAN_OK');
        },
      });
      const rAn = await fetch(`${gw.gwUrl}/v1/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-session-id': 'adv2-an-sse-en', 'anthropic-version': '2023-06-01' },
        body: JSON.stringify({ model: 'claude-sonnet-4-5', max_tokens: 256, stream: true, messages: [{ role: 'user', content: 'Anthropic SSE EN generic err' }] }),
      });
      const rawAn = await rAn.text();
      assert.equal(rAn.status, 200);
      assert.ok(!rawAn.includes('Something'), `Anthropic SSE leaked EN generic error! raw=${rawAn}`);
      assert.ok(rawAn.includes('ANTHROPIC_SSE_EN_CLEAN_OK'), `Anthropic SSE missing retried answer! raw=${rawAn}`);
      assert.equal(gw.events.domSendClicks.length, 2);
    });

    // 2b-cn: Anthropic SSE Chinese generic error with prefix -> 0 leak -> clean retry
    await t.test('2b-cn: Anthropic SSE CN generic error pre-interception + clean retry', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) return okReply('出了点', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
            return okReply('出了点问题，请稍后重试。');
          }
          return okReply('ANTHROPIC_SSE_CN_CLEAN_OK');
        },
      });
      const rAn = await fetch(`${gw.gwUrl}/v1/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-session-id': 'adv2-an-sse-cn', 'anthropic-version': '2023-06-01' },
        body: JSON.stringify({ model: 'claude-sonnet-4-5', max_tokens: 256, stream: true, messages: [{ role: 'user', content: 'Anthropic SSE CN generic err' }] }),
      });
      const rawAn = await rAn.text();
      assert.equal(rAn.status, 200);
      assert.ok(!rawAn.includes('出了点'), `Anthropic SSE leaked CN generic error! raw=${rawAn}`);
      assert.ok(rawAn.includes('ANTHROPIC_SSE_CN_CLEAN_OK'), `Anthropic SSE missing retried answer! raw=${rawAn}`);
      assert.equal(gw.events.domSendClicks.length, 2);
    });

    // 2c: Generic error AFTER normal text was already emitted -> MUST NOT trigger clean retry!
    await t.test('2c: Generic error after partial normal SSE delta does NOT clean-retry', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (poll === 1) return okReply('Normal prefix already sent.', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
          return okReply('Something went wrong', { streaming: false, generating: false, settled: true, done: true });
        },
      });
      const rMid = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-session-id': 'adv2-mid-stream' },
        body: JSON.stringify({ model: 'gemini-2.5-pro', stream: true, messages: [{ role: 'user', content: 'Mid-stream error after delta' }] }),
      });
      const rawMid = await rMid.text();
      assert.ok(rawMid.includes('Normal prefix already sent.'), `expected initial normal delta, got ${rawMid}`);
      assert.equal(gw.events.domSendClicks.length, 1, 'must NOT clean-retry once normal SSE delta was already emitted');
    });
  } finally {
    await gw.close();
  }
});

test('TT4-ADV3 [AC2]: Multi-turn pinned session baseline (userQueryCount=1, modelResponseCount=1) prevents stale baseline false-positive confirmation', async () => {
  const gw = await startMockGateway();
  try {
    let turn = 0;
    gw.setScenario({
      onDomSendClick() {
        turn++;
        return { clicked: true, stopVisible: false, editorEmpty: false, x: 510, y: 620, w: 40, h: 40 };
      },
      onCdpMouseClick(st) { st.custom.turn2CdpClicked = true; },
      onDomSnapshot(st) {
        if (turn === 0) {
          return makeSnap({ userQueryCount: 0, latestUserQueryText: '', modelResponseCount: 0 });
        }
        if (turn === 1 && st.lastSendClickAt > 0) {
          return makeSnap({ editorEmpty: true, hasText: false, userQueryCount: 1, latestUserQueryText: 'Turn 1 prompt', modelResponseCount: 1, sendButtonAvailable: false });
        }
        if (turn === 1 && st.lastSendClickAt === 0) {
          // Turn 2 baseline: 1 existing user query, 1 existing model response!
          return makeSnap({ editorEmpty: false, hasText: true, userQueryCount: 1, latestUserQueryText: 'Turn 1 prompt', modelResponseCount: 1 });
        }
        // Turn 2 after DOM click: counts STAY at 1 (equal to baseline!) until controlled CDP click happens
        if (!st.custom.turn2CdpClicked) {
          return makeSnap({ editorEmpty: false, hasText: true, userQueryCount: 1, latestUserQueryText: 'Turn 1 prompt', modelResponseCount: 1 });
        }
        return makeSnap({ editorEmpty: true, hasText: false, userQueryCount: 2, latestUserQueryText: 'Turn 2 prompt', modelResponseCount: 1, sendButtonAvailable: false });
      },
      onModelCount: () => (turn >= 2 ? 1 : 0),
      onReplyPoll(st) {
        if (turn <= 1) return okReply('TURN_1_REPLY', { count: 1 });
        return okReply('TURN_2_REPLY', { count: 2 });
      },
    });

    const r1 = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv3-multiturn' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', stream: false, messages: [{ role: 'user', content: 'Turn 1 prompt' }] }),
    });
    assert.equal(r1.status, 200);
    assert.equal((await r1.json()).choices?.[0]?.message?.content, 'TURN_1_REPLY');

    const r2 = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv3-multiturn' },
      body: JSON.stringify({
        model: 'gemini-2.5-pro',
        stream: false,
        messages: [
          { role: 'user', content: 'Turn 1 prompt' },
          { role: 'assistant', content: 'TURN_1_REPLY' },
          { role: 'user', content: 'Turn 2 prompt' },
        ],
      }),
    });
    assert.equal(r2.status, 200);
    assert.equal((await r2.json()).choices?.[0]?.message?.content, 'TURN_2_REPLY');
    assert.equal(gw.events.cdpMouseClicks.length, 1, 'Turn 2 must NOT falsely confirm from Turn 1 baseline counts; should execute controlled CDP fallback once');
  } finally {
    await gw.close();
  }
});

test('TT4-ADV4 [AC2]: Stop appearing mid-fallback (between CDP click and Enter) immediately confirms and forbids Enter', async () => {
  const gw = await startMockGateway();
  try {
    gw.setScenario({
      onCdpMouseClick(st) { st.custom.cdpClicked = true; },
      onDomSnapshot(st) {
        if (!st.custom.cdpClicked) return makeSnap(); // ConfirmedNotSent after DOM click
        // After CDP click, Stop becomes visible even though editor still appears dirty -> must confirm without Enter!
        return makeSnap({ editorEmpty: false, hasText: true, stopVisible: true, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('STOP_AFTER_CDP_CONFIRMED'),
    });
    const r = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv4-stop-mid' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', stream: false, messages: [{ role: 'user', content: 'Stop appears after CDP click' }] }),
    });
    assert.equal(r.status, 200);
    assert.equal((await r.json()).choices?.[0]?.message?.content, 'STOP_AFTER_CDP_CONFIRMED');
    assert.equal(gw.events.domSendClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 1);
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT press Enter once Stop is visible');
  } finally {
    await gw.close();
  }
});

test('TT4-ADV5 [AC3]: Reverse same-tab reuse (Chat FIRST -> Task SECOND -> Chat THIRD) + httpHeaders without $ + Headers immutability in Chat', async () => {
  const helpOut = execFileSync(resolveGatewayBinary(), ['serve', '--help'], { encoding: 'utf8', windowsHide: true });
  const gwChat = await startMockGateway({ browserVersion: 'Chrome/135.0.0.0' });
  let chatHook = '';
  try {
    await fetch(`${gwChat.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv5-c' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', reasoning_effort: 'high', stream: false, messages: [{ role: 'user', content: 'Chat first' }] }),
    });
    chatHook = gwChat.events.capturedScripts.thinkingHookChat || gwChat.events.capturedScripts.lastThinkingHook;
  } finally {
    await gwChat.close();
  }

  const gwTask = await startMockGateway({
    browserVersion: 'Gemini/1.0.0 Electron/31.0.0 Chrome/128.0.0.0',
    extraArgs: helpOut.includes('--mode') ? ['--mode', 'task'] : [],
  });
  let taskHook = '';
  try {
    await fetch(`${gwTask.gwUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-session-id': 'adv5-t', 'x-gemini-mode': 'task' },
      body: JSON.stringify({ model: 'gemini-2.5-pro', reasoning_effort: 'high', stream: false, messages: [{ role: 'user', content: 'Task second' }] }),
    });
    taskHook = gwTask.events.capturedScripts.thinkingHookTask || gwTask.events.capturedScripts.lastThinkingHook;
  } finally {
    await gwTask.close();
  }

  const sentXhr = [];
  const sentFetch = [];
  class MockXHR {
    open(method, url) { this._method = method; this._url = url; }
    send(body) { sentXhr.push({ url: this._url, body }); }
  }
  const windowObj = {
    URL, URLSearchParams, Headers, Uint8Array, ArrayBuffer,
    atob: (s) => Buffer.from(s, 'base64').toString('binary'),
    btoa: (s) => Buffer.from(s, 'binary').toString('base64'),
    fetch: async (url, init) => { sentFetch.push({ url, init }); return { ok: true }; },
    XMLHttpRequest: MockXHR,
  };
  windowObj.window = windowObj;
  windowObj.globalThis = windowObj;
  const ctx = vm.createContext(windowObj);

  // Install CHAT first!
  vm.runInContext(chatHook, ctx);
  assert.equal(windowObj.__gbAllowThinkingWrite, false);

  const binF16 = [0x08, 0x01, 0x80, 0x01, 0x03]; // f1=1, f16=3
  const b64 = Buffer.from(binF16).toString('base64');
  // Test httpHeaders= WITHOUT leading $ and mixed case header
  const urlNoDollar = `https://gemini.google.com/v1/processSession?httpHeaders=${encodeURIComponent(`X-Goog-Ext-525001261-Bin:${b64}\r\n`)}`;
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlNoDollar);
    x.send('');
    assert.equal(sentXhr.pop().url, urlNoDollar, 'Chat first must not mutate httpHeaders URL');
    assert.equal(windowObj.__gbLastSentThinkingEnum, 3, 'Chat first must observe f16=3');
  }
  // Test Headers object in Chat mode -> must not mutate!
  {
    const arr = new Array(18).fill(null);
    arr[15] = 3;
    const raw = JSON.stringify(arr);
    const h = new Headers({ 'x-goog-ext-525001261-jspb': raw });
    await windowObj.fetch('https://gemini.google.com/test', { method: 'POST', headers: h });
    assert.equal(sentFetch.pop().init.headers.get('x-goog-ext-525001261-jspb'), raw, 'Chat mode must not mutate Headers object');
  }

  // Switch SAME tab to TASK second!
  vm.runInContext(taskHook, ctx);
  assert.equal(windowObj.__gbAllowThinkingWrite, true);
  const target = windowObj.__gbTargetThinkingEnum;
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlNoDollar);
    x.send('');
    const gotUrl = sentXhr.pop().url;
    const dec = decodeURIComponent(gotUrl.split('httpHeaders=')[1]);
    const m = dec.match(/x-goog-ext-525001261-bin:([^\r\n]+)/i);
    assert.equal(Buffer.from(m[1], 'base64')[4], target, 'Task second after Chat first must rewrite f16 in-place');
  }

  // Switch SAME tab back to CHAT third!
  vm.runInContext(chatHook, ctx);
  assert.equal(windowObj.__gbAllowThinkingWrite, false);
  {
    const x = new windowObj.XMLHttpRequest();
    x.open('POST', urlNoDollar);
    x.send('');
    assert.equal(sentXhr.pop().url, urlNoDollar, 'Chat third must return to strict read-only');
  }
});

test('TT4-ADV6 [AC3]: Chinese generic fallback error matrix (Simplified + Traditional) intercepts before SSE delta and settles short normal prefix replies cleanly', async (t) => {
  const gw = await startMockGateway();
  try {
    const cnErrors = [
      { prefix: '出错', full: '出错了，请稍后重试。' },
      { prefix: '出了点', full: '出了点问题，请稍后重试。' },
      { prefix: '出现', full: '出现错误，请稍后重试。' },
      { prefix: '发生', full: '发生了错误，请稍后再试。' },
      { prefix: '發生', full: '發生錯誤，請稍後再試。' },
    ];
    for (let idx = 0; idx < cnErrors.length; idx++) {
      const item = cnErrors[idx];
      await t.test(`intercepts ${item.full}`, async () => {
        gw.setScenario({
          onReplyPoll(st, poll) {
            if (st.sendAttemptCount <= 1) {
              if (poll === 1) return okReply(item.prefix, { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
              return okReply(item.full, { streaming: false, generating: false, settled: true, done: true });
            }
            return okReply(`CLEAN_OK_${idx}`);
          },
        });
        const resp = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'x-session-id': `adv6-cn-${idx}` },
          body: JSON.stringify({ model: 'gemini-2.5-pro', stream: true, messages: [{ role: 'user', content: `test ${item.full}` }] }),
        });
        const raw = await resp.text();
        assert.equal(resp.status, 200);
        assert.ok(!raw.includes(item.full), `leaked Chinese fallback error ${JSON.stringify(item.full)}: ${raw}`);
        assert.ok(raw.includes(`CLEAN_OK_${idx}`), `expected clean retry output for ${JSON.stringify(item.full)}: ${raw}`);
        assert.equal(gw.events.domSendClicks.length, 2, 'must clean-retry once');
      });
    }
  } finally {
    await gw.close();
  }
});

