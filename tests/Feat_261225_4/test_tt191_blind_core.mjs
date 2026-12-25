import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {
  createMockCdp,
  startGateway,
  apiJson,
  findFileRecursive,
} from './tt191_helpers.mjs';

test('TT191-1 [AC1]: v1 compat variants, atomic persistence (report+alerts), and live runtime expiry WITHOUT restart', async (t) => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-ac1-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    assert.equal((await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' })).status, 200);
    await gw.stop();
    gw = null;

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    assert.ok(accountsPath, 'accounts.json must be created');
    const accountsDir = path.dirname(accountsPath);

    await t.test('1a: v1 schema with omitted auto_relay loads cleanly with defaults', async () => {
      fs.writeFileSync(accountsPath, JSON.stringify({
        accounts: [
          { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
          { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
        ],
        active_account_id: 'u0',
      }, null, 2), 'utf8');

      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const v1Omitted = await apiJson(gw, 'GET', '/api/accounts');
      assert.equal(v1Omitted.status, 200);
      assert.equal(v1Omitted.json.accounts.length, 2);
      assert.equal(v1Omitted.json.strategy, 'relay');
      assert.equal(v1Omitted.json.patrol.enabled, false);
      assert.equal(v1Omitted.json.patrol.interval_secs, 600);
      assert.equal(v1Omitted.json.patrol.only_when_idle, true);
      await gw.stop();
      gw = null;
    });

    await t.test('1b: live runtime expiry WITHOUT restart recovers status, ready_accounts & scheduling', async () => {
      const now = Math.floor(Date.now() / 1000);
      fs.writeFileSync(accountsPath, JSON.stringify({
        version: 2,
        accounts: [
          { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
          { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
        ],
        active_account_id: 'u0',
        auto_relay: true,
        strategy: 'relay',
        model_routes: {},
        runtime_states: {
          u0: {
            status: 'cooldown',
            cooldown_until_ts: now + 8,
            exhausted_models: {},
            reset_hint: '8秒后账号冷却恢复',
            quota_report: {
              account_id: 'u0',
              authuser: 0,
              checked_at: now - 5,
              logged_in: true,
              email: 'a@test.com',
              plan_tier: 'AI Ultra',
              active_model: 'gemini-4-carbon',
              models: [{ label: 'Carbon', model_id: 'gemini-4-carbon', status: 'limited', note: '8秒后恢复' }],
              banners: [],
              reset_hint: '8秒后账号冷却恢复',
            },
          },
          u1: {
            status: 'cooldown',
            cooldown_until_ts: null,
            exhausted_models: {
              'gemini-4-carbon': { until_ts: now + 8, reset_hint: '8秒后模型恢复' },
            },
            reset_hint: '8秒后模型恢复',
          },
        },
      }, null, 2), 'utf8');

      gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
      const beforeExp = await apiJson(gw, 'GET', '/api/accounts');
      assert.equal(beforeExp.status, 200);
      const u0Before = beforeExp.json.accounts.find((a) => a.id === 'u0');
      const u1Before = beforeExp.json.accounts.find((a) => a.id === 'u1');
      assert.equal(u0Before.status, 'cooldown');
      assert.ok((u0Before.cooldown_remaining_secs || 0) > 0, `u0 should still be in cooldown right after boot: ${JSON.stringify(u0Before)}`);
      assert.ok(u0Before.quota_report && u0Before.quota_report.plan_tier === 'AI Ultra', 'persisted quota_report must survive restart');
      assert.deepEqual(u1Before.exhausted_models, ['gemini-4-carbon'], 'u1 should still have unexpired gemini-4-carbon');

      // Wait until both 8s timers expire at runtime WITHOUT restarting gateway
      const waitMs = Math.max(1000, (now + 9 - Math.floor(Date.now() / 1000)) * 1000 + 300);
      await new Promise((r) => setTimeout(r, waitMs));

      const afterExp = await apiJson(gw, 'GET', '/api/accounts');
      const statusAfterExp = await apiJson(gw, 'GET', '/api/status');
      assert.equal(afterExp.status, 200);
      const u0After = afterExp.json.accounts.find((a) => a.id === 'u0');
      const u1After = afterExp.json.accounts.find((a) => a.id === 'u1');

      // Check zero temp file residue
      const residue = fs.readdirSync(accountsDir).filter((f) => f !== 'accounts.json' && (f.includes('.tmp') || f.includes('accounts.json.')));
      assert.equal(residue.length, 0, `Unexpected temp file residue: ${residue.join(', ')}`);

      // Live request for gemini-4-carbon should now succeed on u0
      cdp.state.chatAuthUsers.length = 0;
      const chatAfterExp = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-carbon',
        messages: [{ role: 'user', content: 'after live expiry' }],
      }, { 'x-session-id': 'tt191-live-exp' });
      assert.equal(chatAfterExp.status, 200, `chat after live expiry failed: ${chatAfterExp.text}`);
      assert.equal(cdp.state.chatAuthUsers.at(-1), 0, 'u0 should be schedulable again after runtime cooldown expiry');

      // Re-fetch /api/accounts & /api/status to verify status field & ready_accounts recovered to ready!
      const afterChatAcc = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0Final = afterChatAcc.accounts.find((a) => a.id === 'u0');
      const u1Final = afterChatAcc.accounts.find((a) => a.id === 'u1');
      assert.equal(
        u0After.status,
        'ready',
        `u0 expired cooldown at runtime: cooldown_remaining_secs=${u0After.cooldown_remaining_secs}, exhausted_models=${JSON.stringify(u0After.exhausted_models)}, but u0.status stayed '${u0After.status}' (after chat: '${u0Final.status}', /api/status ready_accounts=${statusAfterExp.json.stats.ready_accounts}, exhausted_accounts=${statusAfterExp.json.stats.exhausted_accounts})`,
      );
      assert.equal(
        u1After.status,
        'ready',
        `u1 expired model limit at runtime: cooldown_remaining_secs=${u1After.cooldown_remaining_secs}, exhausted_models=${JSON.stringify(u1After.exhausted_models)}, but u1.status stayed '${u1After.status}' (after chat: '${u1Final.status}')`,
      );
      assert.equal(statusAfterExp.json.stats.ready_accounts, 2, `Expected ready_accounts=2 after runtime expiry, got ${statusAfterExp.json.stats.ready_accounts}`);
      assert.equal(statusAfterExp.json.stats.exhausted_accounts, 0, `Expected exhausted_accounts=0 after runtime expiry, got ${statusAfterExp.json.stats.exhausted_accounts}`);

      await gw.stop();
      gw = null;
    });
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-2 [AC2]: Dual-protocol (OpenAI + Anthropic) load_balance/model_routing, live mid-request A->B relay & account deletion route cleanup', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-ac2-'));
  const cdp = await createMockCdp();
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    const futureTs = Math.floor(Date.now() / 1000) + 3600;
    fs.writeFileSync(accountsPath, JSON.stringify({
      version: 2,
      accounts: [
        { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
        { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
        { id: 'u2', label: 'C', authuser: 2, app_url: 'https://gemini.google.com/u/2/app', email: 'c@test.com', enabled: true, priority: 2 },
        { id: 'u3', label: 'Disabled', authuser: 3, app_url: 'https://gemini.google.com/u/3/app', email: 'd@test.com', enabled: false, priority: 3 },
      ],
      active_account_id: 'u0',
      auto_relay: true,
      strategy: 'load_balance',
      model_routes: {},
      runtime_states: {
        u0: {
          status: 'ready',
          cooldown_until_ts: null,
          exhausted_models: { 'gemini-4-carbon': { until_ts: futureTs, reset_hint: 'carbon exhausted on u0' } },
        },
      },
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    cdp.state.chatAuthUsers.length = 0;
    for (let i = 0; i < 2; i++) {
      const rOai = await apiJson(gw, 'POST', '/v1/chat/completions', {
        model: 'gemini-4-carbon',
        messages: [{ role: 'user', content: `oai lb ${i}` }],
      }, { 'x-session-id': `tt191-oai-lb-${i}` });
      assert.equal(rOai.status, 200, `OpenAI LB ${i} failed: ${rOai.text}`);

      const rAnth = await apiJson(gw, 'POST', '/v1/messages', {
        model: 'gemini-4-carbon',
        max_tokens: 128,
        messages: [{ role: 'user', content: `anth lb ${i}` }],
      }, { 'anthropic-version': '2023-06-01', 'x-session-id': `tt191-anth-lb-${i}` });
      assert.equal(rAnth.status, 200, `Anthropic LB ${i} failed: ${rAnth.text}`);
    }
    assert.equal(cdp.state.chatAuthUsers.filter((u) => u === 0).length, 0, 'u0 with carbon exhausted must get 0 carbon hits');
    assert.equal(cdp.state.chatAuthUsers.filter((u) => u === 3).length, 0, 'disabled u3 must get 0 hits');
    assert.ok(cdp.state.chatAuthUsers.filter((u) => u === 1).length >= 1, 'u1 must receive load-balanced carbon traffic');
    assert.ok(cdp.state.chatAuthUsers.filter((u) => u === 2).length >= 1, 'u2 must receive load-balanced carbon traffic');

    cdp.state.chatAuthUsers.length = 0;
    for (let i = 0; i < 6; i++) {
      const rHe = await apiJson(gw, 'POST', '/v1/messages', {
        model: 'gemini-4-helium',
        max_tokens: 128,
        messages: [{ role: 'user', content: `helium lb ${i}` }],
      }, { 'anthropic-version': '2023-06-01', 'x-session-id': `tt191-he-lb-${i}` });
      assert.equal(rHe.status, 200, `Helium LB ${i} failed: ${rHe.text}`);
    }
    assert.ok(cdp.state.chatAuthUsers.includes(0), 'u0 must NOT be collaterally blocked for healthy gemini-4-helium');
    assert.equal(cdp.state.chatAuthUsers.includes(3), false, 'disabled u3 must never be scheduled');

    await apiJson(gw, 'POST', '/api/accounts/reset-quota', { account_id: 'u0' });
    const setMr = await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: { 'gemini-4-carbon': 'u1', 'gemini-4-hydrogen': 'u2' },
    });
    assert.equal(setMr.status, 200);

    cdp.state.chatAuthUsers.length = 0;
    const rAnthMr = await apiJson(gw, 'POST', '/v1/messages', {
      model: 'gemini-4-hydrogen',
      max_tokens: 128,
      messages: [{ role: 'user', content: 'anthropic model routing' }],
    }, { 'anthropic-version': '2023-06-01', 'x-session-id': 'tt191-anth-mr' });
    assert.equal(rAnthMr.status, 200);
    assert.equal(cdp.state.chatAuthUsers.at(-1), 2);

    const beforeRelay = (await apiJson(gw, 'GET', '/api/accounts')).json.relay_count || 0;
    cdp.state.chatAuthUsers.length = 0;
    cdp.state.quotaErrorAuthUsers.add(1);
    const rLiveRelay = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-carbon',
      messages: [{ role: 'user', content: 'trigger live relay from u1' }],
    }, { 'x-session-id': 'tt191-live-relay' });
    cdp.state.quotaErrorAuthUsers.clear();
    assert.equal(rLiveRelay.status, 200);
    assert.equal(cdp.state.chatAuthUsers[0], 1);
    assert.ok(cdp.state.chatAuthUsers.length >= 2 && cdp.state.chatAuthUsers.at(-1) !== 1);
    const afterRelayAcc = (await apiJson(gw, 'GET', '/api/accounts')).json;
    assert.ok((afterRelayAcc.relay_count || 0) > beforeRelay);

    const delU2 = await apiJson(gw, 'DELETE', '/api/accounts/u2');
    assert.equal(delU2.status, 200);

    cdp.state.chatAuthUsers.length = 0;
    const rAfterDel = await apiJson(gw, 'POST', '/v1/chat/completions', {
      model: 'gemini-4-hydrogen',
      messages: [{ role: 'user', content: 'after deleting u2' }],
    }, { 'x-session-id': 'tt191-after-del' });
    assert.equal(rAfterDel.status, 200);
    assert.notEqual(cdp.state.chatAuthUsers.at(-1), 2);

    const curStrat = (await apiJson(gw, 'GET', '/api/accounts/strategy')).json;
    const nextRoutes = { ...(curStrat.model_routes || {}), 'gemini-4-neon': 'u0' };
    const saveAfterDel = await apiJson(gw, 'POST', '/api/accounts/strategy', {
      strategy: 'model_routing',
      model_routes: nextRoutes,
    });
    assert.equal(saveAfterDel.status, 200);

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test('TT191-3 [AC3]: Patrol next_run_ts, same-report conflict (both orders), unknown non-clear, recovery alert & single-alert ack', async (t) => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'gb-tt191-ac3-'));
  const cdp = await createMockCdp([
    { id: 'idle-0', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/0/app' },
    { id: 'idle-1', type: 'page', title: 'Google Gemini', url: 'https://gemini.google.com/u/1/app' },
  ]);
  let gw = null;
  try {
    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });
    await apiJson(gw, 'POST', '/api/accounts/strategy', { strategy: 'relay' });
    await gw.stop();

    const accountsPath = findFileRecursive(tmpRoot, 'accounts.json');
    fs.writeFileSync(accountsPath, JSON.stringify({
      version: 2,
      accounts: [
        { id: 'u0', label: 'A', authuser: 0, app_url: 'https://gemini.google.com/u/0/app', email: 'a@test.com', enabled: true, priority: 0 },
        { id: 'u1', label: 'B', authuser: 1, app_url: 'https://gemini.google.com/u/1/app', email: 'b@test.com', enabled: true, priority: 1 },
      ],
      active_account_id: 'u0',
      auto_relay: true,
      strategy: 'relay',
      model_routes: {},
      runtime_states: {},
    }, null, 2), 'utf8');

    gw = await startGateway({ tmpRoot, cdpPort: cdp.port });

    await t.test('3a: next_run_ts lifecycle when toggling patrol on/off', async () => {
      const pOff = (await apiJson(gw, 'GET', '/api/quota/patrol')).json;
      const pOffObj = pOff.patrol || pOff;
      assert.equal(pOffObj.enabled, false);
      assert.equal(pOffObj.next_run_ts, null);

      const nowTs = Math.floor(Date.now() / 1000);
      const pOnRes = await apiJson(gw, 'POST', '/api/quota/patrol', { enabled: true, interval_secs: 120, only_when_idle: true });
      assert.equal(pOnRes.status, 200);
      await new Promise((r) => setTimeout(r, 150));
      const pOnObj = ((await apiJson(gw, 'GET', '/api/quota/patrol')).json.patrol) || (await apiJson(gw, 'GET', '/api/quota/patrol')).json;
      assert.equal(pOnObj.enabled, true);
      if (pOnObj.next_run_ts !== null && pOnObj.next_run_ts !== undefined) {
        assert.ok(pOnObj.next_run_ts >= nowTs + 60 && pOnObj.next_run_ts <= nowTs + 200);
      }
    });

    await t.test('3b: same-report duplicate model_id conflict ([limited, available] and [available, limited]) must keep limited', async () => {
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [
          { label: 'Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:00' },
          { label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'available', note: null },
        ],
      };
      cdp.state.probeBehavior[1] = {
        loginRequired: false,
        models: [
          { label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'available', note: null },
          { label: 'Pro', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:30' },
        ],
      };
      const conflictRun = await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      assert.equal(conflictRun.status, 200);

      const accConflict = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0Conf = accConflict.accounts.find((a) => a.id === 'u0');
      const u1Conf = accConflict.accounts.find((a) => a.id === 'u1');
      assert.ok(
        (u1Conf.exhausted_models || []).includes('gemini-4-carbon'),
        `Same-report conflict [available, limited] on u1 must preserve limited! Got u1=${JSON.stringify(u1Conf)}`,
      );
      assert.ok(
        (u0Conf.exhausted_models || []).includes('gemini-4-carbon'),
        `Same-report conflict [limited, available] on u0 must preserve limited! Got u0=${JSON.stringify(u0Conf)}`,
      );
    });

    await t.test('3c: unknown probe status must not clear unexpired limited model; available emits recovery alert; single-alert ack works', async () => {
      // Seed unambiguous limited on u0 & u1 first so 3c/3d/3e run cleanly regardless of 3b
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [{ label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'limited', note: 'Try again after 23:00' }],
      };
      cdp.state.probeBehavior[1] = {
        loginRequired: false,
        models: [{ label: 'Gemini 4 Neon', modelId: 'gemini-4-neon', status: 'limited', note: 'Try again after 23:30' }],
      };
      await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      const seeded = (await apiJson(gw, 'GET', '/api/accounts')).json;
      assert.ok((seeded.accounts.find((a) => a.id === 'u0').exhausted_models || []).includes('gemini-4-carbon'));

      // Probe returning status='unknown' on u0 must NOT clear unexpired gemini-4-carbon
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [{ label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'unknown', note: '未检测到明确配额标记' }],
      };
      await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      const accUnknown = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0Unk = accUnknown.accounts.find((a) => a.id === 'u0');
      assert.ok(
        (u0Unk.exhausted_models || []).includes('gemini-4-carbon'),
        `Probe returning 'unknown' must NOT prematurely clear unexpired exhausted model! Got u0=${JSON.stringify(u0Unk)}`,
      );

      // Confirmed 'available' clears limit AND emits recovery alert
      const alertsBeforeRec = (accUnknown.alerts || []).length;
      cdp.state.probeBehavior[0] = {
        loginRequired: false,
        models: [{ label: 'Gemini 4 Carbon', modelId: 'gemini-4-carbon', status: 'available', note: null }],
      };
      await apiJson(gw, 'POST', '/api/quota/patrol/run', {});
      const accRec = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const u0Rec = accRec.accounts.find((a) => a.id === 'u0');
      assert.equal(u0Rec.status, 'ready');
      assert.equal((u0Rec.exhausted_models || []).length, 0);
      assert.ok(
        (accRec.alerts || []).length > alertsBeforeRec &&
        (accRec.alerts || []).some((a) => a.account_id === 'u0' && (String(a.kind).includes('recover') || String(a.message).includes('恢复'))),
        `Recovery must emit a recovery alert for u0! Alerts=${JSON.stringify(accRec.alerts)}`,
      );

      // Selective single-alert ack ({ alert_id }) vs full ack ({})
      const unreadBefore = (accRec.alerts || []).filter((a) => !a.acknowledged);
      assert.ok(unreadBefore.length >= 2, `Expected >=2 unread alerts, got ${unreadBefore.length}`);
      const firstAlertId = unreadBefore[0].id;
      const ackOne = await apiJson(gw, 'POST', '/api/quota/alerts/ack', { alert_id: firstAlertId });
      assert.equal(ackOne.status, 200);

      const accAfterOne = (await apiJson(gw, 'GET', '/api/accounts')).json;
      const unreadAfterOne = (accAfterOne.alerts || []).filter((a) => !a.acknowledged);
      assert.equal(unreadAfterOne.length, unreadBefore.length - 1, 'Single alert_id ack must acknowledge exactly 1 alert');
      assert.equal(accAfterOne.alerts.find((a) => a.id === firstAlertId)?.acknowledged, true);

      const ackAll = await apiJson(gw, 'POST', '/api/quota/alerts/ack', {});
      assert.equal(ackAll.status, 200);
      assert.equal((await apiJson(gw, 'GET', '/api/status')).json.stats.quota_alert_count, 0);
    });

    await gw.stop();
    gw = null;
  } finally {
    if (gw) await gw.stop();
    await cdp.close();
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});
