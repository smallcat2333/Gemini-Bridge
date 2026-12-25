import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer, SimpleHTTPRequestHandler
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO_ROOT = Path(__file__).resolve().parents[2]
UI_DIR = REPO_ROOT / "harness" / "ui"
EVIDENCE_DIR = REPO_ROOT / "docs" / "feat" / "evidence" / "Feat_261225_2"
WORKTREE_ROOT = REPO_ROOT.parents[1]


def find_gateway_bin() -> Path:
    snapshot = Path(tempfile.gettempdir()) / "gemini-bridge-tt133.exe"
    candidates = [
        snapshot,
        WORKTREE_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "release" / "gemini-bridge.exe",
    ]
    for c in candidates:
        if c.exists():
            return c
    raise FileNotFoundError(f"gemini-bridge.exe not found in {candidates}")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start_mock_cdp():
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def do_GET(self):
            port = self.server.server_address[1]
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            if self.path == "/json/version":
                payload = {
                    "Browser": "HeadlessChrome/130.0.0.0",
                    "Protocol-Version": "1.3",
                    "User-Agent": "Mozilla/5.0 HeadlessChrome/130.0.0.0",
                    "webSocketDebuggerUrl": f"ws://127.0.0.1:{port}/devtools/browser/mock",
                }
                self.wfile.write(json.dumps(payload).encode("utf-8"))
            else:
                self.wfile.write(b"[]")

    srv = HTTPServer(("127.0.0.1", 0), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv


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


class RunningGateway:
    def __init__(self, cdp_port: int, api_key=None):
        self.temp_dir = tempfile.TemporaryDirectory(prefix="gb-ui-e2e-")
        self.home = Path(self.temp_dir.name)
        self.port = pick_free_port()
        self.cdp_port = cdp_port
        self.api_key = api_key
        bin_path = find_gateway_bin()
        log_path = self.home / "gw.log"
        self.log_f = open(log_path, "w", encoding="utf-8")
        args = [
            str(bin_path),
            "serve",
            "--host", "127.0.0.1",
            "--port", str(self.port),
            "--cdp-port", str(self.cdp_port),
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
        raise RuntimeError(f"gateway did not start in time: {log_path.read_text(encoding='utf-8')}")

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


def build_tauri_bridge_script():
    return """
    (() => {
      window.__TAURI_CALLS__ = [];
      window.__TAURI_LISTENERS__ = {};
      window.__MOCK_TRACES__ = null;
      window.__REPLAY_REQUESTS__ = [];
      window.__TAURI_EMIT__ = (eventName, payload) => {
        const list = window.__TAURI_LISTENERS__[eventName] || [];
        for (const cb of list) cb({ event: eventName, payload });
      };

      async function proxyHttp(port, method, path, body, apiKey, sessionId) {
        if (window.__MOCK_TRACES__ && method === 'GET' && path.startsWith('/api/traces')) {
          return { ok: true, status: 200, duration_ms: 4, body: JSON.stringify({ traces: window.__MOCK_TRACES__ }) };
        }
        if (window.__MOCK_TRACES__ && method === 'POST' && (path === '/v1/chat/completions' || path === '/v1/messages')) {
          window.__REPLAY_REQUESTS__.push({ port, method, path, body: body ? JSON.parse(body) : null, api_key: apiKey });
          return {
            ok: true,
            status: 200,
            duration_ms: 42,
            body: JSON.stringify({
              id: 'replay-ok-1',
              choices: [{ message: { role: 'assistant', content: 'Replayed OK!' } }],
              content: [{ type: 'text', text: 'Replayed Anthropic OK!' }]
            })
          };
        }
        return await window.pyProxyHttp(port, method, path, body ?? null, apiKey ?? null, sessionId ?? null);
      }

      window.__TAURI__ = {
        core: {
          invoke: async (cmd, payload = {}) => {
            window.__TAURI_CALLS__.push({ cmd, payload });
            if (cmd === 'gateway_http' || cmd === 'gateway_http_stream') {
              const a = payload.args || {};
              return await proxyHttp(a.port, a.method, a.path, a.body, a.api_key, a.session_id);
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
            if (cmd === 'open_chrome_browser') {
              const a = payload.args || {};
              const port = a.gateway_port || a.port;
              return await proxyHttp(port, 'POST', '/api/browser/open', JSON.stringify({}), a.api_key, null);
            }
            if (cmd === 'inspect_client_configs') {
              return { pi: null, claude: null };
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
    raise RuntimeError("No Chromium/Edge/Chrome browser available for Playwright")


def run_all():
    EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
    ui_srv = start_static_ui_server()
    ui_url = f"http://127.0.0.1:{ui_srv.server_address[1]}/index.html"
    secret = "gb-ui-e2e-secret-key-4242"

    gw_open = None
    gw_auth = None
    try:
        with sync_playwright() as p:
            cdp_port = pick_free_port()
            cdp_browser = launch_browser(p, extra_args=[f"--remote-debugging-port={cdp_port}"])
            gw_open = RunningGateway(cdp_port=cdp_port, api_key=None)
            gw_auth = RunningGateway(cdp_port=cdp_port, api_key=secret)

            browser = launch_browser(p)
            context = browser.new_context(viewport={"width": 1280, "height": 840})
            context.add_init_script(build_tauri_bridge_script())
            page = context.new_page()
            page.expose_function("pyProxyHttp", py_http_request)

            console_errors = []
            page.on("pageerror", lambda err: console_errors.append(str(err)))

            # 1. Load UI and connect to unauthenticated gateway
            page.goto(ui_url, wait_until="domcontentloaded")
            page.fill("#gwPort", str(gw_open.port))
            page.evaluate("refreshAll()")
            page.wait_for_function("document.getElementById('topHeader').dataset.gwState === 'online'", timeout=8000)

            # AC1: Pi install button -> green toast, piPill & hubPiBadge update with model_count, NO error!
            page.click("#navClientsBtn")
            page.wait_for_selector("#tab-clients.active")
            page.click("#hubPiInstallBtn")
            page.wait_for_function(
                "document.getElementById('piPill').textContent.includes('已接入')",
                timeout=6000,
            )
            toast_cls = page.get_attribute("#appToast", "class") or ""
            toast_txt = page.text_content("#appToast") or ""
            assert "ok" in toast_cls and "err" not in toast_cls, f"AC1 toast expected ok, got class={toast_cls} text={toast_txt}"
            pi_pill_txt = page.text_content("#piPill") or ""
            hub_pi_badge = page.text_content("#hubPiBadge") or ""
            assert "已接入 (" in pi_pill_txt, f"AC1 piPill mismatch: {pi_pill_txt}"
            assert "已接入 · " in hub_pi_badge and "模型" in hub_pi_badge, f"AC1 hubPiBadge mismatch: {hub_pi_badge}"
            print(f"[PASS] UI-AC1 Pi install: piPill={pi_pill_txt!r}, hubPiBadge={hub_pi_badge!r}")

            # AC4: Unified Client Hub cards, dynamic port/key sync, format switches, Claude install
            for tid in ("client-card-pi", "client-card-claude", "client-card-cursor", "client-card-sdk"):
                assert page.is_visible(f"[data-testid='{tid}']"), f"AC4 missing card {tid}"

            page.click("#claudeFormatTabs .seg-btn:nth-child(2)")  # bash
            assert "export ANTHROPIC_BASE_URL=" in (page.text_content("#claudeSnippet") or "")
            page.click("#claudeFormatTabs .seg-btn:nth-child(3)")  # json
            claude_json = json.loads(page.text_content("#claudeSnippet") or "{}")
            assert str(gw_open.port) in claude_json["env"]["ANTHROPIC_BASE_URL"]

            # SDK format tabs
            sdk_tabs = page.locator("#sdkFormatTabs .seg-btn")
            assert sdk_tabs.count() == 5, f"expected 5 SDK tabs, got {sdk_tabs.count()}"
            for idx, expected_sub in enumerate(["OpenAI(", "new OpenAI(", "anthropic.Anthropic(", "/chat/completions", "/v1/messages"]):
                sdk_tabs.nth(idx).click()
                snippet = page.text_content("#sdkSnippet") or ""
                assert expected_sub in snippet, f"SDK tab {idx} missing {expected_sub!r}: {snippet}"

            # Claude Code install button
            page.click("#hubClaudeInstallBtn")
            page.wait_for_function("document.getElementById('hubClaudeBadge').textContent.includes('已配置')", timeout=6000)

            # Connectivity ping on open gateway
            page.click("#clientPingBtn")
            page.wait_for_function("document.getElementById('clientPingBadge').textContent.includes('连通正常')", timeout=6000)

            # RV389-R1 & RV424-R6: Verify Pi JSON preview outputs structured model objects with image input
            pi_preview_obj = json.loads(page.text_content("#piConfigPreview") or "{}")
            pi_models = pi_preview_obj.get("providers", {}).get("gemini-bridge", {}).get("models", [])
            assert len(pi_models) == 5 and all(
                isinstance(m, dict)
                and isinstance(m.get("id"), str)
                and m.get("reasoning") is True
                and m.get("input") == ["text", "image"]
                for m in pi_models
            ), f"Pi preview JSON models must be structured objects with text+image input: {pi_models}"

            # Capture screenshot of Client Hub
            page.screenshot(path=str(EVIDENCE_DIR / "ui_clients_hub.png"), full_page=False)
            print("[PASS] UI-AC4 Client Hub cards, format tabs, Claude install, ping & screenshot")

            # AC2: Switch to --api-key gateway, test 401 guidance, key input visibility toggle, persistence, and passthrough
            page.fill("#gwPort", str(gw_auth.port))
            page.fill("#gwApiKey", "")
            page.evaluate("refreshStatus()")
            page.wait_for_function("document.getElementById('authPill').textContent.includes('缺少密钥')", timeout=6000)

            # Ping without key -> 401 guidance
            page.click("#clientPingBtn")
            page.wait_for_function("document.getElementById('clientPingBadge').textContent.includes('401')", timeout=6000)
            auth_pill_401 = page.text_content("#authPill") or ""
            assert "401" in auth_pill_401, f"AC2 authPill should show 401, got {auth_pill_401!r}"

            # Enter API key, toggle visibility, verify persistence across reload
            page.fill("#gwApiKey", secret)
            assert page.get_attribute("#gwApiKey", "type") == "password"
            page.click("#toggleApiKeyBtn")
            assert page.get_attribute("#gwApiKey", "type") == "text"
            assert (page.text_content("#toggleApiKeyBtn") or "").strip() == "隐藏"
            page.click("#toggleApiKeyBtn")
            assert page.get_attribute("#gwApiKey", "type") == "password"

            # Verify client snippets dynamically reflect port + key
            assert str(gw_auth.port) in (page.text_content("#clientOpenAiUrl") or "")
            assert secret in (page.text_content("#sdkSnippet") or "")

            # Ping WITH key -> succeeds!
            page.click("#clientPingBtn")
            page.wait_for_function("document.getElementById('clientPingBadge').textContent.includes('连通正常')", timeout=6000)

            # Verify open_chrome_browser passes api_key (switch runtime state to headed so button triggers invoke)
            page.evaluate("gwRuntimeState.headless = false")
            page.click("#openBrowserBtn")
            time.sleep(0.3)
            open_calls = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'open_chrome_browser')")
            assert len(open_calls) >= 1 and open_calls[-1]["payload"]["args"]["api_key"] == secret, (
                f"AC2 open_chrome_browser must pass api_key, got {open_calls}"
            )

            # Reload and verify API Key persistence
            page.reload(wait_until="domcontentloaded")
            assert page.input_value("#gwApiKey") == secret, "AC2 API Key did not persist across reload"
            print("[PASS] UI-AC2 API Key visibility, persistence, 401 guidance & full passthrough")

            # AC3: Tray toggle button & tray-navigate event & High-DPI 960x480 layout
            assert "开" in (page.text_content("#trayToggleBtn") or ""), "AC3 tray toggle should default ON"
            page.click("#trayToggleBtn")
            assert "关" in (page.text_content("#trayToggleBtn") or "")
            page.click("#trayToggleBtn")
            assert "开" in (page.text_content("#trayToggleBtn") or "")
            tray_calls = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'set_minimize_to_tray')")
            assert any(c["payload"]["enabled"] is False for c in tray_calls) and any(
                c["payload"]["enabled"] is True for c in tray_calls
            ), f"AC3 set_minimize_to_tray calls missing: {tray_calls}"

            page.evaluate("window.__TAURI_EMIT__('tray-navigate', 'clients')")
            assert page.is_visible("#tab-clients.active"), "AC3 tray-navigate 'clients' failed"

            # RV389-R1: Tray stop-gateway while offline must NOT invoke stop_gateway
            before_stops = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'stop_gateway').length")
            page.evaluate("gwRuntimeState = { online: false, managed: false, headless: null }; window.__TAURI_EMIT__('tray-action', 'stop-gateway');")
            time.sleep(0.15)
            after_stops = page.evaluate("window.__TAURI_CALLS__.filter(c => c.cmd === 'stop_gateway').length")
            assert after_stops == before_stops, f"Offline tray stop must not invoke stop_gateway ({before_stops} -> {after_stops})"

            # RV393-R2: Offline-but-managed state on selected port keeps stop button & tray stop enabled and invokes stop_gateway(port)
            offline_managed_ok = page.evaluate("""async () => {
              const prevPort = document.getElementById('gwPort').value;
              document.getElementById('gwPort').value = '14391';
              applyGatewayUi({ phase: 'offline', managed: true, pid: 7788 });
              const managedPreserved = gwRuntimeState.managed === true && gwRuntimeState.online === false;
              const stopEnabled = !document.getElementById('stopGwBtn').disabled;
              const trayCallsBefore = window.__TAURI_CALLS__.filter(c => c.cmd === 'set_tray_gateway_state');
              const trayEnabled = trayCallsBefore.length > 0 && trayCallsBefore[trayCallsBefore.length - 1].payload.running === true;
              const stopsBefore = window.__TAURI_CALLS__.filter(c => c.cmd === 'stop_gateway').length;
              await stopGateway();
              const stopCalls = window.__TAURI_CALLS__.filter(c => c.cmd === 'stop_gateway');
              const calledWithPort = stopCalls.length === stopsBefore + 1 && stopCalls[stopCalls.length - 1].payload.port === 14391;
              document.getElementById('gwPort').value = prevPort;
              return { managedPreserved, stopEnabled, trayEnabled, calledWithPort };
            }""")
            assert all(offline_managed_ok.values()), f"RV393-R2 offline-managed stop failed: {offline_managed_ok}"

            # High-DPI 960x480 check
            page.set_viewport_size({"width": 960, "height": 480})
            time.sleep(0.15)
            header_box = page.locator("#topHeader").bounding_box()
            assert header_box and header_box["height"] < 260, f"AC3 High-DPI header too tall: {header_box}"
            page.set_viewport_size({"width": 1280, "height": 840})
            print("[PASS] UI-AC3 Tray toggle, tray-navigate event & 960x480 High-DPI layout")

            # AC5: Traces filtering, replay & load into Playground
            page.evaluate("""() => {
              gwRuntimeState.online = true;
              window.__MOCK_TRACES__ = [
                {
                  id: 'tr-1', ts: 1798175000, protocol: 'openai', model: 'gemini-4-neon', effort: 'high',
                  stream: false, status: 'ok', duration_ms: 120, input_preview: 'Hello OpenAI Alpha',
                  full_input: 'Hello OpenAI Alpha', output_preview: 'Hi there', full_output: 'Hi there',
                  replay_path: '/v1/chat/completions',
                  replay_body: { model: 'gemini-4-neon', stream: false, reasoning_effort: 'high', messages: [{ role: 'user', content: 'Hello OpenAI Alpha' }] }
                },
                {
                  id: 'tr-2', ts: 1798175005, protocol: 'anthropic', model: 'gemini-4-carbon', effort: 'medium',
                  stream: false, status: 'error', duration_ms: 85, input_preview: 'Anthropic Beta Prompt',
                  full_input: 'Anthropic Beta Prompt', error: 'Upstream timeout',
                  replay_path: '/v1/messages',
                  replay_body: {
                    model: 'gemini-4-carbon', max_tokens: 512, stream: false,
                    system: [{ type: 'text', text: 'Be brief' }, { type: 'text', text: 'Use Chinese' }],
                    messages: [{ role: 'user', content: 'Anthropic Beta Prompt' }]
                  }
                },
                {
                  id: 'tr-3', ts: 1798175010, protocol: 'openai', model: 'gemini-4-helium', effort: 'low',
                  stream: false, status: 'ok', duration_ms: 60, input_preview: 'Truncated Gamma',
                  full_input: 'Truncated Gamma', output_preview: 'Gamma OK', full_output: 'Gamma OK',
                  replay_truncated: true,
                  replay_body: { model: 'gemini-4-helium', stream: false, messages: [{ role: 'user', content: 'Truncated...[truncated 10 chars]' }] }
                }
              ];
            }""")
            page.click("button.nav-btn:has-text('请求流水')")
            page.wait_for_function("document.getElementById('traceFilterStats').textContent.includes('3 / 3')", timeout=5000)

            # Filter by protocol=anthropic
            page.select_option("#traceFilterProto", "anthropic")
            assert "1 / 3" in (page.text_content("#traceFilterStats") or "")
            # Reset
            page.click("#traceFilterResetBtn")
            assert "3 / 3" in (page.text_content("#traceFilterStats") or "")
            # Filter by status=error + keyword
            page.select_option("#traceFilterStatus", "error")
            page.fill("#traceFilterQuery", "Beta")
            assert "1 / 3" in (page.text_content("#traceFilterStats") or "")
            page.click("#traceFilterResetBtn")

            # Click row-level replay on first trace
            page.locator("[data-testid='trace-replay-row-btn']").first.click()
            page.wait_for_selector("#traceReplayResultBox", state="visible", timeout=5000)
            replay_title = page.text_content("#traceReplayResultTitle") or ""
            assert "重放成功" in replay_title and "HTTP 200" in replay_title, f"AC5 replay title mismatch: {replay_title}"
            replays = page.evaluate("window.__REPLAY_REQUESTS__")
            assert len(replays) >= 1 and replays[-1]["path"] == "/v1/chat/completions" and replays[-1]["api_key"] == secret, (
                f"AC5 replay request mismatch: {replays}"
            )

            # RV389-R1: Truncated trace disables direct replay button
            assert page.locator("[data-testid='trace-replay-row-btn']").nth(2).is_disabled(), "Truncated trace must disable blind replay button"

            # Screenshot of Traces & Replay result
            page.screenshot(path=str(EVIDENCE_DIR / "ui_traces_replay.png"), full_page=False)

            # RV389-R1: Seed prior Playground history & session, then click "带入 Playground" on Anthropic array-system trace (tr-2)
            page.evaluate("pgHistory = [{ role: 'user', content: 'stale old msg' }]; document.getElementById('pgSession').value = 'old_sess_123';")
            page.select_option("#traceFilterProto", "anthropic")
            page.locator("[data-testid='trace-to-pg-row-btn']").first.click()
            page.wait_for_selector("#tab-playground.active", timeout=5000)
            assert page.input_value("#pgProto") == "anthropic"
            assert page.input_value("#pgModel") == "gemini-4-carbon"
            assert page.input_value("#pgThinking") == "medium"
            assert page.input_value("#pgSystem") == "Be brief\nUse Chinese"
            assert page.input_value("#pgInput") == "Anthropic Beta Prompt"
            assert page.evaluate("pgHistory.length") == 0, "Playground history must be reset on trace handoff"
            assert page.input_value("#pgSession") != "old_sess_123", "Playground session ID must be refreshed on trace handoff"

            # RV393-R2: In-flight Playground request (both sync and stream) must NOT contaminate new session after loadTraceIntoPlayground
            inflight_ok = page.evaluate("""async () => {
              const origInvoke = window.__TAURI__.core.invoke;
              const resolvers = [];
              const sentPayloads = [];
              window.__TAURI__.core.invoke = (cmd, payload) => {
                if (cmd === 'gateway_http' && payload?.args?.path === '/v1/chat/completions') {
                  sentPayloads.push(JSON.parse(payload.args.body));
                  return new Promise(resolve => {
                    resolvers.push(() => resolve({
                      status: 200, ok: true, duration_ms: 15,
                      body: JSON.stringify({ choices: [{ message: { content: 'STALE_SYNC_REPLY' } }] })
                    }));
                  });
                }
                if (cmd === 'gateway_http_stream' && payload?.args?.path === '/v1/chat/completions') {
                  sentPayloads.push(JSON.parse(payload.args.body));
                  return new Promise(resolve => {
                    resolvers.push(() => resolve({
                      status: 200, ok: true, duration_ms: 20,
                      body: 'data: {"choices":[{"delta":{"content":"STALE_STREAM_REPLY"}}]}\\n\\ndata: [DONE]\\n'
                    }));
                  });
                }
                return origInvoke(cmd, payload);
              };
              try {
                // 1) Start in-flight sync request
                document.getElementById('pgProto').value = 'openai';
                document.getElementById('pgStream').checked = false;
                document.getElementById('pgInput').value = 'old sync question';
                const p1 = sendPlayground();
                await new Promise(r => setTimeout(r, 20));
                // Load trace while p1 is still in flight
                loadTraceIntoPlayground('tr-2');
                const btnEnabledAfterLoad = !document.getElementById('pgSendBtn').disabled;
                // Now resolve stale sync response
                if (resolvers[0]) resolvers[0]();
                await p1;
                const syncClean = pgHistory.length === 0 && !document.getElementById('chatBox').textContent.includes('STALE_SYNC_REPLY');

                // 2) Start in-flight stream request
                document.getElementById('pgProto').value = 'openai';
                document.getElementById('pgStream').checked = true;
                document.getElementById('pgInput').value = 'old stream question';
                const p2 = sendPlayground();
                await new Promise(r => setTimeout(r, 20));
                loadTraceIntoPlayground('tr-2');
                if (resolvers[1]) resolvers[1]();
                await p2;
                const streamClean = pgHistory.length === 0 && !document.getElementById('chatBox').textContent.includes('STALE_STREAM_REPLY');

                return { btnEnabledAfterLoad, syncClean, streamClean };
              } finally {
                window.__TAURI__.core.invoke = origInvoke;
              }
            }""")
            assert all(inflight_ok.values()), f"RV393-R2 in-flight Playground isolation failed: {inflight_ok}"
            print("[PASS] UI-AC5 Traces filter, replay, Playground handoff, in-flight isolation & screenshot")

            assert len(console_errors) == 0, f"Unexpected page errors: {console_errors}"
            browser.close()
            cdp_browser.close()
    finally:
        if gw_open:
            gw_open.stop()
        if gw_auth:
            gw_auth.stop()
        ui_srv.shutdown()


if __name__ == "__main__":
    run_all()
    print("ALL UI E2E TESTS PASSED!")
