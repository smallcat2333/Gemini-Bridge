import test from 'node:test';
import assert from 'node:assert/strict';
import { startMockGateway, FIXTURES, toDataUrl, waitForTempClean } from './tt4_cdp_mock.mjs';

function makeTwoAccountsJson() {
  return {
    version: 2,
    accounts: [
      { id: 'u0', label: 'Account0', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'u0@test.com', enabled: true, priority: 0 },
      { id: 'u1', label: 'Account1', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'u1@test.com', enabled: true, priority: 1 },
    ],
    active_account_id: 'u0',
    auto_relay: true,
    strategy: 'relay',
    model_routes: {},
    runtime_states: {},
  };
}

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
    hasNew: true,
    count: 1,
    text,
    markdown: text,
    html: `<p>${text}</p>`,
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
    ...extra,
  };
}

async function postOpenAi(gwUrl, sessionId, messages, extra = {}) {
  const resp = await fetch(`${gwUrl}/v1/chat/completions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-session-id': sessionId },
    body: JSON.stringify({ model: 'gemini-2.5-pro', stream: false, messages, ...extra }),
  });
  const text = await resp.text();
  let json = null;
  try { json = JSON.parse(text); } catch {}
  return { status: resp.status, text, json };
}

async function postOpenAiSse(gwUrl, sessionId, messages, extra = {}) {
  const resp = await fetch(`${gwUrl}/v1/chat/completions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-session-id': sessionId },
    body: JSON.stringify({ model: 'gemini-2.5-pro', stream: true, messages, ...extra }),
  });
  const raw = await resp.text();
  const chunks = [];
  let content = '';
  for (const line of raw.split(/\r?\n/)) {
    if (!line.startsWith('data: ')) continue;
    const payload = line.slice(6).trim();
    if (!payload || payload === '[DONE]') continue;
    try {
      const obj = JSON.parse(payload);
      chunks.push(obj);
      const d = obj.choices?.[0]?.delta?.content;
      if (typeof d === 'string') content += d;
    } catch {}
  }
  return { status: resp.status, raw, chunks, content };
}

test('TT4-B1 [AC2/AC3]: 850ms delayed editor clear within 1250ms Rust window does NOT blind-resend', async () => {
  const gw = await startMockGateway();
  try {
    gw.setScenario({
      onDomSnapshot(st, elapsed) {
        if (st.lastSendClickAt === 0) return makeSnap();
        // Simulate background tab JS timer throttling: editor stays dirty for 800ms, clears at 850ms
        if (elapsed < 850) return makeSnap();
        return makeSnap({ editorEmpty: true, hasText: false, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('DELAYED_CLEAR_OK'),
    });
    const res = await postOpenAi(gw.gwUrl, 'tt4-b1', [{ role: 'user', content: 'Background tab prompt' }]);
    assert.equal(res.status, 200, res.text);
    assert.equal(res.json?.choices?.[0]?.message?.content, 'DELAYED_CLEAR_OK');
    assert.equal(gw.events.domSendClicks.length, 1, 'must click DOM send button exactly once');
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT fire CDP mouse fallback');
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT press Enter');
  } finally {
    await gw.close();
  }
});

test('TT4-B2 [AC2]: MaybeSent triple DOM verification Dimension 1 (userQueryCount growth / text match) confirms without resend', async () => {
  const gw = await startMockGateway();
  try {
    // B2a: userQueryCount increases after 1250ms window while editor still appears dirty
    gw.setScenario({
      onDomSnapshot(st, elapsed) {
        if (st.lastSendClickAt === 0) return makeSnap({ userQueryCount: 0, latestUserQueryText: '' });
        if (elapsed < 1300) return makeSnap({ userQueryCount: 0, latestUserQueryText: '' });
        return makeSnap({
          editorEmpty: false,
          hasText: true,
          userQueryCount: 1,
          latestUserQueryText: 'Dim1 count growth prompt',
          stopVisible: false,
          thinkingOrBusy: false,
          modelResponseCount: 0,
        });
      },
      onReplyPoll: () => okReply('DIM1_COUNT_OK'),
    });
    const r1 = await postOpenAi(gw.gwUrl, 'tt4-b2a', [{ role: 'user', content: 'Dim1 count growth prompt' }]);
    assert.equal(r1.status, 200, r1.text);
    assert.equal(r1.json?.choices?.[0]?.message?.content, 'DIM1_COUNT_OK');
    assert.equal(gw.events.domSendClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 0);
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0);

    // B2b: userQueryCount unchanged (e.g. capped DOM list) but latestUserQueryText changes to match current prompt
    gw.setScenario({
      onDomSnapshot(st, elapsed) {
        if (st.lastSendClickAt === 0) return makeSnap({ userQueryCount: 3, latestUserQueryText: 'older prompt' });
        if (elapsed < 1300) return makeSnap({ userQueryCount: 3, latestUserQueryText: 'older prompt' });
        return makeSnap({
          editorEmpty: false,
          hasText: true,
          userQueryCount: 3,
          latestUserQueryText: 'Dim1 unique marker ZYX987',
          stopVisible: false,
          thinkingOrBusy: false,
          modelResponseCount: 0,
        });
      },
      onReplyPoll: () => okReply('DIM1_TEXT_OK'),
    });
    const r2 = await postOpenAi(gw.gwUrl, 'tt4-b2b', [{ role: 'user', content: 'Dim1 unique marker ZYX987' }]);
    assert.equal(r2.status, 200, r2.text);
    assert.equal(r2.json?.choices?.[0]?.message?.content, 'DIM1_TEXT_OK');
    assert.equal(gw.events.domSendClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 0);
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0);
  } finally {
    await gw.close();
  }
});

test('TT4-B3 [AC2]: MaybeSent triple DOM verification Dimension 2 (Stop / thinkingOrBusy / modelResponseCount) confirms without resend', async () => {
  const gw = await startMockGateway();
  try {
    const variants = [
      { id: 'stop', patch: { stopVisible: true, sendButtonAvailable: false }, reply: 'DIM2_STOP_OK' },
      { id: 'thinking', patch: { thinkingOrBusy: true }, reply: 'DIM2_THINKING_OK' },
      { id: 'modelCount', patch: { modelResponseCount: 1 }, reply: 'DIM2_MODELCOUNT_OK' },
    ];
    for (const v of variants) {
      gw.setScenario({
        onDomSnapshot(st, elapsed) {
          if (st.lastSendClickAt === 0) return makeSnap();
          if (elapsed < 1300) return makeSnap();
          return makeSnap({ editorEmpty: false, hasText: true, ...v.patch });
        },
        onReplyPoll: () => okReply(v.reply),
      });
      const res = await postOpenAi(gw.gwUrl, `tt4-b3-${v.id}`, [{ role: 'user', content: `Prompt ${v.id}` }]);
      assert.equal(res.status, 200, `${v.id}: ${res.text}`);
      assert.equal(res.json?.choices?.[0]?.message?.content, v.reply);
      assert.equal(gw.events.domSendClicks.length, 1, `${v.id}: no repeat DOM click`);
      assert.equal(gw.events.cdpMouseClicks.length, 0, `${v.id}: no CDP click`);
      assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, `${v.id}: no Enter`);
    }
  } finally {
    await gw.close();
  }
});

test('TT4-B4 [AC2/AC3]: Multimodal attachment chip guard prevents false-confirm when chip still pending, and confirms when cleared', async () => {
  const gw = await startMockGateway();
  try {
    // B4a: editorEmpty=true BUT pendingAttachmentChips=1 until 1350ms, then drops to 0 -> must wait then confirm with 0 resend
    gw.setScenario({
      onDomSnapshot(st, elapsed) {
        if (st.lastSendClickAt === 0) return makeSnap({ pendingAttachmentChips: 1 });
        if (elapsed < 1350) return makeSnap({ editorEmpty: true, hasText: false, pendingAttachmentChips: 1 });
        return makeSnap({ editorEmpty: true, hasText: false, pendingAttachmentChips: 0, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('MM_CHIP_CLEARED_OK'),
    });
    const res1 = await postOpenAi(gw.gwUrl, 'tt4-b4a', [{
      role: 'user',
      content: [
        { type: 'text', text: 'Describe this image' },
        { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } },
      ],
    }]);
    assert.equal(res1.status, 200, res1.text);
    assert.equal(res1.json?.choices?.[0]?.message?.content, 'MM_CHIP_CLEARED_OK');
    assert.equal(gw.events.uploads.length, 1);
    assert.equal(gw.events.domSendClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 0);
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0);
    assert.ok(await waitForTempClean(gw.tmpRoot), 'multimodal temp dirs must be cleaned up');

    // B4b: editorEmpty=true AND pendingAttachmentChips stays 1 forever (ambiguous state) -> must abort as MaybeSent, ZERO resend!
    gw.setScenario({
      onDomSnapshot(st) {
        if (st.lastSendClickAt === 0) return makeSnap({ pendingAttachmentChips: 1 });
        return makeSnap({ editorEmpty: true, hasText: false, pendingAttachmentChips: 1 });
      },
      onReplyPoll: () => okReply('SHOULD_NOT_REACH'),
    });
    const res2 = await postOpenAi(gw.gwUrl, 'tt4-b4b', [{
      role: 'user',
      content: [
        { type: 'text', text: 'Stuck chip prompt' },
        { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } },
      ],
    }]);
    assert.notEqual(res2.status, 200, `stuck chip with empty editor must NOT silently succeed: ${res2.text}`);
    assert.equal(gw.events.domSendClicks.length, 1, 'must NOT blindly resend when editor emptied but chip stuck');
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT fire CDP fallback on ambiguous stuck chip');
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT press Enter on ambiguous stuck chip');
    assert.ok(await waitForTempClean(gw.tmpRoot), 'temp dirs must still be cleaned after MaybeSent abort');
  } finally {
    await gw.close();
  }
});

test('TT4-B5 [AC2]: MaybeSent + StillAmbiguous (missing editor or CDP probe error) aborts with ZERO resend and ZERO account relay', async () => {
  const gw = await startMockGateway({ accountsJson: makeTwoAccountsJson() });
  try {
    const accResp = await fetch(`${gw.gwUrl}/api/accounts`);
    const accJson = await accResp.json();
    assert.equal(accJson.accounts.length, 2, '2 accounts must be loaded');
    assert.equal(accJson.auto_relay, true, 'auto_relay must be enabled');

    // B5a: Missing editor during confirmation & triple DOM probe
    gw.setScenario({
      onDomSnapshot(st) {
        if (st.lastSendClickAt === 0) return makeSnap();
        return makeSnap({ editorPresent: false, editorEmpty: false, hasText: false, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('SHOULD_NOT_HAPPEN'),
    });
    const r1 = await postOpenAi(gw.gwUrl, 'tt4-b5a', [{ role: 'user', content: 'Ambiguous missing editor' }]);
    assert.notEqual(r1.status, 200, `expected error, got 200: ${r1.text}`);
    assert.equal(gw.events.domSendClicks.length, 1, 'must NOT resend');
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT CDP click');
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT press Enter');
    assert.equal(gw.events.domSendClicks.filter((e) => e.accountIndex === 1).length, 0, 'must NOT relay to account u/1');
    assert.equal(gw.events.navigations.filter((e) => e.url.includes('/u/1/')).length, 0, 'must NOT navigate to account u/1');

    // B5b: CDP evaluation error during post-dispatch confirmation / triple DOM probe
    gw.setScenario({
      onDomSnapshot(st) {
        if (st.lastSendClickAt === 0) return makeSnap();
        return { cdpError: 'Execution context was destroyed' };
      },
      onReplyPoll: () => okReply('SHOULD_NOT_HAPPEN'),
    });
    const r2 = await postOpenAi(gw.gwUrl, 'tt4-b5b', [{ role: 'user', content: 'Ambiguous CDP error after dispatch' }]);
    assert.notEqual(r2.status, 200, `expected error, got 200: ${r2.text}`);
    assert.equal(gw.events.domSendClicks.length, 1, 'must NOT resend on CDP probe failure');
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT CDP click on CDP probe failure');
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT press Enter on CDP probe failure');
    assert.equal(gw.events.navigations.filter((e) => e.url.includes('/u/1/')).length, 0, 'must NOT relay to u/1 on CDP probe failure');
  } finally {
    await gw.close();
  }
});

test('TT4-B6 [AC2]: MaybeSent -> ConfirmedNotSent controlled CDP mouse fallback, Enter fallback, and Stop guard', async () => {
  const gw = await startMockGateway();
  try {
    // B6a: DOM click leaves editor unchanged (ConfirmedNotSent) -> controlled CDP mouse click succeeds -> NO Enter
    gw.setScenario({
      onCdpMouseClick(st) { st.custom.cdpClicked = true; },
      onDomSnapshot(st) {
        if (!st.custom.cdpClicked) return makeSnap();
        return makeSnap({ editorEmpty: true, hasText: false, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('CONTROLLED_CDP_OK'),
    });
    const r1 = await postOpenAi(gw.gwUrl, 'tt4-b6a', [{ role: 'user', content: 'Need CDP fallback' }]);
    assert.equal(r1.status, 200, r1.text);
    assert.equal(r1.json?.choices?.[0]?.message?.content, 'CONTROLLED_CDP_OK');
    assert.equal(gw.events.domSendClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 1, 'should execute single controlled CDP click');
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'no Enter needed after CDP succeeds');

    // B6b: Both DOM click and CDP click leave editor unchanged (ConfirmedNotSent twice) -> controlled Enter fallback succeeds
    gw.setScenario({
      onCdpKey(st, params) { if (params.key === 'Enter') st.custom.enterPressed = true; },
      onDomSnapshot(st) {
        if (!st.custom.enterPressed) return makeSnap();
        return makeSnap({ editorEmpty: true, hasText: false, sendButtonAvailable: false });
      },
      onReplyPoll: () => okReply('CONTROLLED_ENTER_OK'),
    });
    const r2 = await postOpenAi(gw.gwUrl, 'tt4-b6b', [{ role: 'user', content: 'Need Enter fallback' }]);
    assert.equal(r2.status, 200, r2.text);
    assert.equal(r2.json?.choices?.[0]?.message?.content, 'CONTROLLED_ENTER_OK');
    assert.equal(gw.events.domSendClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 1);
    assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 1, 'should execute single controlled Enter fallback');
  } finally {
    await gw.close();
  }
});

test('TT4-B7 [AC2/AC3]: SendState x Error account relay matrix + pre-send guards + attachment-only prompt edge case', async (t) => {
  // B7a: Pre-send LoginRequired on u/0 -> relays to u/1 and succeeds
  await t.test('B7a: Pre-send LoginRequired relays u/0 -> u/1', async () => {
    const gw = await startMockGateway({ accountsJson: makeTwoAccountsJson() });
    try {
      gw.setScenario({
        onReadyCheck(st) {
          if (st.accountIndex === 0) return { ready: false, captcha: false, loginRequired: true, reason: 'signed out u0' };
          return { ready: true, captcha: false, loginRequired: false, reason: '' };
        },
        onReplyPoll: (st) => okReply(`RELAY_LOGIN_U${st.accountIndex}`),
      });
      const r1 = await postOpenAi(gw.gwUrl, 'tt4-b7a', [{ role: 'user', content: 'Pre-send login relay' }]);
      assert.equal(r1.status, 200, r1.text);
      assert.equal(r1.json?.choices?.[0]?.message?.content, 'RELAY_LOGIN_U1');
    } finally {
      await gw.close();
    }
  });

  // B7b: ConfirmedSent + !emitted_any + server QuotaExhausted on u/0 -> preserves Feat_261225_4 auto-relay to u/1
  await t.test('B7b: ConfirmedSent + !emitted_any + QuotaExhausted relays u/0 -> u/1', async () => {
    const gw = await startMockGateway({ accountsJson: makeTwoAccountsJson() });
    try {
      gw.setScenario({
        onReplyPoll(st) {
          if (st.accountIndex === 0) {
            return okReply('', {
              hasNew: false, count: 0, text: '', markdown: '', html: '',
              settled: false, done: false, generating: false,
              alertText: "You've reached your limit for Pro until tomorrow.",
            });
          }
          return okReply(`RELAY_QUOTA_U${st.accountIndex}`);
        },
      });
      const r2 = await postOpenAi(gw.gwUrl, 'tt4-b7b', [{ role: 'user', content: 'ConfirmedSent quota relay' }]);
      assert.equal(r2.status, 200, r2.text);
      assert.equal(r2.json?.choices?.[0]?.message?.content, 'RELAY_QUOTA_U1');
    } finally {
      await gw.close();
    }
  });

  // B7c: ConfirmedSent + emitted_any=true (SSE already streamed delta) + QuotaExhausted -> MUST NOT relay to u/1
  await t.test('B7c: ConfirmedSent + emitted_any + QuotaExhausted does NOT relay to u/1', async () => {
    const gw = await startMockGateway({ accountsJson: makeTwoAccountsJson() });
    try {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.accountIndex === 0 && poll === 1) {
            return okReply('PARTIAL_CHUNK_1', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
          }
          if (st.accountIndex === 0) {
            return okReply('PARTIAL_CHUNK_1', {
              streaming: false, generating: false, settled: true, done: true,
              alertText: "You've reached your limit for Pro until tomorrow.",
            });
          }
          return okReply('SHOULD_NOT_RELAY_U1');
        },
      });
      const r3 = await postOpenAiSse(gw.gwUrl, 'tt4-b7c', [{ role: 'user', content: 'Mid-stream quota no relay' }]);
      assert.ok(r3.content.includes('PARTIAL_CHUNK_1'), `expected partial delta, got: ${r3.raw}`);
      assert.ok(!r3.content.includes('SHOULD_NOT_RELAY_U1'), `must NOT relay after emitting delta! raw=${r3.raw}`);
      assert.equal(gw.events.domSendClicks.filter((e) => e.accountIndex === 1).length, 0, 'u/1 must not receive send click after delta emitted');
    } finally {
      await gw.close();
    }
  });

  // B7d: Pre-send empty editor refusal & pre-send visible Stop refusal
  await t.test('B7d: Pre-send empty editor and visible Stop are refused without CDP/Enter', async () => {
    const gw = await startMockGateway();
    try {
      gw.setScenario({
        onDomSnapshot: () => makeSnap({ editorEmpty: true, hasText: false }),
        onDomSendClick: () => ({ clicked: false, stopVisible: false, editorEmpty: true }),
        onReplyPoll: () => okReply('SHOULD_NOT_SEND'),
      });
      const r4 = await postOpenAi(gw.gwUrl, 'tt4-b7d-empty', [{ role: 'user', content: 'Pre-send empty test' }]);
      assert.notEqual(r4.status, 200, 'pre-send empty editor must be refused');
      assert.equal(gw.events.cdpMouseClicks.length, 0);
      assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0);

      gw.setScenario({
        onDomSnapshot: () => makeSnap({ stopVisible: true, sendButtonAvailable: false }),
        onDomSendClick: () => ({ clicked: false, stopVisible: true, editorEmpty: false }),
        onReplyPoll: () => okReply('SHOULD_NOT_SEND'),
      });
      const r5 = await postOpenAi(gw.gwUrl, 'tt4-b7d-stop', [{ role: 'user', content: 'Pre-send stop visible test' }]);
      assert.notEqual(r5.status, 200, 'pre-send visible Stop must refuse send');
      assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT CDP click when Stop is visible');
      assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT press Enter when Stop is visible');
    } finally {
      await gw.close();
    }
  });

  // B7e: Adversarial — CDP error thrown DURING sendClick RPC itself (ambiguous whether click landed!)
  await t.test('B7e: sendClick CDP transport error enters MaybeSent with ZERO resend and ZERO account relay', async () => {
    const gw = await startMockGateway({ accountsJson: makeTwoAccountsJson() });
    try {
      gw.setScenario({
        onDomSnapshot(st) {
          if (st.sendAttemptCount === 0) return makeSnap();
          return { cdpError: 'Target closed or transport dropped during send' };
        },
        onDomSendClick: () => ({ cdpError: 'Runtime.evaluate timed out right after click' }),
        onReplyPoll: () => okReply('SHOULD_NOT_RELAY'),
      });
      const r6 = await postOpenAi(gw.gwUrl, 'tt4-b7e-rpcerr', [{ role: 'user', content: 'SendClick RPC timeout' }]);
      assert.notEqual(r6.status, 200, 'RPC error during sendClick must fail safely');
      assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT blindly CDP click after ambiguous sendClick RPC error');
      assert.equal(gw.events.cdpKeyEvents.filter((k) => k.key === 'Enter').length, 0, 'must NOT blindly press Enter after ambiguous sendClick RPC error');
      assert.equal(gw.events.domSendClicks.filter((e) => e.accountIndex === 1).length, 0, 'must NOT auto-relay to u/1 after ambiguous sendClick RPC error');
    } finally {
      await gw.close();
    }
  });

  // B7f: Attachment-only multimodal prompt (image without text) — gateway injects fallback text & sends with chip verification
  await t.test('B7f: Attachment-only multimodal prompt (image without text) sends cleanly and cleans temp', async () => {
    const gw = await startMockGateway();
    try {
      let inserted = '';
      gw.setScenario({
        onInsertText(_st, txt) { inserted = txt; },
        onDomSnapshot(st) {
          if (st.lastSendClickAt === 0) {
            const hasTxt = inserted.trim().length > 0;
            return makeSnap({ editorEmpty: !hasTxt, hasText: hasTxt, pendingAttachmentChips: 1 });
          }
          return makeSnap({ editorEmpty: true, hasText: false, pendingAttachmentChips: 0, sendButtonAvailable: false });
        },
        onDomSendClick: () => ({ clicked: true, stopVisible: false, editorEmpty: false, x: 510, y: 620, w: 40, h: 40 }),
        onReplyPoll: () => okReply('IMAGE_ONLY_OK'),
      });
      const r7 = await postOpenAi(gw.gwUrl, 'tt4-b7f-imgonly', [{
        role: 'user',
        content: [{ type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } }],
      }]);
      assert.equal(r7.status, 200, `attachment-only prompt failed: ${r7.text}`);
      assert.equal(r7.json?.choices?.[0]?.message?.content, 'IMAGE_ONLY_OK');
      assert.ok(inserted.trim().length > 0, 'gateway should populate fallback prompt text for image-only turn');
      assert.ok(await waitForTempClean(gw.tmpRoot));
    } finally {
      await gw.close();
    }
  });
});
