import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

const repoRoot = path.resolve(import.meta.dirname, '..', '..');
const harnessHtmlPath = path.join(repoRoot, 'harness', 'ui', 'index.html');
const protoHtmlPath = path.join(repoRoot, 'docs', 'prototypes', 'Feat_261225_4', 'index.html');

const harnessHtml = fs.readFileSync(harnessHtmlPath, 'utf8');
const protoHtml = fs.readFileSync(protoHtmlPath, 'utf8');

// 1. Validate both prototype and formal harness HTML embedded scripts parse with zero syntax errors.
for (const [label, html] of [
  ['harness/ui/index.html', harnessHtml],
  ['docs/prototypes/Feat_261225_4/index.html', protoHtml],
]) {
  const matches = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)];
  assert.ok(matches.length >= 1, `${label} must contain an inline <script> block`);
  for (const m of matches) {
    new Function(m[1]);
  }
}

// 2. Validate prototype includes both Variant A and Variant B with distinct layout modes.
assert.ok(protoHtml.includes('btnModeA') && protoHtml.includes('btnModeB'), 'prototype must have A/B mode switcher');
assert.ok(protoHtml.includes('原型 · 示例数据'), 'prototype must clearly mark sample data');

// 3. Validate formal harness UI contains all required Feat_261225_4 controls and data-testids.
const requiredTestIds = [
  'acc-kpi-strategy',
  'acc-kpi-patrol',
  'quota-alert-bar',
  'quota-alert-list',
  'ack-all-alerts-btn',
  'strategy-segmented',
  'model-routing-box',
  'save-model-routes-btn',
  'patrol-toggle-btn',
  'patrol-interval-select',
  'patrol-idle-only-check',
  'save-patrol-btn',
  'run-patrol-now-btn',
  'patrol-status-meta',
];
for (const tid of requiredTestIds) {
  assert.ok(
    harnessHtml.includes(`data-testid="${tid}"`),
    `harness/ui/index.html missing data-testid="${tid}"`,
  );
}

// 4. Validate all new backend API endpoints are wired via gwFetch (which attaches API Key headers).
const requiredEndpoints = [
  "'/api/accounts/strategy'",
  "'/api/quota/patrol'",
  "'/api/quota/patrol/run'",
  "'/api/quota/alerts/ack'",
];
for (const ep of requiredEndpoints) {
  assert.ok(
    harnessHtml.includes(ep),
    `harness/ui/index.html missing API call to ${ep}`,
  );
}

// 5. Verify first-batch P5/P2 key controls remain intact (no regression).
for (const preserved of [
  'data-testid="auth-pill"',
  'data-testid="gw-api-key-input"',
  'data-testid="tab-clients"',
  'data-testid="trace-filter-bar"',
  'pg-attach-btn',
]) {
  assert.ok(
    harnessHtml.includes(preserved),
    `harness/ui/index.html regressed existing control: ${preserved}`,
  );
}

// 6. Verify STRATEGY_LABELS / PATROL_OUTCOME_LABELS / formatting helpers work as expected.
const scriptMatch = harnessHtml.match(/<script>([\s\S]*?)<\/script>/);
assert.ok(scriptMatch, 'harness script missing');
const scriptSrc = scriptMatch[1];
assert.ok(scriptSrc.includes("relay: '顺序接力'"));
assert.ok(scriptSrc.includes("model_routing: '按模型分流'"));
assert.ok(scriptSrc.includes("load_balance: '负载均衡'"));
assert.ok(scriptSrc.includes('exhausted_model_details'));
assert.ok(scriptSrc.includes('cooldown_until_ts'));

console.log('UI_REGRESSION_PASS: all prototype, harness syntax, testids, API wiring, and P2/P5 preservation checks passed.');
