import base64
import hashlib
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer, SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO_ROOT = Path(__file__).resolve().parents[2]
TT186_BIN = REPO_ROOT / "target" / "tt186" / "debug" / "gemini-bridge.exe"
UI_DIR = REPO_ROOT / "harness" / "ui"
PROTO_DIR = REPO_ROOT / "docs" / "prototypes" / "Feat_261225_5"
EVIDENCE_DIR = REPO_ROOT / "docs" / "feat" / "evidence" / "Feat_261225_5"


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
                accept = base64.b64encode(
                    hashlib.sha1((ws_key.strip() + ws_guid).encode("ascii")).digest()
                ).decode("ascii")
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
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def start_static_server(directory: Path):
    class QuietHandler(SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(directory), **kwargs)

        def log_message(self, format, *args):
            pass

    srv = HTTPServer(("127.0.0.1", 0), QuietHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


class RunningGateway:
    def __init__(self, api_key: str):
        if not TT186_BIN.exists():
            raise FileNotFoundError(f"Expected isolated binary at {TT186_BIN}")
        self.temp_dir = tempfile.TemporaryDirectory(prefix="tt186-ui-")
        self.home = Path(self.temp_dir.name)
        self.port = pick_free_port()
        self.mock_cdp = start_mock_cdp()
        self.cdp_port = self.mock_cdp.server_address[1]
        self.api_key = api_key
        env = os.environ.copy()
        env["GEMINI_BRIDGE_PERMISSION_RULES_PATH"] = str(self.home / "permission-rules.json")
        env["GEMINI_BRIDGE_PERMISSION_AUDIT_PATH"] = str(self.home / "permission-audit.json")
        env["GEMINI_BRIDGE_ACCOUNTS_PATH"] = str(self.home / "accounts.json")
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        self.proc = subprocess.Popen(
            [
                str(TT186_BIN),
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
            try:
                self.proc.kill()
            except Exception:
                pass
        try:
            self.mock_cdp.shutdown()
        except Exception:
            pass
        self.temp_dir.cleanup()


def run_ui_blind_tests():
    EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
    api_key = "tt186-ui-secret"
    gw = RunningGateway(api_key=api_key)
    ui_srv = start_static_server(UI_DIR)
    proto_srv = start_static_server(PROTO_DIR)
    ui_port = ui_srv.server_address[1]
    proto_port = proto_srv.server_address[1]

    sse_stop = threading.Event()
    sse_thread = None
    sse_queue = []
    sse_lock = threading.Lock()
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
                with urllib.request.urlopen(req, timeout=30) as resp:
                    with sse_lock:
                        sse_queue.append(("gateway-event-status", {"state": "connected", "attempt": 1, "detail": "ok"}))
                    ev_name, ev_id, data_lines = "message", None, []
                    for raw in resp:
                        if sse_stop.is_set():
                            break
                        line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                        if not line:
                            if data_lines:
                                with sse_lock:
                                    sse_queue.append(("gateway-event", {"id": ev_id, "event": ev_name, "data": "\n".join(data_lines)}))
                                ev_name, ev_id, data_lines = "message", None, []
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
                        sse_queue.append(("gateway-event-status", {"state": "unauthorized", "attempt": 1, "detail": "HTTP 401"}))
            except Exception as exc:
                if not sse_stop.is_set():
                    with sse_lock:
                        sse_queue.append(("gateway-event-status", {"state": "reconnecting", "attempt": 1, "detail": str(exc)}))

        sse_thread = threading.Thread(target=worker, daemon=True)
        sse_thread.start()

    def trigger_sim_async(kind, title, summary, timeout_secs=45):
        box = {}
        def _do():
            box["resp"] = proxy_http({
                "port": gw.port, "method": "POST", "path": "/api/permissions/simulate",
                "api_key": api_key,
                "body": json.dumps({"kind": kind, "title": title, "summary": summary, "timeout_secs": timeout_secs}),
            })
        th = threading.Thread(target=_do, daemon=True)
        th.start()
        return th, box

    failures = []
    def check(label, cond, msg=""):
        if cond:
            print(f"[PASS] {label}", flush=True)
        else:
            print(f"[FAIL] {label}: {msg}", flush=True)
            failures.append(f"{label}: {msg}")

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)

            # Part A: Standalone Prototype check
            proto = browser.new_page(viewport={"width": 1280, "height": 840})
            proto_errs = []
            proto.on("pageerror", lambda e: proto_errs.append(str(e)))
            proto.goto(f"http://127.0.0.1:{proto_port}/index.html", wait_until="domcontentloaded")
            proto.wait_for_selector("#workspaceRoot .pending-item", timeout=5000)
            proto.click("#btnPlanB")
            proto.wait_for_selector(".split-b", timeout=3000)
            proto.click("#btnPlanA")
            proto.click("text=预览跨页弹窗")
            proto.wait_for_selector("#floatModal.show", timeout=3000)
            proto.set_viewport_size({"width": 960, "height": 540})
            proto_overflow = proto.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth + 2")
            check("Prototype Plan A/B + modal + 960x540 no overflow", (not proto_overflow) and (not proto_errs), f"overflow={proto_overflow}, errs={proto_errs}")
            proto.close()

            # Part B: Formal UI harness/ui/index.html
            page = browser.new_page(viewport={"width": 1280, "height": 840})
            page_errors = []
            page.on("pageerror", lambda e: page_errors.append(str(e)))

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
                    return json.dumps({
                        "default_binary": "gemini-bridge.exe",
                        "default_workdir": str(REPO_ROOT),
                        "gateway_running": True,
                        "gateway_pid": gw.proc.pid,
                        "gateway_port": gw.port,
                    })
                if cmd == "gateway_status":
                    return json.dumps({"running": True, "pid": gw.proc.pid, "port": gw.port})
                if cmd == "get_gateway_logs":
                    return json.dumps([])
                if cmd == "inspect_client_configs":
                    return json.dumps({
                        "pi": {"installed": False, "model_count": 0, "models_json_path": "", "model_ids": []},
                        "claude": {"installed": False, "settings_json_path": ""},
                    })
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
            }}, 60);
            """
            page.add_init_script(init_script)
            page.goto(f"http://127.0.0.1:{ui_port}/index.html", wait_until="domcontentloaded")

            # 1) SSE connected + all §2.2 controls
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=10000)
            required_ids = [
                "navPermissionsBtn", "navPermPendingCount", "tab-permissions", "permSseBadge",
                "permTimeoutInput", "permTimeoutAction", "permSaveConfigBtn", "permNotifyToggle",
                "permSimFolderBtn", "permSimCmdBtn", "permPendingList", "permFloatModal",
                "permSubtabAuditBtn", "permSubtabRulesBtn", "auditFilterDecision", "auditFilterKind",
                "auditFilterSource", "auditFilterQuery", "auditFilterResetBtn", "auditClearBtn",
                "auditTableBody", "ruleFormName", "ruleFormKind", "ruleFormPath", "ruleFormCmd",
                "ruleFormAction", "ruleFormPriority", "ruleFormReason", "ruleFormSaveBtn",
                "ruleFormCancelBtn", "rulesTableBody",
            ]
            missing_ids = [cid for cid in required_ids if page.locator(f"#{cid}").count() == 0]
            check("§2.2 all 31 required control IDs present", len(missing_ids) == 0, f"missing={missing_ids}")

            # 2) Multi-pending floating modal on Overview + notification + viewport bounds check
            th1, _ = trigger_sim_async("connect_folders", "关联文件夹A", r"允许访问以下文件夹： • E:\TT186\DirA", 45)
            page.wait_for_selector("#permFloatModal.show", timeout=6000)
            th2, _ = trigger_sim_async("run_command", "执行命令B", "npm test -- --watch=false", 45)
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=6000)
            check("Floating modal pops up on Overview with 2 pending items and notification triggered", len(notify_calls) >= 2, f"notify_calls={len(notify_calls)}")
            modal_box = page.locator("#permFloatModal").bounding_box()
            check("Floating modal fits within 1280x840 viewport", modal_box is not None and modal_box["x"] >= 0 and modal_box["y"] >= 0 and (modal_box["x"] + modal_box["width"]) <= 1282 and (modal_box["y"] + modal_box["height"]) <= 842, f"box={modal_box}")
            page.screenshot(path=str(EVIDENCE_DIR / "tt186_float_modal_multi.png"))

            # Direct skip on floating modal
            skipped_title = "关联文件夹A" if "关联文件夹A" in (page.text_content("#permFloatModal") or "") else "执行命令B"
            approved_title = "执行命令B" if skipped_title == "关联文件夹A" else "关联文件夹A"
            page.locator("#permFloatModal button", has_text="跳过").first.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '1'", timeout=6000)
            check("Floating modal direct skip resolves 1st item", True)

            goto_btn = page.locator("#permFloatModal button", has_text="审批中心").first
            if goto_btn.count() > 0:
                goto_btn.click()
            else:
                page.click("#navPermissionsBtn")
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=5000)
            page.click("[data-testid='perm-allow-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            th1.join(timeout=5)
            th2.join(timeout=5)
            check("Approve remaining pending item clears queue", True)

            # 3) Built-in UI offline simulate buttons (#permSimFolderBtn & #permSimCmdBtn)
            page.click("#permSimCmdBtn")
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=6000)
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            check("#permSimCmdBtn triggers real pending card and skip closes loop", True)

            # 4) Notification toggle off + reload persistence
            before_notify = len(notify_calls)
            page.uncheck("#permNotifyToggle")
            th3, _ = trigger_sim_async("run_command", "静音通知测试", "echo quiet-notify", 30)
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=6000)
            page.wait_for_timeout(300)
            check("Disabling #permNotifyToggle suppresses notify_permission_request", len(notify_calls) == before_notify, f"before={before_notify}, after={len(notify_calls)}")
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            th3.join(timeout=5)

            page.reload(wait_until="domcontentloaded")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=10000)
            page.click("#navPermissionsBtn")
            check("#permNotifyToggle persists in localStorage across reload", not page.is_checked("#permNotifyToggle"))

            # 5) Config save & invalid 3s rejection
            page.fill("#permTimeoutInput", "15")
            page.select_option("#permTimeoutAction", "block")
            page.click("#permSaveConfigBtn")
            page.wait_for_timeout(400)
            cfg = json.loads(proxy_http({"port": gw.port, "method": "GET", "path": "/api/permissions", "api_key": api_key})["body"])
            check("Timeout config UI saves 15s + block", cfg.get("project_timeout_secs") == 15 and cfg.get("timeout_action") == "block", f"cfg={cfg}")

            page.fill("#permTimeoutInput", "3")
            page.click("#permSaveConfigBtn")
            page.wait_for_timeout(400)
            cfg2 = json.loads(proxy_http({"port": gw.port, "method": "GET", "path": "/api/permissions", "api_key": api_key})["body"])
            check("Invalid timeout 3s does not overwrite backend 15s", cfg2.get("project_timeout_secs") == 15)

            # 6) Rules CRUD + verbatim path traversal error
            page.click("#permSubtabRulesBtn")
            page.fill("#ruleFormName", "TT186测试规则")
            page.select_option("#ruleFormKind", "connect_folders")
            page.fill("#ruleFormPath", r"E:\TT186Safe")
            page.select_option("#ruleFormAction", "allow")
            page.fill("#ruleFormPriority", "25")
            page.fill("#ruleFormReason", "TT186放行原因")
            page.click("#ruleFormSaveBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('TT186测试规则')", timeout=5000)
            check("Rule creation renders in #rulesTableBody", True)

            page.locator("#rulesTableBody button", has_text="编辑").first.click()
            page.fill("#ruleFormName", "TT186规则已修改")
            page.click("#ruleFormSaveBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('TT186规则已修改')", timeout=5000)
            check("Rule edit updates #rulesTableBody", True)

            toggle_btn = page.locator("#rulesTableBody button", has_text="停用").first
            if toggle_btn.count() > 0:
                toggle_btn.click()
                page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('启用')", timeout=5000)
            page.locator("#rulesTableBody button", has_text="删除").first.click()
            page.wait_for_function("!document.getElementById('rulesTableBody').textContent.includes('TT186规则已修改')", timeout=5000)
            check("Rule toggle and delete work end-to-end", True)

            page.fill("#ruleFormName", "穿越测试")
            page.fill("#ruleFormPath", r"E:\Safe\..\Escape")
            page.click("#ruleFormSaveBtn")
            page.wait_for_selector("#ruleFormError:visible", timeout=5000)
            err_txt = page.text_content("#ruleFormError") or ""
            check("Unsafe path shows verbatim error in #ruleFormError", ".." in err_txt, f"err={err_txt}")

            # 7) Audit multi-filter, reset & clear
            page.click("#permSubtabAuditBtn")
            page.wait_for_function(f"document.getElementById('auditTableBody').textContent.includes({json.dumps(approved_title)})", timeout=5000)
            page.select_option("#auditFilterDecision", "allow")
            page.wait_for_timeout(350)
            allow_txt = page.text_content("#auditTableBody") or ""
            check("Audit filter decision=allow filters table", (approved_title in allow_txt) and (skipped_title not in allow_txt), f"body={allow_txt[:200]}")

            page.click("#auditFilterResetBtn")
            page.wait_for_function(f"document.getElementById('auditTableBody').textContent.includes({json.dumps(skipped_title)})", timeout=5000)
            check("Audit filter reset restores all rows", True)

            page.on("dialog", lambda d: d.accept())
            page.click("#auditClearBtn")
            page.wait_for_function("document.getElementById('auditFilterStats')?.textContent.startsWith('0 / 0')", timeout=5000)
            check("Audit clear empties history", True)

            # 8) SSE 401 unauthorized & reconnecting states
            page.evaluate("for (const fn of (window.__listeners['gateway-event-status'] || [])) fn({ payload: { state: 'unauthorized', attempt: 1, detail: 'HTTP 401' } });")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('401') || document.getElementById('permSseText')?.textContent.includes('鉴权')", timeout=4000)
            check("SSE badge displays 401 unauthorized state", True)
            page.evaluate("for (const fn of (window.__listeners['gateway-event-status'] || [])) fn({ payload: { state: 'connected', attempt: 1, detail: 'ok' } });")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=4000)

            # 9) High-DPI / narrow viewports (960x540 & 960x480)
            for vw, vh in ((960, 540), (960, 480)):
                page.set_viewport_size({"width": vw, "height": vh})
                page.wait_for_timeout(150)
                ov = page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth + 2")
                check(f"No horizontal overflow at {vw}x{vh}", not ov, f"overflow={ov}")
            page.screenshot(path=str(EVIDENCE_DIR / "tt186_narrow_960x480.png"))

            check("Zero pageerror across formal UI session", len(page_errors) == 0, f"page_errors={page_errors}")
            browser.close()
    finally:
        sse_stop.set()
        ui_srv.shutdown()
        proto_srv.shutdown()
        gw.close()

    if failures:
        print("\n=== UI FAILURES ===")
        for f in failures:
            print(" -", f)
        sys.exit(1)
    print("\nTT186_BLIND_UI_E2E_ALL_PASSED")


if __name__ == "__main__":
    run_ui_blind_tests()
