import json
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import HTTPServer, SimpleHTTPRequestHandler
from pathlib import Path

from playwright.sync_api import sync_playwright
from tt200_helpers import GatewayRunner, REPO_ROOT

UI_DIR = REPO_ROOT / "harness" / "ui"
PROTO_DIR = REPO_ROOT / "docs" / "prototypes" / "Feat_261225_5"
EVIDENCE_DIR = REPO_ROOT / "docs" / "feat" / "evidence" / "Feat_261225_5"


def start_static_server(directory: Path):
    class QuietHandler(SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(directory), **kwargs)

        def log_message(self, format, *args):
            pass

    srv = HTTPServer(("127.0.0.1", 0), QuietHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def main() -> int:
    EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
    api_key = "tt200-ui-secret"
    tmp_dir = tempfile.TemporaryDirectory(prefix="tt200-ui-")
    gw = GatewayRunner(Path(tmp_dir.name), api_key=api_key)
    ui_srv = start_static_server(UI_DIR)
    proto_srv = start_static_server(PROTO_DIR)
    ui_port = ui_srv.server_address[1]
    proto_port = proto_srv.server_address[1]

    sse_stop = threading.Event()
    sse_thread = None
    sse_queue = []
    sse_lock = threading.Lock()
    notify_calls = []
    failures = []

    def check(label: str, cond: bool, msg: str = ""):
        if cond:
            print(f"[PASS] {label}", flush=True)
        else:
            print(f"[FAIL] {label}: {msg}", flush=True)
            failures.append(f"{label}: {msg}")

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
            headers = {"Accept": "text/event-stream"}
            if key:
                headers["Authorization"] = f"Bearer {key}"
                headers["x-api-key"] = key
            req = urllib.request.Request(f"http://127.0.0.1:{port}/api/events", headers=headers)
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

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)

            # Part A: Standalone interactive prototype verification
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

            # Part B: Formal UI harness/ui/index.html against real target/tt200 gateway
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
            page.add_init_script(f"""
            localStorage.setItem('gb_cfg_gwPort', '{gw.port}');
            localStorage.setItem('gb_cfg_gwApiKey', '{api_key}');
            window.__listeners = {{}};
            window.__TAURI__ = {{
              core: {{ invoke: async (c, pl) => JSON.parse(await window.pyInvoke(c, JSON.stringify(pl || {{}}))) }},
              event: {{ listen: async (n, cb) => {{ (window.__listeners[n] = window.__listeners[n] || []).push(cb); return () => {{}}; }} }},
            }};
            setInterval(async () => {{
              for (const [ev, payload] of JSON.parse(await window.pyPollSse())) {{
                for (const fn of (window.__listeners[ev] || [])) fn({{ payload }});
              }}
            }}, 50);
            """)
            page.goto(f"http://127.0.0.1:{ui_port}/index.html", wait_until="domcontentloaded")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=10000)

            # 1) Control IDs & data-testid coverage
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
            check("§2.1/§2.2 all 32 required control IDs present", not missing_ids, f"missing={missing_ids}")

            required_testids = [
                "nav-permissions-btn", "tab-permissions", "perm-sse-badge", "perm-notify-toggle",
                "perm-pending-list", "perm-float-modal", "audit-table-body", "rules-table-body",
            ]
            missing_tids = [tid for tid in required_testids if page.locator(f"[data-testid='{tid}']").count() == 0]
            check("§2.2 all 8 required data-testid attributes present", not missing_tids, f"missing={missing_tids}")

            # 2) 3 concurrent pending items on Overview -> floating modal multi-switch, isolated drafts & allow+save_rule
            cmd_double_sp = "python -c 'print(1  2)'"
            for item in (
                {"kind": "connect_folders", "title": "空格目录A", "summary": r'允许访问以下文件夹： "E:\TT200 Space Dir\Work"', "timeout_secs": 60},
                {"kind": "run_command", "title": "双空格命令B", "summary": cmd_double_sp, "timeout_secs": 45},
                {"kind": "connect_folders", "title": "待跳过项C", "summary": r"允许访问以下文件夹： • E:\TT200\DirC", "timeout_secs": 30},
            ):
                proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps(item)})
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '3'", timeout=6000)
            page.wait_for_selector("#permFloatModal.show", timeout=5000)
            page.wait_for_timeout(200)

            check("System notification command invoked for pending items", len(notify_calls) >= 3, f"notify_calls={len(notify_calls)}")
            prev_btn = page.locator("#permFloatModal [data-action*='prev'], #permFloatModal button:has-text('上一')").first
            next_btn = page.locator("#permFloatModal [data-action*='next'], #permFloatModal button:has-text('下一')").first
            save_rule_btn = page.locator("#permFloatModal [data-remember='true'], #permFloatModal button:has-text('规则')").first
            check("#permFloatModal has prev/next switchers and allow+save_rule button", prev_btn.count() > 0 and next_btn.count() > 0 and save_rule_btn.count() > 0)

            page.screenshot(path=str(EVIDENCE_DIR / "tt200_float_modal_multi.png"))
            page.set_viewport_size({"width": 960, "height": 480})
            page.wait_for_timeout(150)
            fit_960x480 = page.evaluate("""
              () => {
                const m = document.getElementById('permFloatModal').getBoundingClientRect();
                if (m.left < -1 || m.top < -1 || m.right > window.innerWidth + 2 || m.bottom > window.innerHeight + 2) return false;
                for (const b of document.querySelectorAll('#permFloatModal button')) {
                  const r = b.getBoundingClientRect();
                  if (r.width <= 0 || r.height <= 0 || r.left < m.left - 1 || r.right > m.right + 1 || r.bottom > m.bottom + 1) return false;
                }
                return document.documentElement.scrollWidth <= document.documentElement.clientWidth + 2;
              }
            """)
            check("#permFloatModal and all buttons fit cleanly at 960x480", bool(fit_960x480))
            page.set_viewport_size({"width": 1280, "height": 840})
            page.wait_for_timeout(150)

            drafts = {"空格目录A": "草稿A-带空格目录", "双空格命令B": "草稿B-双空格精确命令", "待跳过项C": "草稿C-跳过记录"}

            def modal_title() -> str:
                txt = page.text_content("#permFloatModal") or ""
                for t in drafts:
                    if t in txt:
                        return t
                return f"UNKNOWN({txt[:60]})"

            seen = []
            for _ in range(3):
                cur = modal_title()
                seen.append(cur)
                inp = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first
                inp.fill("")
                inp.type(drafts[cur])
                next_btn.click()
                page.wait_for_timeout(140)
            check("Floating modal cycles through all 3 pending items", len(set(seen)) == 3, f"seen={seen}")

            page.wait_for_timeout(1200)
            drafts_ok = True
            for _ in range(3):
                cur = modal_title()
                val = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first.input_value()
                if val != drafts.get(cur):
                    drafts_ok = False
                prev_btn.click()
                page.wait_for_timeout(140)
            check("Per-item drafts preserved & isolated across switches and countdown ticks", drafts_ok)

            # Resolve 双空格命令B via allow+save_rule in #permFloatModal
            for _ in range(4):
                if modal_title() == "双空格命令B":
                    break
                next_btn.click()
                page.wait_for_timeout(120)
            save_rule_btn.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=6000)

            hit_exact = json.loads(proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "精确双空格复验", "summary": cmd_double_sp, "timeout_secs": 30})})["body"])
            miss_single = json.loads(proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "单空格差异复验", "summary": "python -c 'print(1 2)'", "timeout_secs": 30})})["body"])
            check("Modal-saved exact cmd hits double-space & rejects single-space variant", (not hit_exact.get("pending")) and (miss_single.get("pending") is True), f"hit={hit_exact}, single={miss_single}")
            if miss_single.get("pending"):
                proxy_http({"port": gw.port, "method": "POST", "path": f"/api/permissions/{miss_single['prompt']['id']}/decision", "api_key": api_key, "body": json.dumps({"decision": "skip", "reason": "cleanup"})})
                page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=5000)

            # Resolve 空格目录A via allow+save_rule in #permFloatModal
            for _ in range(3):
                if modal_title() == "空格目录A":
                    break
                next_btn.click()
                page.wait_for_timeout(120)
            save_rule_btn.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '1'", timeout=6000)
            hit_sp_dir = json.loads(proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "connect_folders", "title": "空格子目录复验", "summary": r'允许访问以下文件夹： "E:\TT200 Space Dir\Work\sub"', "timeout_secs": 30})})["body"])
            check("Modal-saved quoted-space folder rule auto-allows subdirectory", not hit_sp_dir.get("pending"), f"hit_sp_dir={hit_sp_dir}")

            # Skip remaining 待跳过项C and verify draft survived sibling resolutions
            rem_draft = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first.input_value()
            check("Remaining floating modal item keeps its draft after sibling resolutions", rem_draft == "草稿C-跳过记录", f"rem_draft={rem_draft!r}")
            page.locator("#permFloatModal button", has_text="跳过").first.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '0'", timeout=6000)

            # 3) #permPill navigation + expiry-ascending order + simulate buttons (folder & cmd) + stale SSE protection
            page.click("#permPill")
            page.wait_for_function("document.getElementById('tab-permissions')?.classList.contains('active') || getComputedStyle(document.getElementById('tab-permissions')).display !== 'none'", timeout=4000)
            check("Top bar #permPill navigates directly to #tab-permissions", True)

            proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "慢到期60s", "summary": "echo slow-60", "timeout_secs": 60})})
            proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "快到期20s", "summary": "echo fast-20", "timeout_secs": 20})})
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 2", timeout=6000)
            heads = [el.inner_text().splitlines()[0] for el in page.locator("[data-testid='perm-pending-card']").all()]
            check("#permPendingList sorts pending cards by expiry ascending", len(heads) == 2 and ("快到期20s" in heads[0]) and ("慢到期60s" in heads[1]), f"heads={heads}")
            while page.locator("[data-testid='perm-skip-btn']").count() > 0:
                page.locator("[data-testid='perm-skip-btn']").first.click()
                page.wait_for_timeout(220)

            page.evaluate("for (const fn of (window.__listeners['gateway-event'] || [])) fn({ payload: { id: '1', event: 'permission_mode_changed', data: JSON.stringify({ permission_mode: 'bypass', mode: 'bypass' }) } });")
            page.wait_for_timeout(200)
            check("Stale lower-ID SSE event does not overwrite current project mode", "bypass" not in (page.text_content("#permPill") or "").lower())

            page.click("#permSimFolderBtn")
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=6000)
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            check("#permSimFolderBtn triggers pending folder card and skip closes loop", True)

            page.click("#permSimCmdBtn")
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=6000)
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)
            check("#permSimCmdBtn triggers pending cmd card and skip closes loop", True)

            # 4) Notification toggle suppression & localStorage persistence across reload
            before_n = len(notify_calls)
            page.uncheck("#permNotifyToggle")
            proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "静音测试", "summary": "echo quiet-200", "timeout_secs": 30})})
            page.wait_for_selector("[data-testid='perm-pending-card']", timeout=6000)
            page.wait_for_timeout(250)
            check("Disabling #permNotifyToggle suppresses system notification", len(notify_calls) == before_n, f"before={before_n}, after={len(notify_calls)}")
            page.click("[data-testid='perm-skip-btn']")
            page.wait_for_function("document.querySelectorAll('[data-testid=\"perm-pending-card\"]').length === 0", timeout=6000)

            page.reload(wait_until="domcontentloaded")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=10000)
            page.click("#navPermissionsBtn")
            check("#permNotifyToggle state persists in localStorage across reload", not page.is_checked("#permNotifyToggle"))

            # 5) Timeout config save & invalid boundary protection
            page.fill("#permTimeoutInput", "15")
            page.select_option("#permTimeoutAction", "block")
            page.click("#permSaveConfigBtn")
            page.wait_for_timeout(350)
            cfg = json.loads(proxy_http({"port": gw.port, "method": "GET", "path": "/api/permissions", "api_key": api_key})["body"])
            check("Timeout config UI saves 15s + block", cfg.get("project_timeout_secs") == 15 and cfg.get("timeout_action") == "block", f"cfg={cfg}")

            page.fill("#permTimeoutInput", "3")
            page.click("#permSaveConfigBtn")
            page.wait_for_timeout(350)
            cfg2 = json.loads(proxy_http({"port": gw.port, "method": "GET", "path": "/api/permissions", "api_key": api_key})["body"])
            check("Invalid 3s timeout rejected without overwriting 15s", cfg2.get("project_timeout_secs") == 15)

            # 6) Rules CRUD & verbatim traversal error
            page.click("#permSubtabRulesBtn")
            page.fill("#ruleFormName", "TT200测试规则")
            page.select_option("#ruleFormKind", "connect_folders")
            page.fill("#ruleFormPath", r"E:\TT200Safe")
            page.select_option("#ruleFormAction", "allow")
            page.fill("#ruleFormPriority", "25")
            page.fill("#ruleFormReason", "TT200放行原因")
            page.click("#ruleFormSaveBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('TT200测试规则')", timeout=5000)
            page.locator("#rulesTableBody tr", has_text="TT200测试规则").first.locator("button", has_text="编辑").click()
            page.fill("#ruleFormName", "TT200规则已修改")
            page.click("#ruleFormSaveBtn")
            page.wait_for_function("document.getElementById('rulesTableBody').textContent.includes('TT200规则已修改')", timeout=5000)
            row_mod = page.locator("#rulesTableBody tr", has_text="TT200规则已修改").first
            if row_mod.locator("button", has_text="停用").count() > 0:
                row_mod.locator("button", has_text="停用").click()
                page.wait_for_timeout(250)
            page.locator("#rulesTableBody tr", has_text="TT200规则已修改").first.locator("button", has_text="删除").click()
            page.wait_for_function("!document.getElementById('rulesTableBody').textContent.includes('TT200规则已修改')", timeout=5000)
            check("Rules CRUD (create/edit/toggle/delete) succeeds end-to-end", True)

            page.fill("#ruleFormName", "穿越测试")
            page.fill("#ruleFormPath", r"E:\Safe\..\Escape")
            page.click("#ruleFormSaveBtn")
            page.wait_for_selector("#ruleFormError:visible", timeout=5000)
            err_txt = page.text_content("#ruleFormError") or ""
            check("Unsafe traversal path shows verbatim error in #ruleFormError", ".." in err_txt, f"err={err_txt}")

            # 7) Audit multi-filter (all 5 sources including cancelled, persisted drafts, reset, clear)
            page.click("#permSubtabAuditBtn")
            src_opts = page.evaluate("Array.from(document.getElementById('auditFilterSource').options).map(o => [o.value, o.text])")
            check("#auditFilterSource includes 连接取消 (cancelled)", any("取消" in t or "cancel" in v.lower() for v, t in src_opts), f"opts={src_opts}")

            page.wait_for_timeout(300)
            audit_txt = page.text_content("#auditTableBody") or ""
            check("All 3 floating-modal drafts recorded in audit table", all(d in audit_txt for d in drafts.values()), f"audit={audit_txt[:260]}")

            page.select_option("#auditFilterSource", "cancelled")
            page.wait_for_timeout(300)
            stats_c = (page.text_content("#auditFilterStats") or "").strip()
            check("Audit source=cancelled filters cleanly with 0 false hits", stats_c.startswith("0 /"), f"stats={stats_c}")

            page.click("#auditFilterResetBtn")
            page.wait_for_timeout(250)
            page.on("dialog", lambda d: d.accept())
            page.click("#auditClearBtn")
            page.wait_for_function("document.getElementById('auditFilterStats')?.textContent.startsWith('0 / 0')", timeout=5000)
            check("Audit clear empties history", True)

            # 8) SSE 401 unauthorized state & narrow 960x540 / 960x480 viewports
            page.evaluate("for (const fn of (window.__listeners['gateway-event-status'] || [])) fn({ payload: { state: 'unauthorized', attempt: 1, detail: 'HTTP 401' } });")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('401') || document.getElementById('permSseText')?.textContent.includes('鉴权')", timeout=4000)
            check("SSE badge displays 401 unauthorized state", True)
            page.evaluate("for (const fn of (window.__listeners['gateway-event-status'] || [])) fn({ payload: { state: 'connected', attempt: 1, detail: 'ok' } });")

            for vw, vh in ((960, 540), (960, 480)):
                page.set_viewport_size({"width": vw, "height": vh})
                page.wait_for_timeout(150)
                ov = page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth + 2")
                check(f"No horizontal overflow at {vw}x{vh}", not ov, f"overflow={ov}")
            page.screenshot(path=str(EVIDENCE_DIR / "tt200_narrow_960x480.png"))

            check("Zero pageerror across formal UI session", not page_errors, f"page_errors={page_errors}")
            browser.close()
    finally:
        sse_stop.set()
        ui_srv.shutdown()
        proto_srv.shutdown()
        gw.close()
        tmp_dir.cleanup()

    if failures:
        print("\n=== TT200 UI FAILURES ===")
        for f in failures:
            print(" -", f)
        return 1
    print("\nTT200_BLIND_UI_E2E_ALL_PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
