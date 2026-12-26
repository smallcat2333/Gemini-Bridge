"""Focused 5-second reproducer for TT192 UI defects in harness/ui/index.html:
1. AC5 / §2.1 #3 / §2.2: #permFloatModal missing '允许并加入规则 / 记住规则' button and multi-item switch control.
2. §2.1 #2: #auditFilterSource missing '连接取消' filter option.
"""
import json
import sys
import threading
import urllib.error
import urllib.request
from playwright.sync_api import sync_playwright
from test_tt192_blind_ui_e2e import REPO_ROOT, UI_DIR, RunningGateway, start_static_server


def main() -> int:
    api_key = "tt192-repro-key"
    gw = RunningGateway(api_key=api_key)
    ui_srv = start_static_server(UI_DIR)
    ui_port = ui_srv.server_address[1]
    sse_stop = threading.Event()
    sse_queue = []
    sse_lock = threading.Lock()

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

    failures = []
    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(headless=True)
            page = browser.new_page(viewport={"width": 1280, "height": 840})
            page.expose_function(
                "pyInvoke",
                lambda cmd, pl: json.dumps(
                    proxy_http(json.loads(pl)["args"])
                    if cmd == "gateway_http"
                    else (start_sse(json.loads(pl)["args"]["port"], json.loads(pl)["args"].get("api_key")) if cmd == "start_events_stream" else True)
                ),
            )

            def py_poll():
                with sse_lock:
                    b = list(sse_queue)
                    sse_queue.clear()
                return json.dumps(b)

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

            for idx in (1, 2):
                proxy_http({
                    "port": gw.port,
                    "method": "POST",
                    "path": "/api/permissions/simulate",
                    "api_key": api_key,
                    "body": json.dumps({"kind": "run_command", "title": f"待审项{idx}", "summary": f"echo repro-{idx}", "timeout_secs": 40}),
                })
            page.wait_for_function("document.getElementById('navPermPendingCount')?.textContent.trim() === '2'", timeout=5000)
            page.wait_for_timeout(200)

            btns = [t.strip() for t in page.locator("#permFloatModal button").all_inner_texts()]
            if not (any("规则" in b for b in btns) or page.locator("#permFloatModal [data-remember='true']").count() > 0):
                failures.append(f"#permFloatModal missing allow+save_rule button: {btns}")
            if not (any(any(k in b for k in ("上一", "下一", "切换", "<", ">", "←", "→", "‹", "›")) for b in btns) or page.locator("#permFloatModal [data-action*='prev'], #permFloatModal [data-action*='next'], #permFloatModal [data-action*='switch']").count() > 0):
                failures.append(f"#permFloatModal missing multi-item switch control: {btns}")

            src_opts = page.evaluate("Array.from(document.getElementById('auditFilterSource').options).map(o => [o.value, o.text])")
            if not any(("取消" in txt) or ("cancel" in val.lower()) for val, txt in src_opts):
                failures.append(f"#auditFilterSource missing 连接取消 option: {src_opts}")

            browser.close()
    finally:
        sse_stop.set()
        ui_srv.shutdown()
        gw.close()

    if failures:
        for f in failures:
            print("[FAIL]", f)
        return 1
    print("[PASS] All TT192 UI reproducer checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
