import base64
import hashlib
import json
import os
import shutil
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
TT192_BIN = REPO_ROOT / "target" / "tt192" / "debug" / "gemini-bridge.exe"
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
        if not TT192_BIN.exists():
            raise FileNotFoundError(f"Expected isolated TT192 binary at {TT192_BIN}")
        self.temp_dir = tempfile.TemporaryDirectory(prefix="tt192-ui-")
        self.home = Path(self.temp_dir.name)
        self.port = pick_free_port()
        self.mock_cdp = start_mock_cdp()
        self.cdp_port = self.mock_cdp.server_address[1]
        self.api_key = api_key
        env = os.environ.copy()
        env["GEMINI_BRIDGE_PERMISSION_RULES_PATH"] = str(self.home / "permission-rules.json")
        env["GEMINI_BRIDGE_PERMISSION_AUDIT_PATH"] = str(self.home / "permission-audit.json")
        env["GEMINI_BRIDGE_ACCOUNTS_PATH"] = str(self.home / "accounts.json")
        local_bin = self.home / "gemini-bridge.exe"
        shutil.copy2(TT192_BIN, local_bin)
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        self.proc = subprocess.Popen(
            [
                str(local_bin),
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
    api_key = "tt192-ui-secret"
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
                "port": gw.port,
                "method": "POST",
                "path": "/api/permissions/simulate",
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
            check(
                "Prototype Plan A/B + modal + 960x540 no overflow",
                (not proto_overflow) and (not proto_errs),
                f"overflow={proto_overflow}, errs={proto_errs}",
            )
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

            # 1) SSE connected + all §2.2 controls + #permPill present
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=10000)
            required_ids = [
                "navPermissionsBtn", "navPermPendingCount", "tab-permissions", "permSseBadge",
                "permTimeoutInput", "permTimeoutAction", "permSaveConfigBtn", "permNotifyToggle",
                "permSimFolderBtn", "permSimCmdBtn", "permPendingList", "permFloatModal",
                "permSubtabAuditBtn", "permSubtabRulesBtn", "auditFilterDecision", "auditFilterKind",
                "auditFilterSource", "auditFilterQuery", "auditFilterResetBtn", "auditClearBtn",
                "auditTableBody", "ruleFormName", "ruleFormKind", "ruleFormPath", "ruleFormCmd",
                "ruleFormAction", "ruleFormPriority", "ruleFormReason", "ruleFormSaveBtn",
                "ruleFormCancelBtn", "rulesTableBody", "permPill",
            ]
            missing_ids = [cid for cid in required_ids if page.locator(f"#{cid}").count() == 0]
            check("§2.1/§2.2 all 32 required control IDs present", len(missing_ids) == 0, f"missing={missing_ids}")

            required_testids = [
                "nav-permissions-btn", "tab-permissions", "perm-sse-badge", "perm-notify-toggle",
                "perm-pending-list", "perm-float-modal", "audit-table-body", "rules-table-body",
            ]
            missing_tids = [tid for tid in required_testids if page.locator(f"[data-testid='{tid}']").count() == 0]
            check("§2.2 all 8 required data-testid attributes present", len(missing_tids) == 0, f"missing={missing_tids}")

            # 2) Floating modal pops up on Overview + draft preservation + §1.3 AC5 / §2.1 #3 button & multi-switch contract
            th1, _ = trigger_sim_async("connect_folders", "关联文件夹A", r"允许访问以下文件夹： • E:\TT192\DirA", 55)
            page.wait_for_selector("#permFloatModal.show", timeout=6000)

            modal_input = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first
            draft_text = "浮窗草稿防刷新丢失核验"
            modal_input.type(draft_text)
            page.wait_for_timeout(1300)
            check(
                "Floating modal preserves user reason draft across countdown ticks",
                modal_input.input_value() == draft_text,
                f"expected={draft_text!r}, actual={modal_input.input_value()!r}",
            )

            # Trigger 2nd pending item with shorter timeout (25s < 55s) to also verify expiry-ascending ordering & multi-item modal contract
            th2, _ = trigger_sim_async("run_command", "执行命令B", "git status --short", 25)
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=6000)
            page.wait_for_timeout(300)

            check("Floating modal triggers system notification for pending items", len(notify_calls) >= 2, f"notify_calls={len(notify_calls)}")

            float_btns = [t.strip() for t in page.locator("#permFloatModal button").all_inner_texts()]
            has_float_save_rule = any(("规则" in b) for b in float_btns) or (
                page.locator("#permFloatModal [data-remember='true']").count() > 0
            )
            check(
                "AC5 & §2.1 #3 & §2.2: #permFloatModal provides '允许并加入规则 / 记住规则' action button",
                has_float_save_rule,
                f"actual #permFloatModal buttons={float_btns} (missing allow+save_rule button)",
            )

            has_float_multi_switch = any(
                any(k in b for k in ("上一", "下一", "切换", "<", ">", "←", "→", "‹", "›"))
                for b in float_btns
            ) or (page.locator("#permFloatModal [data-action*='prev'], #permFloatModal [data-action*='next'], #permFloatModal [data-action*='switch']").count() > 0)
            check(
                "§2.1 #3: #permFloatModal supports multi-item switching when >=2 pending requests exist",
                has_float_multi_switch,
                f"actual #permFloatModal buttons={float_btns} (only static count shown, no switch control)",
            )

            modal_box = page.locator("#permFloatModal").bounding_box()
            check(
                "Floating modal fits within 1280x840 viewport",
                modal_box is not None and modal_box["x"] >= 0 and modal_box["y"] >= 0 and (modal_box["x"] + modal_box["width"]) <= 1282 and (modal_box["y"] + modal_box["height"]) <= 842,
                f"box={modal_box}",
            )
            page.screenshot(path=str(EVIDENCE_DIR / "tt192_float_modal_multi.png"))

            # Direct skip on floating modal resolves displayed item (执行命令B), restoring 关联文件夹A + its preserved draft!
            skipped_title = "执行命令B" if "执行命令B" in (page.text_content("#permFloatModal") or "") else "关联文件夹A"
            approved_title = "关联文件夹A" if skipped_title == "执行命令B" else "执行命令B"
            page.locator("#permFloatModal button", has_text="跳过").first.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '1'", timeout=6000)
            page.wait_for_timeout(250)
            check(
                "Floating modal restores 1st item's preserved reason draft after 2nd item resolves",
                modal_input.input_value() == draft_text,
                f"expected={draft_text!r}, actual={modal_input.input_value()!r}",
            )

            # 3) Click top bar #permPill to navigate directly to Permissions tab (§2.1 requirement)
            page.click("#permPill")
            page.wait_for_function("document.getElementById('tab-permissions')?.classList.contains('active') || getComputedStyle(document.getElementById('tab-permissions')).display !== 'none'", timeout=4000)
            check("Top bar #permPill navigates directly to #tab-permissions", True)

            # Workbench pending card shares & preserves the typed draft across countdown tick, then submits with '允许并加规则'
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=5000)
            card_input = page.locator("[data-testid='perm-pending-card'] input[type='text'], [data-testid='perm-pending-card'] input:not([type]), [data-testid='perm-pending-card'] textarea").first
            page.wait_for_timeout(1200)
            check(
                "Workbench pending card syncs & preserves floating-modal reason draft across countdown tick",
                card_input.input_value() == draft_text,
                f"actual={card_input.input_value()!r}",
            )

            save_rule_btn = page.locator("[data-testid='perm-pending-card'] button", has_text="规则").first
            save_rule_btn.click()
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            th1.join(timeout=5)
            th2.join(timeout=5)
            check("Workbench '允许并加规则' button resolves pending item and persists rule", True)

            rules_resp = json.loads(proxy_http({"port": gw.port, "method": "GET", "path": "/api/permissions/rules", "api_key": api_key})["body"])
            check("UI '允许并加规则' persisted rule to backend", len(rules_resp.get("rules", [])) >= 1, f"rules={rules_resp}")

            # Verify #permPendingList expiry-ascending sort order (20s item before 60s item per §2.1 #2)
            th_s1, _ = trigger_sim_async("run_command", "慢到期60s", "echo slow-60", 60)
            th_s2, _ = trigger_sim_async("run_command", "快到期20s", "echo fast-20", 20)
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 2", timeout=6000)
            card_heads = [el.inner_text().splitlines()[0] for el in page.locator("[data-testid='perm-pending-card']").all()]
            check(
                "§2.1 #2: #permPendingList sorts pending cards by expiry time ascending (20s before 60s)",
                len(card_heads) == 2 and ("快到期20s" in card_heads[0]) and ("慢到期60s" in card_heads[1]),
                f"card_heads={card_heads}",
            )
            while page.locator("[data-testid='perm-skip-btn']").count() > 0:
                page.locator("[data-testid='perm-skip-btn']").first.click()
                page.wait_for_timeout(250)
            th_s1.join(timeout=5)
            th_s2.join(timeout=5)

            # 4) Stale SSE event ID non-overwrite check in UI
            page.evaluate(
                """
                for (const fn of (window.__listeners['gateway-event'] || [])) {
                  fn({ payload: { id: '1', event: 'permission_mode_changed', data: JSON.stringify({ permission_mode: 'bypass', mode: 'bypass' }) } });
                }
                """
            )
            page.wait_for_timeout(250)
            pill_txt = (page.text_content("#permPill") or "").lower()
            check("Stale lower-ID SSE event does not overwrite current project mode in UI", "bypass" not in pill_txt, f"permPill={pill_txt!r}")

            # 5) Built-in UI offline simulate button (#permSimCmdBtn)
            page.click("#permSimCmdBtn")
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=6000)
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            check("#permSimCmdBtn triggers real pending card and skip closes loop", True)

            # 6) Notification toggle off + reload persistence
            before_notify = len(notify_calls)
            page.uncheck("#permNotifyToggle")
            th3, _ = trigger_sim_async("run_command", "静音通知测试", "echo quiet-notify-tt192", 30)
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

            # 7) Timeout config save & invalid 3s rejection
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

            # 8) Rules CRUD + verbatim path traversal error
            page.click("#permSubtabRulesBtn")
            page.fill("#ruleFormName", "TT192测试规则")
            page.select_option("#ruleFormKind", "connect_folders")
            page.fill("#ruleFormPath", r"E:\TT192Safe")
            page.select_option("#ruleFormAction", "allow")
            page.fill("#ruleFormPriority", "25")
            page.fill("#ruleFormReason", "TT192放行原因")
            page.click("#ruleFormSaveBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('TT192测试规则')", timeout=5000)
            check("Rule creation renders in #rulesTableBody", True)

            row_loc = page.locator("#rulesTableBody tr", has_text="TT192测试规则").first
            row_loc.locator("button", has_text="编辑").click()
            page.fill("#ruleFormName", "TT192规则已修改")
            page.click("#ruleFormSaveBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('TT192规则已修改')", timeout=5000)
            check("Rule edit updates #rulesTableBody", True)

            row_mod = page.locator("#rulesTableBody tr", has_text="TT192规则已修改").first
            toggle_btn = row_mod.locator("button", has_text="停用")
            if toggle_btn.count() > 0:
                toggle_btn.click()
                page.wait_for_timeout(300)
            row_mod = page.locator("#rulesTableBody tr", has_text="TT192规则已修改").first
            row_mod.locator("button", has_text="删除").click()
            page.wait_for_function("!document.getElementById('rulesTableBody').textContent.includes('TT192规则已修改')", timeout=5000)
            check("Rule toggle and delete work end-to-end", True)

            page.fill("#ruleFormName", "穿越测试")
            page.fill("#ruleFormPath", r"E:\Safe\..\Escape")
            page.click("#ruleFormSaveBtn")
            page.wait_for_selector("#ruleFormError:visible", timeout=5000)
            err_txt = page.text_content("#ruleFormError") or ""
            check("Unsafe path shows verbatim error in #ruleFormError", ".." in err_txt, f"err={err_txt}")

            # 9) Audit multi-filter, source options contract (§2.1 #2), draft reason verification, reset & clear
            page.click("#permSubtabAuditBtn")
            src_opts = page.evaluate("Array.from(document.getElementById('auditFilterSource').options).map(o => [o.value, o.text])")
            has_cancel_source = any(("取消" in txt) or ("cancel" in val.lower()) for val, txt in src_opts)
            check(
                "§2.1 #2: #auditFilterSource includes all 5 sources (人工审批/规则命中/超时自动/模式自动/连接取消)",
                has_cancel_source,
                f"actual #auditFilterSource options={src_opts} (missing 连接取消)",
            )

            page.wait_for_function(f"document.getElementById('auditTableBody').textContent.includes({json.dumps(approved_title)})", timeout=5000)
            full_audit_txt = page.text_content("#auditTableBody") or ""
            check("Preserved floating-modal draft reason recorded in audit table", draft_text in full_audit_txt, f"audit={full_audit_txt[:250]}")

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

            # 10) SSE 401 unauthorized & reconnecting states
            page.evaluate("for (const fn of (window.__listeners['gateway-event-status'] || [])) fn({ payload: { state: 'unauthorized', attempt: 1, detail: 'HTTP 401' } });")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('401') || document.getElementById('permSseText')?.textContent.includes('鉴权')", timeout=4000)
            check("SSE badge displays 401 unauthorized state", True)
            page.evaluate("for (const fn of (window.__listeners['gateway-event-status'] || [])) fn({ payload: { state: 'connected', attempt: 1, detail: 'ok' } });")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=4000)

            # 11) High-DPI / narrow viewports (960x540 & 960x480)
            for vw, vh in ((960, 540), (960, 480)):
                page.set_viewport_size({"width": vw, "height": vh})
                page.wait_for_timeout(150)
                ov = page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth + 2")
                check(f"No horizontal overflow at {vw}x{vh}", not ov, f"overflow={ov}")
            page.screenshot(path=str(EVIDENCE_DIR / "tt192_narrow_960x480.png"))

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
    print("\nTT192_BLIND_UI_E2E_ALL_PASSED")


if __name__ == "__main__":
    run_ui_blind_tests()
