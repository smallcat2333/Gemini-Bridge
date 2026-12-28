import { startMockGateway } from './tt4_cdp_mock.mjs';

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

function okReply(text, extra = {}) {
  return {
    hasNew: true, count: 1, text, markdown: text, html: `<p>${text}</p>`,
    streaming: false, generating: false, waitingInput: false, pendingCard: null,
    settled: true, done: true, thinking: false, hasCopyBtn: true, stopped: true,
    alertText: '', ...extra,
  };
}

const gw = await startMockGateway({ accountsJson: makeTwoAccountsJson(), extraArgs: ['--stall-timeout', '4'] });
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
  const resp = await fetch(`${gw.gwUrl}/v1/chat/completions`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-session-id': 'diag-b7b' },
    body: JSON.stringify({ model: 'gemini-2.5-pro', stream: false, messages: [{ role: 'user', content: 'Quota relay diag' }] }),
  });
  console.log('STATUS:', resp.status, 'BODY:', await resp.text());
  console.log('EVENTS navigations:', gw.events.navigations);
  console.log('EVENTS domSendClicks:', gw.events.domSendClicks.map((e) => e.accountIndex));
  console.log('STDERR:\n' + gw.stderrLines.join(''));
} finally {
  await gw.close();
}
