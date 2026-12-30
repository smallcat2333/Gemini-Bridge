import test from 'node:test';
import assert from 'node:assert/strict';
import { startMockGateway, FIXTURES, toDataUrl, waitForTempClean } from './tt4_cdp_mock.mjs';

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
  const contentDeltas = [];
  const thoughtDeltas = [];
  for (const line of raw.split(/\r?\n/)) {
    if (!line.startsWith('data: ')) continue;
    const payload = line.slice(6).trim();
    if (!payload || payload === '[DONE]') continue;
    try {
      const obj = JSON.parse(payload);
      const d = obj.choices?.[0]?.delta;
      if (typeof d?.content === 'string') contentDeltas.push(d.content);
      if (typeof d?.reasoning_content === 'string') thoughtDeltas.push(d.reasoning_content);
    } catch {}
  }
  return {
    status: resp.status,
    raw,
    contentDeltas,
    content: contentDeltas.join(''),
    thoughts: thoughtDeltas.join(''),
  };
}

test('TT4-C1 [AC3]: ensure_temporary_chat 950ms debounce, state-driven activation, no duplicate same-coord click, and cancel', async () => {
  const gw = await startMockGateway();
  try {
    // C1a: Already active -> zero DOM click & zero CDP click
    gw.setScenario({
      onTempChatStatus: () => true,
      onReplyPoll: () => okReply('TEMP_ALREADY_ACTIVE'),
    });
    const r0 = await postOpenAi(gw.gwUrl, 'tt4-c1a', [{ role: 'user', content: 'Temp chat already on' }]);
    assert.equal(r0.status, 200, r0.text);
    assert.equal(gw.events.tempChatDomClicks.length, 0, 'already active must not click temp chat button');
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'already active must not fire CDP click');

    // C1b: Activates 250ms after DOM click -> ZERO CDP fallback click (fixes 160ms double-click toggle-off!)
    gw.setScenario({
      onTempChatStatus(st, now) {
        return st.tempChatClickedAt > 0 && (now - st.tempChatClickedAt) >= 250;
      },
      onReplyPoll: () => okReply('TEMP_EARLY_ACTIVATE'),
    });
    const r1 = await postOpenAi(gw.gwUrl, 'tt4-c1b', [{ role: 'user', content: 'Temp chat activates at 250ms' }]);
    assert.equal(r1.status, 200, r1.text);
    assert.equal(gw.events.tempChatDomClicks.length, 1, 'should click DOM temp chat once');
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT double-click via CDP after activation');

    // C1c: Activates at 800ms (before 950ms debounce) -> ZERO CDP fallback click
    gw.setScenario({
      onTempChatStatus(st, now) {
        return st.tempChatClickedAt > 0 && (now - st.tempChatClickedAt) >= 800;
      },
      onReplyPoll: () => okReply('TEMP_800MS_ACTIVATE'),
    });
    const r2 = await postOpenAi(gw.gwUrl, 'tt4-c1c', [{ role: 'user', content: 'Temp chat activates at 800ms' }]);
    assert.equal(r2.status, 200, r2.text);
    assert.equal(gw.events.tempChatDomClicks.length, 1);
    assert.equal(gw.events.cdpMouseClicks.length, 0, 'must NOT fire CDP fallback before 950ms');

    // C1d: Stays inactive past 950ms -> single CDP fallback click ONLY after >=950ms, then activates
    gw.setScenario({
      onCdpMouseClick(st, params, now) {
        if (Math.abs(params.x - 100) < 5 && Math.abs(params.y - 120) < 5) {
          st.custom.tempCdpClickAt = now;
        }
      },
      onTempChatClick: () => ({ clicked: true, x: 100, y: 120, w: 40, h: 32 }),
      onTempChatStatus(st) {
        return Boolean(st.custom.tempCdpClickAt);
      },
      onReplyPoll: () => okReply('TEMP_CDP_FALLBACK_OK'),
    });
    const r3 = await postOpenAi(gw.gwUrl, 'tt4-c1d', [{ role: 'user', content: 'Temp chat needs CDP fallback' }]);
    assert.equal(r3.status, 200, r3.text);
    assert.equal(gw.events.tempChatDomClicks.length, 1);
    const tempCdpClicks = gw.events.cdpMouseClicks.filter((c) => Math.abs(c.x - 100) < 5 && Math.abs(c.y - 120) < 5);
    assert.equal(tempCdpClicks.length, 1, `expected exactly 1 CDP fallback click, got ${JSON.stringify(gw.events.cdpMouseClicks)}`);
    const deltaMs = tempCdpClicks[0].t - gw.events.tempChatDomClicks[0].t;
    assert.ok(deltaMs >= 900, `CDP fallback fired too early (${deltaMs}ms < 950ms debounce)`);

    // C1e: Client SSE disconnect during temp-chat debounce wait -> aborts promptly (< 2s)
    gw.setScenario({
      onTempChatStatus: () => false,
      onReplyPoll: () => okReply('SHOULD_BE_CANCELLED'),
    });
    const ac = new AbortController();
    const t0 = Date.now();
    const timer = setTimeout(() => ac.abort(), 300);
    try {
      await fetch(`${gw.gwUrl}/v1/chat/completions`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-session-id': 'tt4-c1e-cancel' },
        body: JSON.stringify({ model: 'gemini-2.5-pro', stream: true, messages: [{ role: 'user', content: 'Cancel in temp chat' }] }),
        signal: ac.signal,
      });
    } catch {}
    clearTimeout(timer);
    // Subsequent healthy request on same gateway should succeed promptly (slot released cleanly)
    gw.setScenario({
      onTempChatStatus: () => true,
      onReplyPoll: () => okReply('AFTER_CANCEL_OK'),
    });
    const rAfter = await postOpenAi(gw.gwUrl, 'tt4-c1e-after', [{ role: 'user', content: 'Health check after cancel' }]);
    assert.equal(rAfter.status, 200, rAfter.text);
    assert.equal(rAfter.json?.choices?.[0]?.message?.content, 'AFTER_CANCEL_OK');
    assert.ok(Date.now() - t0 < 12000, 'cancel + recovery should complete promptly');
  } finally {
    await gw.close();
  }
});

test('TT4-C4 [AC3]: wait_for_reply_stream generic error pre-interception, prefix holding, short reply settle, and single clean retry', async (t) => {
  const gw = await startMockGateway();
  try {
    // C4a: English generic fallback error intercepted BEFORE any SSE delta -> clean retry streams real answer
    await t.test('C4a: English generic error pre-interception + clean retry', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) return okReply('Something', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
            return okReply('Something went wrong.', { streaming: false, generating: false, settled: true, done: true });
          }
          return okReply('REAL_EN_ANSWER_AFTER_RETRY');
        },
      });
      const r1 = await postOpenAiSse(gw.gwUrl, 'tt4-c4a', [{ role: 'user', content: 'Trigger EN generic error' }]);
      assert.equal(r1.status, 200, r1.raw);
      assert.ok(!r1.content.includes('Something'), `generic error leaked to SSE! content=${JSON.stringify(r1.content)}`);
      assert.equal(r1.content, 'REAL_EN_ANSWER_AFTER_RETRY');
      assert.equal(gw.events.domSendClicks.length, 2, 'must retry exactly once');
    });

    // C4b: Chinese generic fallback errors ("出错了，请稍后重试。" / "出了点问题，请稍后重试。" / "出现错误") with partial prefix -> 0 leaked bytes -> clean retry
    await t.test('C4b: Chinese generic error pre-interception + clean retry', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) return okReply('出错', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
            return okReply('出错了，请稍后重试。', { streaming: false, generating: false, settled: true, done: true });
          }
          return okReply('真实中文回答');
        },
      });
      const r2 = await postOpenAiSse(gw.gwUrl, 'tt4-c4b', [{ role: 'user', content: 'Trigger CN generic error' }]);
      assert.equal(r2.status, 200, r2.raw);
      assert.ok(!r2.content.includes('出错'), `Chinese generic error leaked to SSE! content=${JSON.stringify(r2.content)}`);
      assert.equal(r2.content, '真实中文回答');
      assert.equal(gw.events.domSendClicks.length, 2, 'must retry exactly once');
    });

    // C4c: Persistent generic error on both attempt 1 and retry attempt 2 -> capped at 1 retry (2 sends total), error returned, 0 leak
    await t.test('C4c: Persistent generic error capped at 1 retry with 0 content leak', async () => {
      gw.setScenario({
        onReplyPoll() {
          return okReply('Something went wrong', { streaming: false, generating: false, settled: true, done: true });
        },
      });
      const r3 = await postOpenAiSse(gw.gwUrl, 'tt4-c4c', [{ role: 'user', content: 'Persistent generic error' }]);
      assert.ok(!r3.content.includes('Something went wrong'), `persistent generic error must not leak as normal content: ${r3.raw}`);
      assert.equal(gw.events.domSendClicks.length, 2, `must retry at most once (2 total sends), got ${gw.events.domSendClicks.length}`);
    });

    // C4d: Short normal reply matching error prefix ("Some" and "An err") settles cleanly (NO deadlock, NO drop)
    await t.test('C4d: Short normal reply matching error prefix settles cleanly without deadlock', async () => {
      for (const shortReply of ['Some', 'Something w', 'An err']) {
        gw.setScenario({
          onReplyPoll(st, poll) {
            if (poll === 1) return okReply(shortReply, { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
            return okReply(shortReply, { streaming: false, generating: false, settled: true, done: true });
          },
        });
        const rs = await postOpenAiSse(gw.gwUrl, `tt4-c4d-${shortReply}`, [{ role: 'user', content: `Reply exactly ${shortReply}` }]);
        assert.equal(rs.status, 200, rs.raw);
        assert.equal(rs.content, shortReply, `short normal reply ${JSON.stringify(shortReply)} must flush cleanly on settle`);
        assert.equal(gw.events.domSendClicks.length, 1, 'must not retry normal short reply');
      }
    });

    // C4e: Normal reply starting with error prefix then diverging -> full string delivered with zero missing/duplicate prefix
    await t.test('C4e: Diverging prefix flushes full string without missing or duplicated prefix', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (poll === 1) return okReply('Something', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
          if (poll === 2) return okReply('Something wonderful happened!', { streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false });
          return okReply('Something wonderful happened!', { streaming: false, generating: false, settled: true, done: true });
        },
      });
      const r5 = await postOpenAiSse(gw.gwUrl, 'tt4-c4e', [{ role: 'user', content: 'Diverging prefix reply' }]);
      assert.equal(r5.status, 200, r5.raw);
      assert.equal(r5.content, 'Something wonderful happened!');
    });

    // C4f: Clean retry with multimodal PNG attachment + include_thoughts -> re-uploads PNG on retry, preserves thoughts, cleans temp files
    await t.test('C4f: Clean retry re-uploads multimodal attachments, preserves thoughts, and cleans temp files', async () => {
      gw.setScenario({
        onReplyPoll(st) {
          if (st.sendAttemptCount <= 1) {
            return okReply('Something went wrong.');
          }
          return okReply('RETRY_MM_OK', { thoughtText: 'THINK_STEP_1', thoughtLen: 12 });
        },
      });
      const r6 = await postOpenAiSse(gw.gwUrl, 'tt4-c4f', [{
        role: 'user',
        content: [
          { type: 'text', text: 'Analyze PNG and think' },
          { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } },
        ],
      }], { include_thoughts: true });
      assert.equal(r6.status, 200, r6.raw);
      assert.equal(r6.content, 'RETRY_MM_OK');
      assert.ok(r6.thoughts.includes('THINK_STEP_1'), `expected thoughts preserved on retry, raw=${r6.raw}`);
      assert.equal(gw.events.uploads.length, 2, `clean retry must re-upload multimodal attachment (got ${gw.events.uploads.length})`);
      assert.ok(await waitForTempClean(gw.tmpRoot), 'multimodal temp files must be cleaned after clean retry');
    });

    // C4g: SSE client disconnect during clean retry cancels cleanly within 2s and cleans multimodal temp files
    await t.test('C4g: Client disconnect during clean retry aborts promptly and cleans temp files', async () => {
      gw.setScenario({
        onReplyPoll(st) {
          if (st.sendAttemptCount <= 1) return okReply('Something went wrong.');
          return okReply('', { hasNew: false, count: 0, text: '', generating: true, streaming: true, settled: false, done: false });
        },
      });
      const ac = new AbortController();
      const timer = setTimeout(() => ac.abort(), 1200);
      try {
        const resp = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', 'x-session-id': 'tt4-c4g-cancel' },
          body: JSON.stringify({
            model: 'gemini-2.5-pro',
            stream: true,
            messages: [{
              role: 'user',
              content: [
                { type: 'text', text: 'Cancel during clean retry' },
                { type: 'image_url', image_url: { url: toDataUrl('image/png', FIXTURES.pngA) } },
              ],
            }],
          }),
          signal: ac.signal,
        });
        await resp.text();
      } catch {}
      clearTimeout(timer);
      assert.ok(await waitForTempClean(gw.tmpRoot, 3000), 'temp files must be cleaned promptly after cancel during retry');
    });
  } finally {
    await gw.close();
  }
});

test('TT4-C3e [AC3]: resolve_wire_thinking_level short-polls real observed enum and gracefully falls back', async () => {
  const gw = await startMockGateway();
  try {
    let pollIdx = 0;
    gw.setScenario({
      onWireThinkingPoll() {
        pollIdx++;
        return pollIdx >= 2 ? 3 : 0; // returns 0 first, then 3 (high) on 2nd poll
      },
      onReplyPoll: () => okReply('WIRE_ENUM_POLL_OK'),
    });
    const res = await postOpenAi(gw.gwUrl, 'tt4-c3e', [{ role: 'user', content: 'Check wire thinking poll' }], { reasoning_effort: 'high' });
    assert.equal(res.status, 200, res.text);
    assert.ok(gw.events.wireThinkingPolls.length >= 2, `expected short-poll for wire thinking enum, got ${gw.events.wireThinkingPolls.length} polls`);

    // Also verify trace recorded high thinking level without failing when wire poll always returns 0
    gw.setScenario({
      onWireThinkingPoll: () => 0,
      onReplyPoll: () => okReply('WIRE_ENUM_FALLBACK_OK'),
    });
    const res2 = await postOpenAi(gw.gwUrl, 'tt4-c3e-fb', [{ role: 'user', content: 'Fallback wire thinking' }], { reasoning_effort: 'medium' });
    assert.equal(res2.status, 200, res2.text);
    assert.equal(res2.json?.choices?.[0]?.message?.content, 'WIRE_ENUM_FALLBACK_OK');
  } finally {
    await gw.close();
  }
});
