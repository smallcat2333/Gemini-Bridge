import test from 'node:test';
import assert from 'node:assert/strict';
import { startMockGateway } from './tt4_cdp_mock.mjs';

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

async function postOpenAiSse(gwUrl, sessionId, messages) {
  const resp = await fetch(`${gwUrl}/v1/chat/completions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-session-id': sessionId },
    body: JSON.stringify({ model: 'gemini-2.5-pro', stream: true, messages }),
  });
  const raw = await resp.text();
  const contentDeltas = [];
  for (const line of raw.split(/\r?\n/)) {
    if (!line.startsWith('data: ')) continue;
    const payload = line.slice(6).trim();
    if (!payload || payload === '[DONE]') continue;
    try {
      const obj = JSON.parse(payload);
      const d = obj.choices?.[0]?.delta;
      if (typeof d?.content === 'string') contentDeltas.push(d.content);
    } catch {}
  }
  return { status: resp.status, raw, content: contentDeltas.join('') };
}

test('TT6-R1 [AC3]: Full CN (Simplified/Traditional) + EN fallback error variants intercept before SSE delta and clean-retry once', async (t) => {
  const gw = await startMockGateway();
  try {
    const cases = [
      { id: 'en-gen-resp', prefix: 'There was an', full: 'There was an error generating a response.' },
      { id: 'en-sww-code', prefix: 'Something went', full: 'Something went wrong (5)' },
      { id: 'cn-short-1', prefix: '出错', full: '出错了' },
      { id: 'cn-short-1-held-then-settled', prefix: '出错了', full: '出错了' },
      { id: 'cn-short-2', prefix: '出了点', full: '出了点问题' },
      { id: 'cn-short-3', prefix: '出现', full: '出现错误' },
      { id: 'cn-short-4', prefix: '发生', full: '发生错误' },
      { id: 'cn-retry-alt', prefix: '出错了', full: '出错了，请稍后再试' },
      { id: 'cn-unable', prefix: '出了点问题', full: '出了点问题，无法生成内容' },
      { id: 'cn-sorry', prefix: '抱歉，出了', full: '抱歉，出了点问题' },
      { id: 'cn-trad-short', prefix: '出了點', full: '出了點問題' },
      { id: 'cn-trad-full', prefix: '出了點問題', full: '出了點問題，請稍後再試。' },
      { id: 'cn-ws-padded', prefix: ' 出错', full: '  出错了，请稍后重试。  ' },
    ];

    for (const c of cases) {
      await t.test(c.id, async () => {
        gw.setScenario({
          onReplyPoll(st, poll) {
            if (st.sendAttemptCount <= 1) {
              if (poll === 1) {
                return okReply(c.prefix, {
                  streaming: true,
                  generating: true,
                  settled: false,
                  done: false,
                  stopped: false,
                  hasCopyBtn: false,
                });
              }
              return okReply(c.full);
            }
            return okReply(`RETRY_OK_${c.id}`);
          },
        });
        const r = await postOpenAiSse(gw.gwUrl, `tt6-r1-${c.id}`, [
          { role: 'user', content: `trigger ${c.id}` },
        ]);
        assert.equal(r.status, 200, r.raw);
        assert.ok(
          !r.content.includes(c.prefix.trim()),
          `prefix ${JSON.stringify(c.prefix)} leaked to SSE for ${c.id}! content=${JSON.stringify(r.content)}`
        );
        assert.equal(r.content, `RETRY_OK_${c.id}`);
        assert.equal(gw.events.domSendClicks.length, 2, `${c.id} must clean-retry once`);
      });
    }
  } finally {
    await gw.close();
  }
});

test('TT6-R2 [AC3]: Persistent Chinese generic error caps at 1 retry with 0 SSE content leak', async () => {
  const gw = await startMockGateway();
  try {
    gw.setScenario({
      onReplyPoll(_st, poll) {
        if (poll === 1) {
          return okReply('出错', {
            streaming: true,
            generating: true,
            settled: false,
            done: false,
            stopped: false,
            hasCopyBtn: false,
          });
        }
        return okReply('出错了，请稍后重试。');
      },
    });
    const r = await postOpenAiSse(gw.gwUrl, 'tt6-r2-persist-cn', [
      { role: 'user', content: 'persistent cn error' },
    ]);
    assert.ok(!r.content.includes('出错'), `persistent CN error leaked to SSE content: ${JSON.stringify(r.content)}`);
    assert.equal(gw.events.domSendClicks.length, 2, `must retry at most once, got ${gw.events.domSendClicks.length}`);
  } finally {
    await gw.close();
  }
});

test('TT6-R3 [AC3]: Short normal Chinese/English replies matching held prefixes settle cleanly with 0 retry', async (t) => {
  const gw = await startMockGateway();
  try {
    const shortNormals = ['出错', '出了点', '出现', '发生', '發生', '抱歉', 'There was an'];
    for (let i = 0; i < shortNormals.length; i++) {
      const text = shortNormals[i];
      await t.test(`settles ${JSON.stringify(text)}`, async () => {
        gw.setScenario({
          onReplyPoll(_st, poll) {
            if (poll === 1) {
              return okReply(text, {
                streaming: true,
                generating: true,
                settled: false,
                done: false,
                stopped: false,
                hasCopyBtn: false,
              });
            }
            return okReply(text);
          },
        });
        const r = await postOpenAiSse(gw.gwUrl, `tt6-r3-short-${i}`, [
          { role: 'user', content: `echo ${text}` },
        ]);
        assert.equal(r.status, 200, r.raw);
        assert.equal(r.content, text, `short normal reply ${JSON.stringify(text)} must flush cleanly on settle`);
        assert.equal(gw.events.domSendClicks.length, 1, `short normal reply ${JSON.stringify(text)} must not retry`);
      });
    }
  } finally {
    await gw.close();
  }
});

test('TT6-R4 [AC3]: Normal technical prose containing or starting with error words is NOT falsely intercepted and loses 0 prefix chars', async (t) => {
  const gw = await startMockGateway();
  try {
    const techReplies = [
      {
        id: 'cn-contains-err',
        p1: '当网络断开时，程序会提示出错了',
        full: '当网络断开时，程序会提示出错了，建议增加指数退避重试机制。',
      },
      {
        id: 'cn-starts-chuxian',
        p1: '出现错误',
        full: '出现错误的原因是配置文件缺少必填字段 port，请补齐后重启。',
      },
      {
        id: 'cn-starts-chucuo',
        p1: '出错了',
        full: '出错了：第 42 行存在未闭合的花括号，请检查函数体末尾。',
      },
      {
        id: 'cn-starts-fasheng',
        p1: '发生错误',
        full: '发生错误时请检查返回的 Result<T, E> 并打印上下文日志。',
      },
      {
        id: 'cn-starts-chuledian',
        p1: '出了点问题',
        full: '出了点问题，不过我们可以按以下三步排查：1. 查端口 2. 看日志 3. 重启服务。',
      },
      {
        id: 'en-starts-there-was-an-error',
        p1: 'There was an error',
        full: 'There was an error in your unit test mock because the timeout was set to 1ms instead of 5000ms.',
      },
      {
        id: 'en-starts-something-went-wrong',
        p1: 'Something went wrong',
        full: 'Something went wrong in line 12 of your Rust code because the mutex was poisoned.',
      },
      {
        id: 'en-long-prose-with-something-went-wrong',
        p1: 'When debugging the gateway, seeing Something went wrong',
        full: 'When debugging the gateway, seeing Something went wrong in the browser UI usually means the upstream session dropped. You can inspect the structured trace log, verify whether the tab was background-throttled, and confirm that the SendState machine prevented duplicate prompt submission before retrying cleanly.',
      },
      {
        id: 'cn-long-prose-quoting-error',
        p1: '如果你在页面看到「出错了，请稍后重试。」',
        full: '如果你在页面看到「出错了，请稍后重试。」提示，通常是因为上游会话临时异常或网络抖动。建议先查看网关 trace 日志确认是否已触发同标签页干净重试，如果连续两次仍失败再检查浏览器登录状态、代理网络连通性以及当前账号的对话额度是否充足。',
      },
    ];

    for (const item of techReplies) {
      await t.test(`${item.id} (single-poll settled)`, async () => {
        gw.setScenario({
          onReplyPoll() {
            return okReply(item.full);
          },
        });
        const r = await postOpenAiSse(gw.gwUrl, `tt6-r4-oneshot-${item.id}`, [
          { role: 'user', content: `explain oneshot ${item.id}` },
        ]);
        assert.equal(r.status, 200, r.raw);
        assert.equal(
          r.content,
          item.full,
          `single-poll normal reply ${item.id} falsely intercepted! sends=${gw.events.domSendClicks.length}, raw=${r.raw.slice(0, 300)}`
        );
        assert.equal(gw.events.domSendClicks.length, 1, `single-poll normal reply ${item.id} must not trigger retry`);
      });

      await t.test(`${item.id} (streaming first chunk matches short error then continues)`, async () => {
        gw.setScenario({
          onReplyPoll(_st, poll) {
            if (poll === 1) {
              return okReply(item.p1, {
                streaming: true,
                generating: true,
                settled: false,
                done: false,
                stopped: false,
                hasCopyBtn: false,
              });
            }
            if (poll === 2) {
              return okReply(item.full, {
                streaming: true,
                generating: true,
                settled: false,
                done: false,
                stopped: false,
                hasCopyBtn: false,
              });
            }
            return okReply(item.full);
          },
        });
        const r = await postOpenAiSse(gw.gwUrl, `tt6-r4-stream-${item.id}`, [
          { role: 'user', content: `explain stream ${item.id}` },
        ]);
        assert.equal(r.status, 200, r.raw);
        assert.equal(
          r.content,
          item.full,
          `streaming normal reply ${item.id} falsely intercepted mid-stream! sends=${gw.events.domSendClicks.length}, raw=${r.raw.slice(0, 300)}`
        );
        assert.equal(gw.events.domSendClicks.length, 1, `streaming normal reply ${item.id} must not trigger retry`);
      });
    }
  } finally {
    await gw.close();
  }
});

test('TT8-R5 [AC3]: Anchored grammar boundaries (apology prefix hold/diverge, error-code punctuation, short apology settle)', async (t) => {
  const gw = await startMockGateway();
  try {
    await t.test('sorry-en-stream-intercept', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) {
              return okReply('Sorry, something went wrong', {
                streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false,
              });
            }
            return okReply('Sorry, something went wrong. Please try again later.');
          }
          return okReply('RETRY_SORRY_EN_OK');
        },
      });
      const r = await postOpenAiSse(gw.gwUrl, 'tt8-r5-sorry-en-err', [{ role: 'user', content: 'sorry en err' }]);
      assert.equal(r.status, 200, r.raw);
      assert.ok(!r.content.includes('Sorry'), `leaked apology error prefix: ${r.content}`);
      assert.equal(r.content, 'RETRY_SORRY_EN_OK');
      assert.equal(gw.events.domSendClicks.length, 2);
    });

    await t.test('sorry-en-stream-diverge', async () => {
      const full = 'Sorry, something went wrong in your config parser because the YAML indentation was off.';
      gw.setScenario({
        onReplyPoll(_st, poll) {
          if (poll === 1) {
            return okReply('Sorry, something went wrong', {
              streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false,
            });
          }
          if (poll === 2) {
            return okReply(full, {
              streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false,
            });
          }
          return okReply(full);
        },
      });
      const r = await postOpenAiSse(gw.gwUrl, 'tt8-r5-sorry-en-diverge', [{ role: 'user', content: 'sorry en diverge' }]);
      assert.equal(r.status, 200, r.raw);
      assert.equal(r.content, full);
      assert.equal(gw.events.domSendClicks.length, 1);
    });

    await t.test('cn-sorry-full-intercept', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) {
              return okReply('抱歉，出错了', {
                streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false,
              });
            }
            return okReply('抱歉，出错了，请稍后重试。');
          }
          return okReply('RETRY_SORRY_CN_OK');
        },
      });
      const r = await postOpenAiSse(gw.gwUrl, 'tt8-r5-sorry-cn-err', [{ role: 'user', content: 'sorry cn err' }]);
      assert.equal(r.status, 200, r.raw);
      assert.ok(!r.content.includes('抱歉'), `leaked CN apology error: ${r.content}`);
      assert.equal(r.content, 'RETRY_SORRY_CN_OK');
      assert.equal(gw.events.domSendClicks.length, 2);
    });

    await t.test('en-code-suffix-dot', async () => {
      gw.setScenario({
        onReplyPoll(st, poll) {
          if (st.sendAttemptCount <= 1) {
            if (poll === 1) {
              return okReply('Something went wrong', {
                streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false,
              });
            }
            return okReply('Something went wrong (5).');
          }
          return okReply('RETRY_CODE_DOT_OK');
        },
      });
      const r = await postOpenAiSse(gw.gwUrl, 'tt8-r5-code-dot', [{ role: 'user', content: 'code dot err' }]);
      assert.equal(r.status, 200, r.raw);
      assert.ok(!r.content.includes('Something'), `leaked error code variant: ${r.content}`);
      assert.equal(r.content, 'RETRY_CODE_DOT_OK');
      assert.equal(gw.events.domSendClicks.length, 2);
    });

    for (const [id, text] of [['short-apology-en', 'Sorry,'], ['short-apology-cn', '抱歉，']]) {
      await t.test(id, async () => {
        gw.setScenario({
          onReplyPoll(_st, poll) {
            if (poll === 1) {
              return okReply(text, {
                streaming: true, generating: true, settled: false, done: false, stopped: false, hasCopyBtn: false,
              });
            }
            return okReply(text);
          },
        });
        const r = await postOpenAiSse(gw.gwUrl, `tt8-r5-${id}`, [{ role: 'user', content: `echo ${text}` }]);
        assert.equal(r.status, 200, r.raw);
        assert.equal(r.content, text);
        assert.equal(gw.events.domSendClicks.length, 1);
      });
    }
  } finally {
    await gw.close();
  }
});
