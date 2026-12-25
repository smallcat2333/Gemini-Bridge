import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, '..', '..');

test('AC1 & AC6: static invariants (no Box::leak, console.html untouched, High-DPI minHeight <= 480)', () => {
  const piConfigSrc = fs.readFileSync(path.join(REPO_ROOT, 'src', 'web', 'pi_config.rs'), 'utf8');
  assert.equal(piConfigSrc.includes('Box::leak'), false, 'src/web/pi_config.rs must not contain Box::leak');

  const tauriConf = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, 'harness', 'src-tauri', 'tauri.conf.json'), 'utf8')
  );
  const minHeight = tauriConf.app.windows[0].minHeight;
  assert.ok(minHeight <= 480, `tauri.conf.json minHeight should be <= 480, got ${minHeight}`);

  const diffFiles = execFileSync('git', ['diff', '--name-only', 'a001e5d..HEAD'], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
    windowsHide: true,
  });
  assert.equal(
    diffFiles.includes('src/web/console.html'),
    false,
    'AC6: src/web/console.html must not be modified'
  );
});

test('AC1-AC5: harness/ui/index.html inline script parses cleanly with zero syntax errors', () => {
  const html = fs.readFileSync(path.join(REPO_ROOT, 'harness', 'ui', 'index.html'), 'utf8');
  const m = html.match(/<script>([\s\S]*?)<\/script>/);
  assert.ok(m && m[1], 'expected inline <script> block in harness/ui/index.html');
  // Compile without executing to verify JS syntax
  assert.doesNotThrow(() => new vm.Script(m[1], { filename: 'harness/ui/index.html' }));
});

test('AC5: buildReplayRequestFromTrace handles structured replay_body and legacy fallback', () => {
  const html = fs.readFileSync(path.join(REPO_ROOT, 'harness', 'ui', 'index.html'), 'utf8');
  const start = html.indexOf('function buildReplayRequestFromTrace(');
  assert.ok(start > 0, 'buildReplayRequestFromTrace function not found');
  const end = html.indexOf('\nasync function replayTraceById(', start);
  assert.ok(end > start, 'end anchor for buildReplayRequestFromTrace not found');
  const fnSrc = html.slice(start, end);
  const sandbox = {};
  vm.runInNewContext(`${fnSrc}\nthis.fn = buildReplayRequestFromTrace;`, sandbox);
  const build = sandbox.fn;

  // Structured replay_body
  const r1 = build({
    protocol: 'anthropic',
    model: 'gemini-4-carbon',
    replay_path: '/v1/messages',
    replay_body: { model: 'gemini-4-carbon', max_tokens: 256, messages: [{ role: 'user', content: 'hi' }] },
  });
  assert.equal(r1.path, '/v1/messages');
  assert.equal(r1.isAnthropic, true);
  assert.equal(r1.payload.max_tokens, 256);

  // Legacy fallback without replay_body
  const r2 = build({
    protocol: 'openai',
    model: 'gemini-4-neon',
    effort: 'high',
    stream: true,
    full_input: 'legacy prompt',
  });
  assert.equal(r2.path, '/v1/chat/completions');
  assert.equal(r2.isAnthropic, false);
  assert.equal(r2.payload.reasoning_effort, 'high');
  assert.equal(r2.payload.stream, true);
  assert.deepEqual(
    JSON.parse(JSON.stringify(r2.payload.messages)),
    [{ role: 'user', content: 'legacy prompt' }]
  );
});
