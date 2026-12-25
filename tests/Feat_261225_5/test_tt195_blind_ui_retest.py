import json
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from playwright.sync_api import sync_playwright
from test_tt192_blind_ui_e2e import EVIDENCE_DIR, REPO_ROOT, UI_DIR, RunningGateway, start_static_server


def main() -> int:
    EVIDENCE_DIR.mkdir(parents=True, exist_ok=True)
    api_key = "tt195-ui-retest-key"
    gw = RunningGateway(api_key=api_key)
    ui_srv = start_static_server(UI_DIR)
    ui_port = ui_srv.server_address[1]
    sse_stop = threading.Event()
    sse_queue = []
    sse_lock = threading.Lock()
    failures = []

    def check(label: str, cond: bool, msg: str = ""):
        if cond:
            print(f"[PASS] {label}", flush=True)
        else:
            print(f"[FAIL] {label}: {msg}", flush=True)
            failures.append(f"{label}: {msg}")

    def proxy_http(args):
        url = f"http://127.0.0.1:{args['port']}/{args['path'].lstrip('/')}"
        headers = {"Authorization": f"Bearer {args['api_key']}", "x-api-key": args["api_key"]} if args.get("api_key") else {}
        data = args["body"].encode("utf-8") if args.get("body") is not None else None
        if data is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=args["method"])
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                return {"status": resp.status, "ok": 200 <= resp.status < 300, "duration_ms": 1, "body": resp.read().decode("utf-8")}
        except urllib.error.HTTPError as err:
            return {"status": err.code, "ok": False, "duration_ms": 1, "body": err.read().decode("utf-8")}

    def start_sse(port, key):
        def worker():
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/api/events",
                headers={"Accept": "text/event-stream", "Authorization": f"Bearer {key}", "x-api-key": key},
            )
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
            except Exception:
                pass
        threading.Thread(target=worker, daemon=True).start()

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)
            page = browser.new_page(viewport={"width": 1280, "height": 840})
            page_errors = []
            page.on("pageerror", lambda e: page_errors.append(str(e)))

            def py_invoke(cmd, payload_json):
                payload = json.loads(payload_json or "{}")
                if cmd == "gateway_http":
                    return json.dumps(proxy_http(payload["args"]))
                if cmd == "start_events_stream":
                    start_sse(payload["args"]["port"], payload["args"].get("api_key"))
                    return json.dumps(None)
                if cmd in ("stop_events_stream", "notify_permission_request"):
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

            def py_poll():
                with sse_lock:
                    b = list(sse_queue)
                    sse_queue.clear()
                return json.dumps(b)

            page.expose_function("pyInvoke", py_invoke)
            page.expose_function("pyPollSse", py_poll)
            page.add_init_script(f"""
            localStorage.setItem('gb_cfg_gwPort', '{gw.port}');
            localStorage.setItem('gb_cfg_gwApiKey', '{api_key}');
            window.__listeners = {{}};
            window.__TAURI__ = {{
              core: {{ invoke: async (c, pl) => JSON.parse(await window.pyInvoke(c, JSON.stringify(pl || {{}}))) }},
              event: {{ listen: async (n, cb) => {{ (window.__listeners[n] = window.__listeners[n] || []).push(cb); return () => {{}}; }} }}
            }};
            setInterval(async () => {{
              for (const [ev, payload] of JSON.parse(await window.pyPollSse())) {{
                for (const fn of (window.__listeners[ev] || [])) fn({{ payload }});
              }}
            }}, 50);
            """)
            page.goto(f"http://127.0.0.1:{ui_port}/index.html", wait_until="domcontentloaded")
            page.wait_for_function("document.getElementById('permSseText')?.textContent.includes('已连接')", timeout=8000)

            # 1) Create 3 concurrent pending requests (60s, 45s, 30s -> sorted C(30s), B(45s), A(60s))
            for item in (
                {"kind": "connect_folders", "title": "关联文件夹A", "summary": r"允许访问以下文件夹： • E:\TT195\DirA", "timeout_secs": 60},
                {"kind": "run_command", "title": "执行命令B", "summary": "git status --short", "timeout_secs": 45},
                {"kind": "connect_folders", "title": "关联文件夹C", "summary": r"允许访问以下文件夹： • E:\TT195\DirC", "timeout_secs": 30},
            ):
                proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps(item)})
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '3'", timeout=6000)
            page.wait_for_selector("#permFloatModal.show", timeout=5000)
            page.wait_for_timeout(200)

            prev_btn = page.locator("#permFloatModal [data-action*='prev'], #permFloatModal button:has-text('上一')").first
            next_btn = page.locator("#permFloatModal [data-action*='next'], #permFloatModal button:has-text('下一')").first
            save_rule_btn = page.locator("#permFloatModal [data-remember='true'], #permFloatModal button:has-text('规则')").first
            check("Floating modal renders prev/next switchers & allow+save_rule button", prev_btn.count() > 0 and next_btn.count() > 0 and save_rule_btn.count() > 0)

            # Capture 1280x840 multi-item modal screenshot AND verify 960x480 narrow/short viewport non-clipping!
            page.screenshot(path=str(EVIDENCE_DIR / "tt195_float_modal_multi.png"))
            page.set_viewport_size({"width": 960, "height": 480})
            page.wait_for_timeout(150)
            m_box = page.locator("#permFloatModal").bounding_box()
            all_btns_inside = page.evaluate("""
              () => {
                const modal = document.getElementById('permFloatModal').getBoundingClientRect();
                if (modal.left < -1 || modal.top < -1 || modal.right > window.innerWidth + 2 || modal.bottom > window.innerHeight + 2) return false;
                for (const btn of document.querySelectorAll('#permFloatModal button')) {
                  const r = btn.getBoundingClientRect();
                  if (r.width <= 0 || r.height <= 0) return false;
                  if (r.left < modal.left - 1 || r.right > modal.right + 1 || r.bottom > modal.bottom + 1) return false;
                }
                return document.documentElement.scrollWidth <= document.documentElement.clientWidth + 2;
              }
            """)
            check("Expanded #permFloatModal & all buttons fit without clipping at 960x480", bool(all_btns_inside), f"modal_box={m_box}")
            page.set_viewport_size({"width": 1280, "height": 840})
            page.wait_for_timeout(150)

            # 2) Multi-item switching & isolated per-item draft preservation across switches + countdown ticks
            draft_map = {"关联文件夹A": "草稿A-目录规则", "执行命令B": "草稿B-精确命令", "关联文件夹C": "草稿C-跳过测试"}

            def current_modal_title() -> str:
                txt = page.text_content("#permFloatModal") or ""
                for t in draft_map:
                    if t in txt:
                        return t
                return f"UNKNOWN({txt[:80]})"

            seen_titles = []
            for _ in range(3):
                cur = current_modal_title()
                seen_titles.append(cur)
                inp = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first
                inp.fill("")
                inp.type(draft_map[cur])
                next_btn.click()
                page.wait_for_timeout(150)

            check("Clicking next cycles across all 3 distinct pending items", len(set(seen_titles)) == 3, f"seen={seen_titles}")

            # Wait across a countdown tick, then cycle backwards via prev_btn and verify every item's draft remained isolated & intact!
            page.wait_for_timeout(1250)
            restored_ok = True
            restored_detail = {}
            for _ in range(3):
                cur = current_modal_title()
                val = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first.input_value()
                restored_detail[cur] = val
                if val != draft_map.get(cur):
                    restored_ok = False
                prev_btn.click()
                page.wait_for_timeout(150)
            check("Per-item drafts preserved & isolated across prev/next switches and countdown ticks", restored_ok, f"restored={restored_detail}")

            # 3) Switch to 执行命令B in #permFloatModal and click '允许并加规则' DIRECTLY inside #permFloatModal!
            for _ in range(4):
                if current_modal_title() == "执行命令B":
                    break
                next_btn.click()
                page.wait_for_timeout(120)
            check("Switched #permFloatModal target to 执行命令B", current_modal_title() == "执行命令B")
            save_rule_btn.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=6000)
            check("Floating modal '允许并加规则' resolved 执行命令B directly from Overview tab", True)

            # Verify saved command rule auto-approves exact command 'git status --short' and blocks chained command
            exact_hit = json.loads(proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "复验精确命令", "summary": "git status --short", "timeout_secs": 30})})["body"])
            chained_inj = json.loads(proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "run_command", "title": "复验拼接命令", "summary": "git status --short && whoami", "timeout_secs": 30})})["body"])
            check("Saved command rule from #permFloatModal auto-allows exact cmd & blocks chained cmd", (not exact_hit.get("pending")) and (chained_inj.get("pending") is True), f"exact={exact_hit}, chained={chained_inj}")
            if chained_inj.get("pending"):
                proxy_http({"port": gw.port, "method": "POST", "path": f"/api/permissions/{chained_inj['prompt']['id']}/decision", "api_key": api_key, "body": json.dumps({"decision": "skip", "reason": "cleanup"})})
                page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=5000)

            # 4) Switch to 关联文件夹A in #permFloatModal and click '允许并加规则', then skip remaining 关联文件夹C
            for _ in range(3):
                if current_modal_title() == "关联文件夹A":
                    break
                next_btn.click()
                page.wait_for_timeout(120)
            save_rule_btn.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '1'", timeout=6000)
            folder_hit = json.loads(proxy_http({"port": gw.port, "method": "POST", "path": "/api/permissions/simulate", "api_key": api_key, "body": json.dumps({"kind": "connect_folders", "title": "复验目录规则", "summary": r"允许访问以下文件夹： • E:\TT195\DirA\sub\a.rs", "timeout_secs": 30})})["body"])
            check("Saved folder rule from #permFloatModal auto-allows subdirectory", not folder_hit.get("pending"), f"folder_hit={folder_hit}")

            # Remaining item C still has its draft; skip it from floating modal
            rem_val = page.locator("#permFloatModal input[type='text'], #permFloatModal input:not([type]), #permFloatModal textarea").first.input_value()
            check("Last remaining item in #permFloatModal still holds its draft after 2 siblings resolved", rem_val == "草稿C-跳过测试", f"rem_val={rem_val!r}")
            page.locator("#permFloatModal button", has_text="跳过").first.click()
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '0'", timeout=6000)

            # 5) Navigate to Audit tab: verify all 3 drafts recorded & test 'cancelled' (连接取消) filter end-to-end
            page.click("#navPermissionsBtn")
            page.click("#permSubtabAuditBtn")
            page.wait_for_timeout(350)
            audit_all = page.text_content("#auditTableBody") or ""
            check(
                "All 3 per-item drafts from #permFloatModal persisted into audit history",
                all(d in audit_all for d in ("草稿A-目录规则", "草稿B-精确命令", "草稿C-跳过测试")),
                f"audit_all={audit_all[:300]}",
            )

            page.select_option("#auditFilterSource", "cancelled")
            page.wait_for_timeout(350)
            stats_cancelled = (page.text_content("#auditFilterStats") or "").strip()
            body_cancelled = (page.text_content("#auditTableBody") or "").strip()
            check(
                "#auditFilterSource='cancelled' (连接取消) executes 200 filter with 0 false hits",
                stats_cancelled.startswith("0 /") and ("草稿A" not in body_cancelled),
                f"stats={stats_cancelled!r}, body={body_cancelled!r}",
            )
            page.click("#auditFilterResetBtn")
            page.wait_for_timeout(250)

            page.set_viewport_size({"width": 960, "height": 480})
            page.wait_for_timeout(150)
            page.screenshot(path=str(EVIDENCE_DIR / "tt195_narrow_960x480.png"))
            check("Zero pageerror across TT195 UI retest session", len(page_errors) == 0, f"page_errors={page_errors}")
            browser.close()
    finally:
        sse_stop.set()
        ui_srv.shutdown()
        gw.close()

    if failures:
        print("\n=== TT195 UI RETEST FAILURES ===")
        for f in failures:
            print(" -", f)
        return 1
    print("\nTT195_BLIND_UI_RETEST_ALL_PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
