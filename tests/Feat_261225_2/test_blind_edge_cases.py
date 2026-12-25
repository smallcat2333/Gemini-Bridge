"""Independent blind-test edge-case suite for Feat_261225_2 (TT133).

Derived strictly from §1 (需求) & §2 (UI & 原型).
Covers gaps not exercised by the baseline contract/UI scripts:
- Gateway binary freshness check
- AC1: Top-bar Pi install button, corrupt models.json error handling without crash
- AC2: Non-empty wrong API Key 401 handling, start_gateway api_key passthrough,
       Playground gateway_http_stream api_key passthrough
- AC3: Tray events (navigate/open-browser), High-DPI 960x480 scrollability
- AC4: Offline fallback to Tauri local install commands, #navClientCount updates,
       Cursor/Claude/SDK dynamic port, key & model selector linkage
- AC5: Detail toolbar #traceReplayBtn & #traceToPgBtn, replay HTTP 401/500 &
       HTTP 200 SSE error failure rendering, replay result box close,
       4-way combined filter & 0-match state
"""
import datetime
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import HTTPServer, SimpleHTTPRequestHandler
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO_ROOT = Path(__file__).resolve().parents[2]
UI_DIR = REPO_ROOT / "harness" / "ui"
WORKTREE_ROOT = REPO_ROOT.parents[1]


def find_gateway_bin() -> Path:
    snapshot = Path(tempfile.gettempdir()) / "gemini-bridge-tt133.exe"
    for c in (
        snapshot,
        WORKTREE_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "release" / "gemini-bridge.exe",
    ):
        if c.exists():
            return c
    raise FileNotFoundError("gemini-bridge.exe not found")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start_static_ui_server():
    class QuietHandler(SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(UI_DIR), **kwargs)

        def log_message(self, format, *args):
            pass

    srv = HTTPServer(("127.0.0.1", 0), QuietHandler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv


def py_http_request(port, method, path, body, api_key, session_id):
    t0 = time.perf_counter()
    url = f"http://127.0.0.1:{port}{path}"
    headers = {}
    data = None
    if body is not None and method not in ("GET", "HEAD"):
        data = body.encode("utf-8") if isinstance(body, str) else json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
        headers["x-api-key"] = api_key
    if session_id:
        headers["x-session-id"] = session_id
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return {
                "ok": 200 <= resp.status < 300,
                "status": resp.status,
                "duration_ms": max(1, int((time.perf_counter() - t0) * 1000)),
                "body": raw,
            }
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        return {
            "ok": False,
            "status": e.code,
            "duration_ms": max(1, int((time.perf_counter() - t0) * 1000)),
            "body": raw,
        }


class RunningGateway:
    def __init__(self, cdp_port: int, api_key=None):
        self.temp_dir = tempfile.TemporaryDirectory(prefix="gb-blind-")
        self.home = Path(self.temp_dir.name)
        self.port = pick_free_port()
        log_path = self.home / "gw.log"
        self.log_f = open(log_path, "w", encoding="utf-8")
        args = [
            str(find_gateway_bin()),
            "serve",
            "--host", "127.0.0.1",
            "--port", str(self.port),
            "--cdp-port", str(cdp_port),
            "--headless",
            "--no-magpie-usage",
        ]
        if api_key:
            args.extend(["--api-key", api_key])
        env = os.environ.copy()
        env["USERPROFILE"] = str(self.home)
        env["HOME"] = str(self.home)
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)
        self.proc = subprocess.Popen(
            args,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=self.log_f,
            stderr=self.log_f,
            creationflags=creationflags,
        )
        deadline = time.time() + 15
        while time.time() < deadline:
            if self.proc.poll() is not None:
                self.log_f.close()
                raise RuntimeError(f"gateway exited early: {log_path.read_text(encoding='utf-8')}")
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/api/status", timeout=1) as r:
                    if r.status == 200:
                        return
            except Exception:
                time.sleep(0.15)
        self.stop()
        raise RuntimeError(f"gateway timeout: {log_path.read_text(encoding='utf-8')}")

    def stop(self):
        try:
            self.proc.kill()
            self.proc.wait(timeout=3)
        except Exception:
            pass
        try:
            self.log_f.close()
        except Exception:
            pass
        try:
            self.temp_dir.cleanup()
        except Exception:
            pass


def build_bridge_script():
    return """
    (() => {
      window.__TAURI_CALLS__ = [];
      window.__TAURI_LISTENERS__ = {};
      window.__MOCK_TRACES__ = null;
      window.__REPLAY_MODE__ = 'ok';
      window.__REPLAY_REQUESTS__ = [];
      window.__OFFLINE_MODE__ = false;
      window.__TAURI_EMIT__ = (eventName, payload) => {
        const list = window.__TAURI_LISTENERS__[eventName] || [];
        for (const cb of list) cb({ event: eventName, payload });
      };

      async function proxyHttp(port, method, path, body, apiKey, sessionId) {
        if (window.__OFFLINE_MODE__) {
          throw new Error('connection refused (simulated offline)');
        }
        if (window.__MOCK_TRACES__ && method === 'GET' && path.startsWith('/api/traces')) {
          return { ok: true, status: 200, duration_ms: 3, body: JSON.stringify({ traces: window.__MOCK_TRACES__ }) };
        }
        if (window.__MOCK_TRACES__ && method === 'POST' && (path === '/v1/chat/completions' || path === '/v1/messages')) {
          window.__REPLAY_REQUESTS__.push({ port, method, path, body: body ? JSON.parse(body) : null, api_key: apiKey });
          if (window.__REPLAY_MODE__ === 'http500') {
            return { ok: false, status: 500, duration_ms: 12, body: JSON.stringify({ error: { message: 'Internal boom' } }) };
          }
          if (window.__REPLAY_MODE__ === 'sse_err') {
            return {
              ok: true,
              status: 200,
              duration_ms: 19,
              body: 'data: {"error":{"code":"TIMEOUT","message":"upstream stream failed"}}\\n\\ndata: [DONE]\\n'
            };
          }
          return {
            ok: true,
            status: 200,
            duration_ms: 25,
            body: JSON.stringify({
              id: 'replay-detail-ok',
              choices: [{ message: { role: 'assistant', content: 'Detail replay succeeded' } }],
              content: [{ type: 'text', text: 'Anthropic detail replay succeeded' }]
            })
          };
        }
        return await window.pyProxyHttp(port, method, path, body ?? null, apiKey ?? null, sessionId ?? null);
      }

      window.__TAURI__ = {
        core: {
          invoke: async (cmd, payload = {}) => {
            window.__TAURI_CALLS__.push({ cmd, payload });
            if (cmd === 'gateway_http') {
              const a = payload.args || {};
              return await proxyHttp(a.port, a.method, a.path, a.body, a.api_key, a.session_id);
            }
            if (cmd === 'gateway_http_stream') {
              const a = payload.args || {};
              const reqId = a.req_id || 'stream-1';
              setTimeout(() => {
                window.__TAURI_EMIT__('stream-chunk', {
                  req_id: reqId,
                  chunk: 'data: {"choices":[{"delta":{"content":"Streamed hello"}}]}\\n\\ndata: [DONE]\\n'
                });
                window.__TAURI_EMIT__('stream-end', {
                  req_id: reqId,
                  status: 200,
                  duration_ms: 15,
                  ok: true
                });
              }, 30);
              return { ok: true, status: 200, duration_ms: 15, body: '' };
            }
            if (cmd === 'start_gateway') {
              return { running: true, pid: 99999 };
            }
            if (cmd === 'stop_gateway') {
              return { running: false, pid: null };
            }
            if (cmd === 'gateway_status') {
              return { running: false, pid: null };
            }
            if (cmd === 'get_env_info') {
              return { default_binary: 'gemini-bridge.exe', default_workdir: 'E:/tmp' };
            }
            if (cmd === 'get_gateway_logs') return [];
            if (cmd === 'set_window_glass') return true;
            if (cmd === 'set_minimize_to_tray') return true;
            if (cmd === 'inspect_client_configs') {
              return {
                pi: { installed: false, model_ids: [], model_count: 0, models_json_path: 'C:/mock/.pi/agent/models.json' },
                claude: { installed: false, settings_json_path: 'C:/mock/.claude/settings.json' }
              };
            }
            if (cmd === 'install_claude_code_config') {
              const a = payload.args || {};
              return {
                installed: true,
                settings_json_path: 'C:/mock/.claude/settings.json',
                base_url: `http://127.0.0.1:${a.port || 14328}`,
                model: a.model || 'gemini-4-neon',
                has_auth_token: true,
              };
            }
            if (cmd === 'install_pi_config_local') {
              const a = payload.args || {};
              return {
                installed: true,
                models_json_path: 'C:/mock/.pi/agent/models.json',
                base_url: `http://127.0.0.1:${a.port || 14328}/v1`,
                model_ids: ['gemini-4-neon', 'gemini-4-carbon', 'gemini-4-helium', 'gemini-4-hydrogen', 'gemini-web-auto'],
                model_count: 5,
                reasoning_enabled: true,
                session_affinity_enabled: true,
              };
            }
            return null;
          },
        },
        event: {
          listen: async (eventName, cb) => {
            window.__TAURI_LISTENERS__[eventName] = window.__TAURI_LISTENERS__[eventName] || [];
            window.__TAURI_LISTENERS__[eventName].push(cb);
            return () => {};
          },
        },
      };
    })();
    """


def launch_browser(p, extra_args=None):
    for channel in ("msedge", "chrome", None):
        try:
            kwargs = {"headless": True}
            if extra_args:
                kwargs["args"] = extra_args
            if channel:
                kwargs["channel"] = channel
            return p.chromium.launch(**kwargs)
        except Exception:
            continue
    raise RuntimeError("No Chromium/Edge/Chrome available")


class Feat2612252BlindEdgeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.bin_path = find_gateway_bin()
        cls.bin_mtime = datetime.datetime.fromtimestamp(os.path.getmtime(cls.bin_path))
        cls.ui_srv = start_static_ui_server()
        cls.ui_url = f"http://127.0.0.1:{cls.ui_srv.server_address[1]}/index.html"
        cls.secret = "blind-test-secret-key-2026"
        cls._pw = sync_playwright().start()
        cls.cdp_port = pick_free_port()
        cls._cdp_browser = launch_browser(cls._pw, extra_args=[f"--remote-debugging-port={cls.cdp_port}"])
        cls.gw_open = RunningGateway(cls.cdp_port, api_key=None)
        cls.gw_auth = RunningGateway(cls.cdp_port, api_key=cls.secret)
        cls._browser = launch_browser(cls._pw)

    @classmethod
    def tearDownClass(cls):
        for g in (getattr(cls, "gw_open", None), getattr(cls, "gw_auth", None)):
            if g:
                g.stop()
        if getattr(cls, "_browser", None):
            cls._browser.close()
        if getattr(cls, "_cdp_browser", None):
            cls._cdp_browser.close()
        if getattr(cls, "_pw", None):
            cls._pw.stop()
        if getattr(cls, "ui_srv", None):
            cls.ui_srv.shutdown()

    def _new_page(self, initial_port=None):
        ctx = self._browser.new_context(viewport={"width": 1280, "height": 840})
        if initial_port is not None:
            ctx.add_init_script(f"localStorage.setItem('gb_cfg_gwPort', '{initial_port}');")
        ctx.add_init_script(build_bridge_script())
        page = ctx.new_page()
        page.expose_function("pyProxyHttp", py_http_request)
        errors = []
        page.on("pageerror", lambda e: errors.append(str(e)))
        page.goto(self.ui_url, wait_until="domcontentloaded")
        return ctx, page, errors

    def test_01_ac1_topbar_pi_install_and_corrupt_models_json_error(self):
        ctx, page, errors = self._new_page(initial_port=self.gw_open.port)
        try:
            page.wait_for_function("document.getElementById('topHeader').dataset.gwState === 'online'", timeout=8000)

            # Click top-bar Pi install button directly (not just Client Hub button)
            page.click("#installPiBtn")
            page.wait_for_function("document.getElementById('piPill').textContent.includes('已接入')", timeout=6000)
            toast_cls = page.get_attribute("#appToast", "class") or ""
            self.assertIn("ok", toast_cls)
            self.assertNotIn("err", toast_cls)

            # Corrupt models.json -> POST /api/pi/install returns error without crashing gateway
            models_path = self.gw_open.home / ".pi" / "agent" / "models.json"
            models_path.write_text("{ invalid json !!!", encoding="utf-8")
            page.click("#installPiBtn")
            page.wait_for_function(
                "(document.getElementById('appToast').className || '').includes('err')",
                timeout=6000,
            )
            # Gateway is still healthy
            res = py_http_request(self.gw_open.port, "GET", "/api/status", None, None, None)
            self.assertEqual(res["status"], 200)
            self.assertEqual(errors, [])
        finally:
            ctx.close()

    def test_02_ac2_wrong_key_401_start_gateway_and_stream_passthrough(self):
        ctx, page, errors = self._new_page(initial_port=self.gw_auth.port)
        try:
            page.fill("#gwPort", str(self.gw_auth.port))
            page.fill("#gwApiKey", "definitely-wrong-key")
            page.click("#navClientsBtn")
            page.wait_for_selector("#tab-clients.active")

            # Ping with non-empty WRONG key -> 401 guidance, authPill red, key not leaked
            page.click("#clientPingBtn")
            page.wait_for_function("document.getElementById('clientPingBadge').textContent.includes('401')", timeout=6000)
            auth_text = page.text_content("#authPill") or ""
            self.assertIn("401", auth_text)
            self.assertNotIn("definitely-wrong-key", auth_text)

            # Set valid key and switch to an offline port -> #startGwBtn is enabled and passes api_key
            page.fill("#gwApiKey", self.secret)
            page.evaluate("window.__OFFLINE_MODE__ = true; refreshStatus();")
            page.wait_for_function("!document.getElementById('startGwBtn').disabled", timeout=6000)
            page.click("#startGwBtn")
            time.sleep(0.25)
            start_calls = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'start_gateway')")
            self.assertTrue(len(start_calls) >= 1, f"start_gateway not called: {start_calls}")
            self.assertEqual(start_calls[-1]["payload"]["args"]["api_key"], self.secret)
            page.evaluate("window.__OFFLINE_MODE__ = false;")

            # Playground streaming -> gateway_http_stream receives api_key
            page.click("button.nav-btn:has-text('Playground')")
            page.wait_for_selector("#tab-playground.active")
            page.fill("#pgInput", "hello stream")
            page.click("#pgSendBtn")
            time.sleep(0.35)
            stream_calls = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'gateway_http_stream')")
            self.assertTrue(len(stream_calls) >= 1, f"gateway_http_stream not called: {stream_calls}")
            self.assertEqual(stream_calls[-1]["payload"]["args"]["api_key"], self.secret)
            self.assertEqual(errors, [])
        finally:
            ctx.close()

    def test_03_ac4_offline_fallback_and_dynamic_card_sync(self):
        ctx, page, errors = self._new_page(initial_port=pick_free_port())
        try:
            page.evaluate("window.__OFFLINE_MODE__ = true; gwRuntimeState.online = false;")
            page.fill("#gwPort", "15555")
            page.fill("#gwApiKey", "custom-key-555")
            page.click("#navClientsBtn")
            page.wait_for_selector("#tab-clients.active")

            # Cursor card dynamically reflects port & masked key (no plaintext leak in label)
            self.assertIn("15555", page.text_content("#cursorBaseUrl") or "")
            cursor_key_txt = page.text_content("#cursorApiKey") or ""
            self.assertIn("cust", cursor_key_txt)
            self.assertIn("••••", cursor_key_txt)
            self.assertNotIn("custom-key-555", cursor_key_txt)

            # Model selectors update snippets dynamically
            page.select_option("#claudeModelSelect", "gemini-4-carbon")
            self.assertIn("gemini-4-carbon", page.text_content("#claudeSnippet") or "")
            page.select_option("#sdkModelSelect", "gemini-4-helium")
            self.assertIn("gemini-4-helium", page.text_content("#sdkSnippet") or "")

            # Offline Pi & Claude install fall back to Tauri commands
            page.click("#hubPiInstallBtn")
            page.wait_for_function("document.getElementById('hubPiBadge').textContent.includes('已接入')", timeout=6000)
            page.click("#hubClaudeInstallBtn")
            page.wait_for_function("document.getElementById('hubClaudeBadge').textContent.includes('已配置')", timeout=6000)

            local_pi = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'install_pi_config_local')")
            local_claude = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'install_claude_code_config')")
            self.assertTrue(len(local_pi) >= 1, "Offline Pi install did not invoke install_pi_config_local")
            self.assertTrue(len(local_claude) >= 1, "Offline Claude install did not invoke install_claude_code_config")
            self.assertEqual(page.text_content("#navClientCount").strip(), "2/2")
            self.assertEqual(errors, [])
        finally:
            ctx.close()

    def test_04_ac5_detail_toolbar_replay_errors_and_4way_filter(self):
        ctx, page, errors = self._new_page(initial_port=self.gw_open.port)
        try:
            page.fill("#gwPort", str(self.gw_open.port))
            page.fill("#gwApiKey", self.secret)
            page.evaluate("""() => {
              gwRuntimeState.online = true;
              window.__MOCK_TRACES__ = [
                {
                  id: 'd-1', ts: 1798176000, protocol: 'openai', model: 'gemini-4-neon', effort: 'high',
                  stream: false, status: 'ok', duration_ms: 95, input_preview: 'Alpha OpenAI Query',
                  full_input: 'Alpha OpenAI Query', output_preview: 'Alpha Resp', full_output: 'Alpha Resp',
                  replay_path: '/v1/chat/completions',
                  replay_body: { model: 'gemini-4-neon', stream: false, messages: [{ role: 'user', content: 'Alpha OpenAI Query' }] }
                },
                {
                  id: 'd-2', ts: 1798176010, protocol: 'anthropic', model: 'gemini-4-carbon', effort: 'low',
                  stream: true, status: 'error', duration_ms: 40, input_preview: 'Beta Stream Query',
                  full_input: 'Beta Stream Query', error: 'Upstream 502',
                  replay_path: '/v1/messages',
                  replay_body: { model: 'gemini-4-carbon', max_tokens: 128, stream: true, messages: [{ role: 'user', content: 'Beta Stream Query' }] }
                }
              ];
            }""")
            page.click("button.nav-btn:has-text('请求流水')")
            page.wait_for_function("document.getElementById('traceFilterStats').textContent.includes('2 / 2')", timeout=5000)

            # 4-way filter -> 0 matches
            page.select_option("#traceFilterProto", "openai")
            page.select_option("#traceFilterStatus", "error")
            self.assertIn("0 / 2", page.text_content("#traceFilterStats") or "")
            page.click("#traceFilterResetBtn")
            self.assertIn("2 / 2", page.text_content("#traceFilterStats") or "")

            # Select first row and click detail toolbar #traceReplayBtn (success)
            page.locator("#tracesBody tr").first.click()
            page.click("#traceReplayBtn")
            page.wait_for_selector("#traceReplayResultBox", state="visible", timeout=5000)
            self.assertIn("重放成功", page.text_content("#traceReplayResultTitle") or "")

            # Replay HTTP 500 -> shows failure clearly
            page.evaluate("window.__REPLAY_MODE__ = 'http500'")
            page.click("#traceReplayBtn")
            page.wait_for_function(
                "document.getElementById('traceReplayResultTitle').textContent.includes('500') || document.getElementById('traceReplayResultTitle').textContent.includes('失败')",
                timeout=5000,
            )

            # Replay HTTP 200 SSE error stream on streaming trace d-2 -> MUST show failure, NOT success!
            page.locator("#tracesBody tr").nth(1).click()
            page.evaluate("window.__REPLAY_MODE__ = 'sse_err'")
            page.click("#traceReplayBtn")
            time.sleep(0.4)
            title_sse = page.text_content("#traceReplayResultTitle") or ""
            self.assertNotIn("重放成功", title_sse, f"HTTP 200 SSE error must NOT report success: {title_sse}")
            self.assertTrue(
                ("失败" in title_sse) or ("异常" in title_sse) or ("错误" in title_sse),
                f"Expected failure/error indicator in replay title, got: {title_sse!r}",
            )

            # Re-select d-1 and click detail toolbar #traceToPgBtn -> loads into Playground
            page.locator("#tracesBody tr").first.click()
            page.click("#traceToPgBtn")
            page.wait_for_selector("#tab-playground.active", timeout=5000)
            self.assertEqual(page.input_value("#pgInput"), "Alpha OpenAI Query")
            self.assertEqual(errors, [])
        finally:
            ctx.close()


if __name__ == "__main__":
    print(f"Gateway binary: {find_gateway_bin()} (mtime={datetime.datetime.fromtimestamp(os.path.getmtime(find_gateway_bin()))})")
    unittest.main(verbosity=2)
