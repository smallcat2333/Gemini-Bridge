import base64
import hashlib
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, SimpleHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO_ROOT = Path(__file__).resolve().parents[2]
UI_DIR = REPO_ROOT / "harness" / "ui"
PROTO_DIR = REPO_ROOT / "docs" / "prototypes" / "Feat_261225_5"
EVIDENCE_DIR = REPO_ROOT / "docs" / "feat" / "evidence" / "Feat_261225_5"
WORKTREE_ROOT = REPO_ROOT.parents[1]


def find_gateway_bin() -> Path:
    candidates = [
        REPO_ROOT / "target" / "tt177" / "debug" / "gemini-bridge.exe",
        WORKTREE_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "release" / "gemini-bridge.exe",
    ]
    existing = [c for c in candidates if c.exists()]
    if existing:
        existing.sort(key=lambda p: p.stat().st_mtime, reverse=True)
        return existing[0]
    raise FileNotFoundError(f"gemini-bridge.exe not found in {candidates}")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start_mock_cdp():
    ws_guid = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def do_GET(self):
            port = self.server.server_address[1]
            ws_key = self.headers.get("Sec-WebSocket-Key")
            if ws_key:
                accept = base64.b64encode(hashlib.sha1((ws_key.strip() + ws_guid).encode("ascii")).digest()).decode("ascii")
                resp = (
                    "HTTP/1.1 101 Switching Protocols\r\n"
                    "Upgrade: websocket\r\n"
                    "Connection: Upgrade\r\n"
                    f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
                )
                self.connection.sendall(resp.encode("ascii"))
                self.close_connection = True
                try:
                    self.connection.settimeout(30)
                    while self.connection.recv(1024):
                        pass
                except Exception:
                    pass
                return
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

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    srv.daemon_threads = True
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv


def start_static_server(directory: Path):
    class QuietHandler(SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(directory), **kwargs)

        def log_message(self, format, *args):
            pass

    srv = HTTPServer(("127.0.0.1", 0), QuietHandler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv


class RunningGateway:
    def __init__(self, api_key: str):
        self.temp_dir = tempfile.TemporaryDirectory(prefix="gb-feat5-ui-")
        self.home = Path(self.temp_dir.name)
        self.port = pick_free_port()
        self.mock_cdp = start_mock_cdp()
        self.cdp_port = self.mock_cdp.server_address[1]
        self.api_key = api_key
        bin_path = find_gateway_bin()
        env = os.environ.copy()
        env["GEMINI_BRIDGE_PERMISSION_RULES_PATH"] = str(self.home / "permission-rules.json")
        env["GEMINI_BRIDGE_PERMISSION_AUDIT_PATH"] = str(self.home / "permission-audit.json")
        env["GEMINI_BRIDGE_ACCOUNTS_PATH"] = str(self.home / "accounts.json")
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        self.proc = subprocess.Popen(
            [
                str(bin_path),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
                "--cdp-port",
                str(self.cdp_port),
                "--headless",
                "--no-magpie-usage",
                "--permission-mode",
                "project",
                "--api-key",
                api_key,
            ],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            creationflags=creationflags,
        )
        deadline = time.time() + 12
        while time.time() < deadline:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/health", timeout=1) as r:
                    if r.status == 200:
                        return
            except Exception:
                time.sleep(0.1)
        raise RuntimeError("Gateway did not become healthy in time")

    def close(self):
        try:
            self.proc.terminate()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()
        try:
            self.mock_cdp.shutdown()
        except Exception:
            pass
        self.temp_dir.cleanup()


def test_prototype_and_formal_ui():
    EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
    api_key = "ui-e2e-secret-5"
    gw = RunningGateway(api_key=api_key)
    ui_srv = start_static_server(UI_DIR)
    proto_srv = start_static_server(PROTO_DIR)
    ui_port = ui_srv.server_address[1]
    proto_port = proto_srv.server_address[1]
    sse_stop = threading.Event()
    sse_thread = None

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)

            # 1) Verify standalone interactive prototype (desktop + narrow viewport)
            proto_page = browser.new_page(viewport={"width": 1280, "height": 840})
            proto_errors = []
            proto_page.on("pageerror", lambda err: proto_errors.append(str(err)))
            proto_page.goto(f"http://127.0.0.1:{proto_port}/index.html", wait_until="domcontentloaded")
            proto_page.wait_for_selector("#workspaceRoot .pending-item")
            # Switch between Plan A and Plan B
            proto_page.click("#btnPlanB")
            proto_page.wait_for_selector(".split-b")
            proto_page.click("#btnPlanA")
            proto_page.click("text=预览跨页弹窗")
            proto_page.wait_for_selector("#floatModal.show")
            proto_page.screenshot(path=str(EVIDENCE_DIR / "prototype_plan_a.png"))
            # Check narrow viewport no horizontal overflow on body
            proto_page.set_viewport_size({"width": 960, "height": 540})
            overflow = proto_page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth + 2")
            assert not overflow, "Prototype must not overflow horizontally at 960x540"
            assert not proto_errors, f"Prototype pageerrors: {proto_errors}"
            proto_page.close()

            # 2) Verify formal harness/ui/index.html bridged to real gemini-bridge gateway
            page = browser.new_page(viewport={"width": 1280, "height": 840})
            page_errors = []
            page.on("pageerror", lambda err: page_errors.append(str(err)))
            notify_calls = []

            def proxy_http(args):
                url = f"http://127.0.0.1:{args['port']}/{args['path'].lstrip('/')}"
                headers = {}
                if args.get("api_key"):
                    headers["Authorization"] = f"Bearer {args['api_key']}"
                    headers["x-api-key"] = args["api_key"]
                data = None
                if args.get("body") is not None:
                    headers["Content-Type"] = "application/json"
                    data = args["body"].encode("utf-8")
                req = urllib.request.Request(url, data=data, headers=headers, method=args["method"])
                t0 = time.time()
                try:
                    with urllib.request.urlopen(req, timeout=10) as resp:
                        body = resp.read().decode("utf-8", errors="replace")
                        return {"status": resp.status, "ok": 200 <= resp.status < 300, "duration_ms": int((time.time() - t0) * 1000), "body": body}
                except urllib.error.HTTPError as err:
                    body = err.read().decode("utf-8", errors="replace")
                    return {"status": err.code, "ok": False, "duration_ms": int((time.time() - t0) * 1000), "body": body}

            sse_queue = []
            sse_lock = threading.Lock()

            def start_sse_bridge(port, key):
                nonlocal sse_thread
                sse_stop.set()
                if sse_thread and sse_thread.is_alive():
                    sse_thread.join(timeout=1.5)
                sse_stop.clear()

                def worker():
                    url = f"http://127.0.0.1:{port}/api/events"
                    headers = {"Accept": "text/event-stream"}
                    if key:
                        headers["Authorization"] = f"Bearer {key}"
                        headers["x-api-key"] = key
                    req = urllib.request.Request(url, headers=headers)
                    try:
                        with urllib.request.urlopen(req, timeout=20) as resp:
                            with sse_lock:
                                sse_queue.append(("gateway-event-status", {"state": "connected", "attempt": 1, "detail": "ok"}))
                            ev_name = "message"
                            ev_id = None
                            data_lines = []
                            for raw in resp:
                                if sse_stop.is_set():
                                    break
                                line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                                if not line:
                                    if data_lines:
                                        with sse_lock:
                                            sse_queue.append(("gateway-event", {"id": ev_id, "event": ev_name, "data": "\n".join(data_lines)}))
                                        ev_name = "message"
                                        data_lines = []
                                    continue
                                if line.startswith(":"):
                                    continue
                                if line.startswith("event:"):
                                    ev_name = line.split(":", 1)[1].strip()
                                elif line.startswith("id:"):
                                    ev_id = line.split(":", 1)[1].strip()
                                elif line.startswith("data:"):
                                    data_lines.append(line.split(":", 1)[1].lstrip(" "))
                    except urllib.error.HTTPError as err:
                        if err.code == 401:
                            with sse_lock:
                                sse_queue.append(("gateway-event-status", {"state": "unauthorized", "attempt": 1, "detail": "401"}))
                    except Exception:
                        pass

                sse_thread = threading.Thread(target=worker, daemon=True)
                sse_thread.start()

            def py_invoke(cmd, payload_json):
                payload = json.loads(payload_json or "{}")
                if cmd == "gateway_http":
                    return json.dumps(proxy_http(payload["args"]))
                if cmd == "start_events_stream":
                    a = payload["args"]
                    start_sse_bridge(a["port"], a.get("api_key"))
                    return json.dumps(None)
                if cmd == "stop_events_stream":
                    sse_stop.set()
                    return json.dumps(None)
                if cmd == "notify_permission_request":
                    notify_calls.append(payload["args"])
                    return json.dumps(None)
                if cmd == "get_env_info":
                    return json.dumps({"default_binary": "gemini-bridge.exe", "default_workdir": str(REPO_ROOT), "gateway_running": True, "gateway_pid": gw.proc.pid, "gateway_port": gw.port})
                if cmd == "gateway_status":
                    return json.dumps({"running": True, "pid": gw.proc.pid, "port": gw.port})
                if cmd == "get_gateway_logs":
                    return json.dumps([])
                if cmd == "inspect_client_configs":
                    return json.dumps({"pi": {"installed": False, "model_count": 0, "models_json_path": "", "model_ids": []}, "claude": {"installed": False, "settings_json_path": ""}})
                return json.dumps(True)

            def py_poll_sse():
                with sse_lock:
                    batch = list(sse_queue)
                    sse_queue.clear()
                return json.dumps(batch)

            page.expose_function("pyInvoke", py_invoke)
            page.expose_function("pyPollSse", py_poll_sse)

            init_script = f"""
            localStorage.setItem('gb_cfg_gwPort', '{gw.port}');
            localStorage.setItem('gb_cfg_gwApiKey', '{api_key}');
            window.__listeners = {{}};
            window.__TAURI__ = {{
              core: {{
                invoke: async (cmd, payload) => JSON.parse(await window.pyInvoke(cmd, JSON.stringify(payload || {{}}))),
              }},
              event: {{
                listen: async (name, cb) => {{
                  (window.__listeners[name] = window.__listeners[name] || []).push(cb);
                  return () => {{}};
                }},
              }},
            }};
            setInterval(async () => {{
              const batch = JSON.parse(await window.pyPollSse());
              for (const [ev, payload] of batch) {{
                for (const fn of (window.__listeners[ev] || [])) fn({{ payload }});
              }}
            }}, 80);
            """
            page.add_init_script(init_script)
            page.goto(f"http://127.0.0.1:{ui_port}/index.html", wait_until="domcontentloaded")

            # Wait for real SSE connection on Overview tab
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=10000)

            # Trigger simulated pending approval while staying on Overview tab -> floating modal MUST pop up & notify_permission_request MUST be called!
            sim_resp = proxy_http({
                "port": gw.port,
                "method": "POST",
                "path": "/api/permissions/simulate",
                "api_key": api_key,
                "body": json.dumps({
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": "允许访问以下文件夹： • E:\\DemoRepo\\app",
                    "timeout_secs": 45,
                }),
            })
            assert sim_resp["ok"], sim_resp

            page.wait_for_selector("#permFloatModal.show", timeout=6000)
            assert len(notify_calls) >= 1, "notify_permission_request must be triggered on new pending approval"
            page.screenshot(path=str(EVIDENCE_DIR / "ui_floating_approval_modal.png"))

            # RV444 P2 #2: Typing reason in floating modal and clicking '前往审批中心' must preserve the draft!
            page.fill("#permFloatModalBody [data-perm-reason-input]", "浮窗原因应保留到审批中心")
            page.click("#permFloatModalBody button[data-action='goto-perm']")
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=5000)
            page.screenshot(path=str(EVIDENCE_DIR / "ui_permissions_pending.png"))

            card_id = page.get_attribute("[data-testid='perm-pending-card']", "data-perm-id")
            from_float = page.input_value(f"#perm-reason-{card_id}")
            assert from_float == "浮窗原因应保留到审批中心", f"Float modal reason draft was lost after goto-perm: {from_float}"

            # Update reason and verify RV438 P2 #1: arriving 2nd pending card preserves draft reason!
            page.fill(f"#perm-reason-{card_id}", "E2E 人工放行并沉淀规则")
            sim_resp_2 = proxy_http({
                "port": gw.port,
                "method": "POST",
                "path": "/api/permissions/simulate",
                "api_key": api_key,
                "body": json.dumps({
                    "kind": "run_command",
                    "title": "命令执行",
                    "summary": "cargo --version",
                    "timeout_secs": 45,
                }),
            })
            assert sim_resp_2["ok"], sim_resp_2
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 2", timeout=5000)
            preserved = page.input_value(f"#perm-reason-{card_id}")
            assert preserved == "E2E 人工放行并沉淀规则", f"Draft reason was wiped on new card: {preserved}"

            # Approve card 1 with save_rule and skip card 2
            page.click(f"[data-perm-id='{card_id}'] [data-testid='perm-allow-rule-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 1", timeout=5000)
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=5000)

            # Verify audit table shows the manual approval reason & RV438 P2 #2: clear works while filtered!
            page.wait_for_function("document.getElementById('auditTableBody').textContent.includes('E2E 人工放行并沉淀规则')", timeout=5000)
            page.select_option("#auditFilterSource", "manual")
            page.select_option("#auditFilterDecision", "allow")
            page.wait_for_function("document.getElementById('auditFilterStats').textContent.startsWith('1 /')", timeout=5000)
            page.screenshot(path=str(EVIDENCE_DIR / "ui_permissions_audit.png"))

            # Switch to Rules subtab -> verify auto-saved rule exists, zero inline onclick (P1 #5), and test path traversal error
            page.click("#permSubtabRulesBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('E:\\\\DemoRepo\\\\app')", timeout=5000)
            inline_onclicks = page.evaluate("document.querySelectorAll('#rulesTableBody [onclick], #permPendingList [onclick], #permFloatModalBody [onclick]').length")
            assert inline_onclicks == 0, f"Found unsafe inline onclick handlers: {inline_onclicks}"
            page.fill("#ruleFormName", "非法路径测试")
            page.fill("#ruleFormPath", "E:\\DemoRepo\\..\\Secret")
            page.click("#ruleFormSaveBtn")
            page.wait_for_selector("#ruleFormError:visible", timeout=5000)
            err_txt = page.text_content("#ruleFormError")
            assert ".." in err_txt, f"Expected verbatim path traversal error, got: {err_txt}"
            page.screenshot(path=str(EVIDENCE_DIR / "ui_permissions_rules.png"))

            # Switch back to filtered Audit subtab and clear -> table & stats MUST reset immediately to 0 / 0!
            page.click("#permSubtabAuditBtn")
            page.click("#auditClearBtn")
            page.wait_for_function("document.getElementById('auditFilterStats').textContent.startsWith('0 / 0')", timeout=5000)
            cleared_body = page.text_content("#auditTableBody") or ""
            assert "E2E 人工放行并沉淀规则" not in cleared_body, f"Stale filtered audit remained after clear: {cleared_body}"

            # Narrow viewport check (960x540)
            page.set_viewport_size({"width": 960, "height": 540})
            page.wait_for_timeout(150)
            assert not page_errors, f"Harness UI pageerrors: {page_errors}"
            browser.close()
            print("PLAYWRIGHT_UI_E2E_ALL_PASSED")
    finally:
        sse_stop.set()
        ui_srv.shutdown()
        proto_srv.shutdown()
        gw.close()


if __name__ == "__main__":
    test_prototype_and_formal_ui()
