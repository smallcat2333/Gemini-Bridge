import base64
import concurrent.futures
import hashlib
import http.client
import json
import os
import queue
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TT186_BIN = REPO_ROOT / "target" / "tt186" / "debug" / "gemini-bridge.exe"


def find_gateway_bin() -> Path:
    if TT186_BIN.exists():
        return TT186_BIN
    raise FileNotFoundError(f"Expected isolated TT186 binary at {TT186_BIN}")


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


class GatewayRunner:
    def __init__(self, home: Path, api_key: str | None = "tt186-secret", perm_mode: str = "project"):
        self.home = home
        self.home.mkdir(parents=True, exist_ok=True)
        self.port = pick_free_port()
        self.mock_cdp = start_mock_cdp()
        self.cdp_port = self.mock_cdp.server_address[1]
        self.api_key = api_key
        self.rules_path = self.home / "permission-rules.json"
        self.audit_path = self.home / "permission-audit.json"
        self.accounts_path = self.home / "accounts.json"

        env = os.environ.copy()
        env["GEMINI_BRIDGE_PERMISSION_RULES_PATH"] = str(self.rules_path)
        env["GEMINI_BRIDGE_PERMISSION_AUDIT_PATH"] = str(self.audit_path)
        env["GEMINI_BRIDGE_ACCOUNTS_PATH"] = str(self.accounts_path)

        args = [
            str(find_gateway_bin()),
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
            perm_mode,
        ]
        if api_key:
            args.extend(["--api-key", api_key])

        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        self.stderr_log = self.home / f"gw-{self.port}.log"
        self._stderr_fp = open(self.stderr_log, "wb")
        self.proc = subprocess.Popen(
            args,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_fp,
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
        raise RuntimeError(f"Gateway did not become healthy on port {self.port}")

    def req(
        self,
        method: str,
        path: str,
        body=None,
        headers: dict | None = None,
        use_auth: bool = True,
        auth_style: str = "bearer",
        timeout: float = 15.0,
    ):
        url = f"http://127.0.0.1:{self.port}{path}"
        hdrs = {}
        if use_auth and self.api_key:
            if auth_style == "bearer":
                hdrs["Authorization"] = f"Bearer {self.api_key}"
            elif auth_style == "x-api-key":
                hdrs["x-api-key"] = self.api_key
        if headers:
            hdrs.update(headers)
        data = None
        if body is not None:
            hdrs["Content-Type"] = "application/json"
            data = (
                json.dumps(body).encode("utf-8")
                if not isinstance(body, (bytes, str))
                else (body.encode("utf-8") if isinstance(body, str) else body)
            )
        r = urllib.request.Request(url, data=data, headers=hdrs, method=method)
        try:
            with urllib.request.urlopen(r, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
                try:
                    parsed = json.loads(raw) if raw else None
                except Exception:
                    parsed = raw
                return resp.status, dict(resp.headers), parsed
        except urllib.error.HTTPError as err:
            raw = err.read().decode("utf-8", errors="replace")
            try:
                parsed = json.loads(raw) if raw else None
            except Exception:
                parsed = raw
            return err.code, dict(err.headers), parsed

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
            self._stderr_fp.close()
        except Exception:
            pass
        try:
            self.mock_cdp.shutdown()
        except Exception:
            pass


class SseClient:
    def __init__(self, port: int, headers: dict | None = None, read_paused: bool = False):
        self.port = port
        self.headers = headers or {}
        self.events: queue.Queue = queue.Queue()
        self.stop_evt = threading.Event()
        self.pause_evt = threading.Event()
        if not read_paused:
            self.pause_evt.set()
        self.status_code: int | None = None
        self.content_type: str | None = None
        self.error: str | None = None
        self.ready_evt = threading.Event()
        self._resp = None
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()
        self.ready_evt.wait(timeout=8)

    def resume(self):
        self.pause_evt.set()

    def _run(self):
        url = f"http://127.0.0.1:{self.port}/api/events"
        hdrs = {"Accept": "text/event-stream"}
        hdrs.update(self.headers)
        req = urllib.request.Request(url, headers=hdrs)
        try:
            resp = urllib.request.urlopen(req, timeout=30)
            self._resp = resp
            self.status_code = resp.status
            self.content_type = resp.headers.get("Content-Type", "")
            self.ready_evt.set()
            ev_name = "message"
            ev_id = None
            data_lines = []
            while not self.stop_evt.is_set():
                self.pause_evt.wait(timeout=0.1)
                if not self.pause_evt.is_set():
                    continue
                raw = resp.readline()
                if not raw:
                    break
                line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                if not line:
                    if data_lines:
                        raw_data = "\n".join(data_lines)
                        try:
                            parsed = json.loads(raw_data)
                        except Exception:
                            parsed = raw_data
                        self.events.put({"id": ev_id, "event": ev_name, "data": parsed})
                        ev_name = "message"
                        ev_id = None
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
            self.status_code = err.code
            self.error = err.read().decode("utf-8", errors="replace")
            self.ready_evt.set()
        except Exception as exc:
            self.error = str(exc)
            self.ready_evt.set()

    def next_event(self, timeout: float = 5.0):
        return self.events.get(timeout=timeout)

    def wait_for(self, predicate, timeout: float = 8.0):
        deadline = time.time() + timeout
        seen = []
        while time.time() < deadline:
            rem = max(0.05, deadline - time.time())
            try:
                ev = self.events.get(timeout=rem)
                seen.append(ev)
                if predicate(ev):
                    return ev, seen
            except queue.Empty:
                break
        raise AssertionError(f"Timeout waiting for SSE event. Seen: {[(e['event'], e['id']) for e in seen]}")

    def close(self):
        self.stop_evt.set()
        self.pause_evt.set()
        try:
            if self._resp:
                self._resp.close()
        except Exception:
            pass


results = []


def run_case(name, fn):
    t0 = time.time()
    try:
        detail = fn()
        elapsed = time.time() - t0
        results.append((name, "PASS", f"{elapsed:.2f}s | {detail}"))
        print(f"[PASS] {name} ({elapsed:.2f}s): {detail}", flush=True)
    except Exception as exc:
        elapsed = time.time() - t0
        results.append((name, "FAIL", f"{elapsed:.2f}s | {exc}"))
        print(f"[FAIL] {name} ({elapsed:.2f}s): {exc}", flush=True)


def test_ac1_sse_auth_cors_reconnect_and_lag():
    with tempfile.TemporaryDirectory(prefix="tt186-ac1-") as tmp:
        gw = GatewayRunner(Path(tmp) / "auth", api_key="secret-ac1")
        try:
            # 1) Auth checks
            for hdrs, desc in (
                ({}, "no key"),
                ({"Authorization": "Bearer wrong"}, "bad bearer"),
                ({"x-api-key": "wrong"}, "bad x-api-key"),
            ):
                c = SseClient(gw.port, headers=hdrs)
                assert c.status_code == 401, f"Expected 401 for {desc}, got {c.status_code}"
                c.close()

            # x-api-key auth + snapshot keys
            c_x = SseClient(gw.port, headers={"x-api-key": "secret-ac1"})
            assert c_x.status_code == 200, f"Expected 200 x-api-key, got {c_x.status_code}"
            assert "text/event-stream" in (c_x.content_type or ""), f"Bad content-type: {c_x.content_type}"
            snap1 = c_x.next_event(timeout=5)
            assert snap1["event"] == "snapshot", f"First event must be snapshot, got {snap1}"
            d = snap1["data"]
            assert isinstance(d, dict)
            for k in ("permission_mode", "project_timeout_secs", "timeout_action", "pending", "rules", "audit"):
                assert k in d, f"snapshot missing key '{k}': keys={list(d.keys())}"
            c_x.close()

            # 2) Bearer auth + live events + Last-Event-ID reconnect
            c_b = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1"})
            assert c_b.status_code == 200
            _ = c_b.next_event(timeout=5)

            st, _, _ = gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})
            assert st == 200
            ev_mode, _ = c_b.wait_for(lambda e: e["event"] == "permission_mode_changed")
            last_id = ev_mode["id"]
            assert last_id is not None and int(last_id) > 0, f"Expected numeric event id, got {last_id}"
            c_b.close()

            # While disconnected, switch back to project and create a rule
            st, _, _ = gw.req("POST", "/api/permissions/mode", {"mode": "project"})
            assert st == 200
            st, _, rule_resp = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "reconnect-rule",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\ReconnectSafe",
                    "action": "allow",
                    "priority": 10,
                },
            )
            assert st in (200, 201), f"Create rule failed: {st} {rule_resp}"

            # Reconnect with Last-Event-ID
            c_rec = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1", "Last-Event-ID": str(last_id)})
            assert c_rec.status_code == 200
            ev_first = c_rec.next_event(timeout=5)
            assert ev_first["event"] == "snapshot", f"Reconnect must send snapshot first, got {ev_first['event']}"
            assert any(r.get("name") == "reconnect-rule" for r in ev_first["data"].get("rules", []))
            c_rec.close()

            # Invalid / future Last-Event-ID resilience
            for bad_id in ("not-a-number", "0", "-5", "9999999999"):
                c_inv = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1", "Last-Event-ID": bad_id})
                assert c_inv.status_code == 200, f"Last-Event-ID={bad_id} failed with {c_inv.status_code}"
                ev_inv = c_inv.next_event(timeout=5)
                assert ev_inv["event"] == "snapshot"
                c_inv.close()

            # 3) Slow consumer lag recovery (220 burst events)
            c_slow = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1"}, read_paused=True)
            assert c_slow.status_code == 200
            conn = http.client.HTTPConnection("127.0.0.1", gw.port, timeout=10)
            hdrs_ka = {"Authorization": "Bearer secret-ac1", "Content-Type": "application/json", "Connection": "keep-alive"}
            for i in range(220):
                m = "bypass" if i % 2 == 0 else "project"
                conn.request("POST", "/api/permissions/mode", body=json.dumps({"mode": m}), headers=hdrs_ka)
                r = conn.getresponse()
                r.read()
                assert r.status == 200, f"mode toggle {i} failed: {r.status}"
            conn.close()
            c_slow.resume()
            time.sleep(0.4)
            st, _, rule_after = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "post-lag-rule",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\PostLag",
                    "action": "allow",
                    "priority": 20,
                },
            )
            assert st in (200, 201), f"Post-lag rule failed: {st} {rule_after}"
            ev_post, seen_lag = c_slow.wait_for(
                lambda e: e["event"] == "permission_rules_changed"
                or (
                    e["event"] == "snapshot"
                    and any(
                        r.get("name") == "post-lag-rule"
                        for r in (e["data"].get("rules", []) if isinstance(e["data"], dict) else [])
                    )
                ),
                timeout=8,
            )
            snap_count = sum(1 for e in seen_lag if e["event"] == "snapshot")
            assert snap_count >= 1, f"Expected snapshot during lag recovery, got {snap_count}"
            c_slow.close()
        finally:
            gw.close()

        # 4) No-api-key mode: untrusted Origin blocked (403), trusted Origin allowed (200)
        gw_noauth = GatewayRunner(Path(tmp) / "noauth", api_key=None)
        try:
            for untrusted in ("https://evil.example", "http://127.0.0.1:1420"):
                c_evil = SseClient(gw_noauth.port, headers={"Origin": untrusted})
                assert c_evil.status_code == 403, f"Untrusted origin {untrusted} must be 403, got {c_evil.status_code}"
                c_evil.close()

            for trusted in ("http://tauri.localhost", "tauri://localhost", f"http://127.0.0.1:{gw_noauth.port}"):
                c_ok = SseClient(gw_noauth.port, headers={"Origin": trusted})
                assert c_ok.status_code == 200, f"Trusted origin {trusted} must be 200, got {c_ok.status_code}"
                ev0 = c_ok.next_event(timeout=5)
                assert ev0["event"] == "snapshot"
                c_ok.close()
        finally:
            gw_noauth.close()

    return "401/200 auth, CORS 403/200, snapshot, Last-Event-ID reconnect+resilience, 220-event lag recovery verified"


def test_ac2_pending_config_decision_aliases_save_rule_timeouts_and_concurrent():
    with tempfile.TemporaryDirectory(prefix="tt186-ac2-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-ac2")
        sse = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac2"})
        try:
            _ = sse.next_event(timeout=5)

            # 1) Config auth & boundary validation (5..600s, skip/block)
            st, _, _ = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": 30}, use_auth=False)
            assert st == 401, f"config without auth must be 401, got {st}"

            for bad_secs in (0, 4, 601, 9999):
                st, _, body = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": bad_secs})
                assert st == 400, f"project_timeout_secs={bad_secs} must be 400, got {st}: {body}"

            st, _, body = gw.req("POST", "/api/permissions/config", {"timeout_action": "auto_allow"})
            assert st == 400, f"invalid timeout_action must be 400, got {st}: {body}"

            for ok_secs in (5, 600, 30):
                st, _, body = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": ok_secs, "timeout_action": "skip"})
                assert st == 200 and body.get("project_timeout_secs") == ok_secs, f"config {ok_secs} failed: {st} {body}"

            # 2) Simulate without auth -> 401
            st, _, _ = gw.req("POST", "/api/permissions/simulate", {"kind": "connect_folders", "summary": "x"}, use_auth=False)
            assert st == 401

            # 3) Decision aliases deny/reject + prompt fields + duplicate/invalid 404/400
            for alias in ("deny", "reject"):
                st_s, _, sim_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {
                        "kind": "run_command",
                        "title": f"测试别名-{alias}",
                        "summary": f"echo alias-{alias}",
                        "timeout_secs": 30,
                    },
                )
                assert st_s == 200 and sim_body.get("pending") is True, f"simulate failed: {st_s} {sim_body}"
                prompt = sim_body.get("prompt", {})
                pid = prompt.get("id")
                assert pid and prompt.get("timeout_secs") == 30 and prompt.get("expires_at")
                exp_ms = prompt.get("expires_at_ms")
                now_ms = int(time.time() * 1000)
                assert isinstance(exp_ms, int) and now_ms + 15000 < exp_ms < now_ms + 45000
                sse.wait_for(lambda e: e["event"] == "permission_pending", timeout=6)

                st, _, dec_body = gw.req(
                    "POST",
                    f"/api/permissions/{pid}/decision",
                    {"decision": alias, "reason": f"人工别名-{alias}"},
                )
                assert st == 200, f"alias {alias} failed: {st} {dec_body}"
                sse.wait_for(lambda e: e["event"] == "permission_resolved", timeout=6)

                st_a, _, a_body = gw.req("GET", f"/api/permissions/audit?q=alias-{alias}")
                assert st_a == 200 and a_body.get("filtered", 0) >= 1
                entry = a_body["items"][0]
                assert entry.get("decision_source") == "manual" and entry.get("reason") == f"人工别名-{alias}"

                # Duplicate decision -> 404
                st_dup, _, _ = gw.req("POST", f"/api/permissions/{pid}/decision", {"decision": "allow"})
                assert st_dup == 404

            st_bad, _, _ = gw.req("POST", "/api/permissions/nonexistent-999/decision", {"decision": "allow"})
            assert st_bad == 404
            st_inv, _, _ = gw.req("POST", "/api/permissions/nonexistent-999/decision", {"decision": "maybe"})
            assert st_inv == 400

            # 4) Concurrent multiple pending items: independent resolution & expiry ordering
            st_m1, _, sm1 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "并发项1", "summary": "echo conc-p1", "timeout_secs": 40},
            )
            st_m2, _, sm2 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "并发项2", "summary": "echo conc-p2", "timeout_secs": 20},
            )
            assert st_m1 == 200 and sm1.get("pending") is True
            assert st_m2 == 200 and sm2.get("pending") is True
            id1, id2 = sm1["prompt"]["id"], sm2["prompt"]["id"]
            st_p, _, p_list = gw.req("GET", "/api/permissions")
            pending_ids = [x["id"] for x in p_list.get("pending", [])]
            assert len(pending_ids) == 2 and id1 in pending_ids and id2 in pending_ids
            # Resolve id2 first, verify id1 remains pending
            assert gw.req("POST", f"/api/permissions/{id2}/decision", {"decision": "allow", "reason": "放行2"})[0] == 200
            st_p2, _, p_list2 = gw.req("GET", "/api/permissions")
            assert [x["id"] for x in p_list2.get("pending", [])] == [id1]
            assert gw.req("POST", f"/api/permissions/{id1}/decision", {"decision": "skip", "reason": "跳过1"})[0] == 200

            # 5) save_rule for allow AND skip
            st_s2, _, sim2 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\TT186AutoSaveAllow",
                    "timeout_secs": 30,
                },
            )
            assert st_s2 == 200 and sim2.get("pending") is True
            pid2 = sim2["prompt"]["id"]
            st, _, body = gw.req(
                "POST",
                f"/api/permissions/{pid2}/decision",
                {"decision": "allow", "reason": "放行并记住", "save_rule": {"enabled": True}},
            )
            assert st == 200, f"save_rule allow failed: {st} {body}"
            sse.wait_for(lambda e: e["event"] == "permission_resolved", timeout=6)

            st_hit, _, hit_body = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\TT186AutoSaveAllow\sub",
                    "timeout_secs": 30,
                },
            )
            assert st_hit == 200 and hit_body.get("pending") is not True
            assert (hit_body.get("audit") or hit_body).get("decision_source") == "rule"

            # save_rule with skip
            st_s3, _, sim3 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\TT186AutoSaveSkip",
                    "timeout_secs": 30,
                },
            )
            assert st_s3 == 200 and sim3.get("pending") is True
            pid3 = sim3["prompt"]["id"]
            st, _, body3 = gw.req(
                "POST",
                f"/api/permissions/{pid3}/decision",
                {"decision": "skip", "reason": "拒绝并记住", "save_rule": {"enabled": True}},
            )
            assert st == 200, f"save_rule skip failed: {st} {body3}"
            sse.wait_for(lambda e: e["event"] == "permission_resolved", timeout=6)

            st_hit_skip, _, hit_skip_body = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\TT186AutoSaveSkip\child",
                    "timeout_secs": 30,
                },
            )
            assert st_hit_skip == 200 and hit_skip_body.get("pending") is not True
            hs_audit = hit_skip_body.get("audit") or hit_skip_body
            assert hs_audit.get("decision_source") == "rule"
            assert hs_audit.get("decision") in ("skip", "skipped", "denied") or hit_skip_body.get("decision") == "skip"

            # 6) Timeout auto-handling: skip & block
            for t_action in ("skip", "block"):
                st, _, _ = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": 5, "timeout_action": t_action})
                assert st == 200
                st_to, _, to_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {
                        "kind": "run_command",
                        "title": f"超时测试-{t_action}",
                        "summary": f"sleep-timeout-{t_action}",
                    },
                )
                assert st_to == 200 and to_body.get("pending") is True
                to_pid = to_body["prompt"]["id"]
                sse.wait_for(
                    lambda e: e["event"] == "permission_resolved"
                    and (e["data"].get("id") == to_pid or f"sleep-timeout-{t_action}" in str(e["data"])),
                    timeout=9,
                )
                st_p, _, p_state = gw.req("GET", "/api/permissions")
                assert st_p == 200 and len(p_state.get("pending", [])) == 0
                st_a, _, a_body = gw.req("GET", f"/api/permissions/audit?source=timeout&q=sleep-timeout-{t_action}")
                assert st_a == 200 and a_body.get("filtered", 0) >= 1
                to_entry = a_body["items"][0]
                assert to_entry.get("decision_source") == "timeout"
                assert isinstance(to_entry.get("duration_ms"), int) and to_entry["duration_ms"] >= 4000, f"Unexpected timeout duration_ms: {to_entry}"

            # 7) Non-project modes regression (bypass, deny, fail_fast)
            for mode in ("bypass", "deny", "fail_fast"):
                assert gw.req("POST", "/api/permissions/mode", {"mode": mode})[0] == 200
                st_s, _, s_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": f"mode-{mode}", "summary": f"echo {mode}"},
                )
                if mode == "fail_fast":
                    assert st_s in (403, 409) and isinstance(s_body, dict) and s_body.get("error", {}).get("code") == "BLOCKED"
                else:
                    assert st_s == 200 and s_body.get("pending") is not True
        finally:
            sse.close()
            gw.close()

    return "config bounds, aliases, concurrent pending, save_rule(allow+skip), timeout skip/block + duration_ms, non-project modes verified"


def test_ac3_rules_security_boundaries_put_validation_multi_target_and_persistence():
    with tempfile.TemporaryDirectory(prefix="tt186-ac3-") as tmp:
        home = Path(tmp) / "persist"
        gw = GatewayRunner(home, api_key="secret-ac3")
        try:
            # 1) Auth on rules endpoints
            assert gw.req("GET", "/api/permissions/rules", use_auth=False)[0] == 401

            # 2) Path security validation rejections (17 attack vectors) on POST
            bad_paths = [
                "E:\\Proj\\x00bad".replace("\\x00", "\x00"),
                "E:\\Proj\\line\nbreak",
                "E:\\Proj\\tab\there",
                "E:\\Proj\\cr\rhere",
                "E:\\Proj\\esc\x1bhere",
                r"E:\Proj\..\Secret",
                "E:/Proj/../Secret",
                r"E:\Proj\..",
                r"\\server\share\dir",
                "//server/share/dir",
                r"\\?\C:\Proj",
                r"\\.\PhysicalDrive0",
                r".\Proj",
                r"Proj\sub",
                "relative/path",
                "C:relative",
                r"\only-backslash",
            ]
            for bp in bad_paths:
                st, _, body = gw.req(
                    "POST",
                    "/api/permissions/rules",
                    {
                        "name": "bad-path",
                        "kind": "connect_folders",
                        "path_prefix": bp,
                        "action": "allow",
                    },
                )
                assert st == 400, f"POST path {bp!r} MUST be 400, got {st}: {body}"

            # 3) Create allow rule for E:\Proj
            st, _, r1 = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-proj",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\Proj",
                    "action": "allow",
                    "priority": 100,
                    "reason": "项目根目录放行",
                },
            )
            assert st in (200, 201), f"Create allow-proj failed: {st} {r1}"
            r1_id = (r1.get("rule") or r1).get("id")
            assert r1_id

            # PUT path traversal bypass check!
            for bad_put_path in (r"E:\Proj\..\Escape", r"\\server\share", "relative/dir"):
                st_p, _, p_body = gw.req(
                    "PUT",
                    f"/api/permissions/rules/{r1_id}",
                    {
                        "name": "allow-proj",
                        "kind": "connect_folders",
                        "path_prefix": bad_put_path,
                        "action": "allow",
                        "priority": 100,
                        "enabled": True,
                    },
                )
                assert st_p == 400, f"PUT path {bad_put_path!r} MUST be rejected with 400, got {st_p}: {p_body}"

            # Strict directory boundary & case/slash normalization
            for ok_target in (r"E:\Proj", r"E:\Proj\sub\file.rs", "e:/proj/SubDir"):
                st, _, body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {
                        "kind": "connect_folders",
                        "title": "关联文件夹",
                        "summary": f"允许访问以下文件夹： • {ok_target}",
                        "timeout_secs": 30,
                    },
                )
                assert st == 200 and body.get("pending") is not True
                assert (body.get("audit") or body).get("decision_source") == "rule"

            # E:\Project2 must NOT match E:\Proj
            st, _, sib_body = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\Project2\secret",
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and sib_body.get("pending") is True, f"E:\\Project2 falsely matched E:\\Proj: {sib_body}"
            gw.req("POST", f"/api/permissions/{sib_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 4) Multi-target security: allow requires ALL; skip/ask takes effect if ANY matches
            st, _, multi_allow = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\OutsideDir\b",
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and multi_allow.get("pending") is True
            gw.req("POST", f"/api/permissions/{multi_allow['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # Multi-target BOTH inside E:\Proj -> auto-allow!
            st, _, multi_both_ok = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\Proj\b",
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and multi_both_ok.get("pending") is not True
            assert (multi_both_ok.get("audit") or multi_both_ok).get("decision_source") == "rule"

            # Add skip rule for E:\DangerDir -> ANY target match triggers skip
            st, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "skip-danger",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\DangerDir",
                    "action": "skip",
                    "priority": 200,
                    "reason": "禁止访问危险目录",
                },
            )
            assert st in (200, 201)
            st, _, multi_skip = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\DangerDir\x",
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and multi_skip.get("pending") is not True
            ms_audit = multi_skip.get("audit") or multi_skip
            assert ms_audit.get("decision_source") == "rule"
            assert ms_audit.get("decision") in ("skip", "denied", "skipped") or multi_skip.get("decision") == "skip"

            # Priority & ask rule overriding allow rule
            st, _, r_ask = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "ask-sensitive",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\Proj\Sensitive",
                    "action": "ask",
                    "priority": 10,
                    "reason": "敏感子目录强制人工审批",
                },
            )
            assert st in (200, 201)
            r_ask_id = (r_ask.get("rule") or r_ask).get("id")

            st, _, ask_body = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\Proj\Sensitive\key.pem",
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and ask_body.get("pending") is True
            gw.req("POST", f"/api/permissions/{ask_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # Disable ask rule via PUT -> lower-priority allow takes over
            st, _, _ = gw.req(
                "PUT",
                f"/api/permissions/rules/{r_ask_id}",
                {
                    "name": "ask-sensitive",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\Proj\Sensitive",
                    "action": "ask",
                    "priority": 10,
                    "enabled": False,
                    "reason": "敏感子目录强制人工审批",
                },
            )
            assert st == 200
            st, _, after_dis = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "关联文件夹",
                    "summary": r"允许访问以下文件夹： • E:\Proj\Sensitive\key.pem",
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and after_dis.get("pending") is not True

            # Command keyword rule + kind isolation (must NOT match connect_folders)
            st, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "block-rm",
                    "kind": "run_command",
                    "command_contains": "rm -rf",
                    "action": "skip",
                    "priority": 5,
                    "reason": "禁止破坏性删除命令",
                },
            )
            assert st in (200, 201)
            st, _, cmd_hit = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "bash -c 'rm -rf /tmp/demo'", "timeout_secs": 30},
            )
            assert st == 200 and cmd_hit.get("pending") is not True
            assert (cmd_hit.get("audit") or cmd_hit).get("decision_source") == "rule"

            # Delete nonexistent rule -> 404
            assert gw.req("DELETE", "/api/permissions/rules/nonexistent-rule-id")[0] == 404

            # 5) Concurrent writes + atomic file verification (no .gb-tmp-* residue)
            def worker(idx):
                return gw.req(
                    "POST",
                    "/api/permissions/rules",
                    {
                        "name": f"conc-rule-{idx}",
                        "kind": "run_command",
                        "command_contains": f"conc-cmd-{idx}",
                        "action": "allow",
                        "priority": 50 + idx,
                    },
                )[0]

            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
                codes = list(ex.map(worker, range(12)))
            assert all(c in (200, 201) for c in codes), f"Concurrent writes failed: {codes}"

            assert gw.rules_path.exists() and gw.audit_path.exists()
            assert isinstance(json.loads(gw.rules_path.read_text(encoding="utf-8")), (list, dict))
            assert isinstance(json.loads(gw.audit_path.read_text(encoding="utf-8")), (list, dict))
            tmp_files = [p.name for p in home.iterdir() if ".gb-tmp-" in p.name]
            assert not tmp_files, f"Temp file residue: {tmp_files}"

            count_before = len(gw.req("GET", "/api/permissions/rules")[2].get("rules", []))
            audit_total_before = gw.req("GET", "/api/permissions/audit")[2].get("total", 0)
        finally:
            gw.close()

        # 6) Restart gateway -> verify persistence
        gw2 = GatewayRunner(home, api_key="secret-ac3")
        try:
            rules_after = gw2.req("GET", "/api/permissions/rules")[2]
            assert len(rules_after.get("rules", [])) == count_before
            audit_after = gw2.req("GET", "/api/permissions/audit")[2]
            assert audit_after.get("total", 0) == audit_total_before and audit_total_before > 0

            st, _, hit_after = gw2.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "rm -rf /tmp/x", "timeout_secs": 30},
            )
            assert st == 200 and hit_after.get("pending") is not True
        finally:
            gw2.close()

    return "17 unsafe paths rejected on POST+PUT, boundary, multi-target, priority/disable, cmd rule, 12x concurrent atomic write & restart persistence verified"


def test_ac4_audit_filters_limit_clear_and_compat():
    with tempfile.TemporaryDirectory(prefix="tt186-ac4-") as tmp:
        home = Path(tmp) / "audit"
        gw = GatewayRunner(home, api_key="secret-ac4")
        try:
            st, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "审计规则Alpha",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\AuditAlpha",
                    "action": "allow",
                    "priority": 10,
                    "reason": "Alpha目录自动放行",
                },
            )
            assert st in (200, 201)
            for i in range(3):
                assert gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {
                        "kind": "connect_folders",
                        "title": f"Alpha-{i}",
                        "summary": f"允许访问以下文件夹： • E:\\AuditAlpha\\p{i}",
                        "timeout_secs": 30,
                    },
                )[0] == 200

            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            assert gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "BypassCmd", "summary": "echo hello-audit-keyword"},
            )[0] == 200

            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200
            st, _, perm_compat = gw.req("GET", "/api/permissions")
            assert st == 200
            for k in ("permission_mode", "project_timeout_secs", "timeout_action", "pending", "rules", "audit", "auto_approved_total", "auto_skipped_total"):
                assert k in perm_compat, f"GET /api/permissions missing '{k}'"

            st, _, all_a = gw.req("GET", "/api/permissions/audit")
            assert st == 200
            total = all_a["total"]
            assert total == 4, f"Expected total=4, got {total}"
            rule_entries = [x for x in all_a["items"] if x.get("decision_source") == "rule"]
            assert len(rule_entries) == 3
            sample = rule_entries[0]
            for fld in ("decision_source", "reason", "matched_rule_id", "matched_rule_name", "duration_ms"):
                assert fld in sample, f"Audit entry missing '{fld}': {sample}"
            assert sample["matched_rule_name"] == "审计规则Alpha"

            # Combined filter + limit truncation accuracy: total=4, filtered=3, items=2
            st, _, f1 = gw.req("GET", "/api/permissions/audit?source=rule&kind=connect_folders&limit=2")
            assert st == 200
            assert f1["total"] == 4, f"f1 total={f1['total']}"
            assert f1["filtered"] == 3, f"f1 filtered={f1['filtered']} (expected 3 pre-limit matches)"
            assert len(f1["items"]) == 2, f"f1 items={len(f1['items'])}"

            # Filter by decision + mode + case-insensitive q
            st, _, f2 = gw.req("GET", "/api/permissions/audit?decision=allow&mode=bypass&q=HELLO-AUDIT-KEYWORD")
            assert st == 200 and f2["filtered"] == 1 and len(f2["items"]) == 1

            # Non-matching filter returns filtered=0, total=4
            st, _, f3 = gw.req("GET", "/api/permissions/audit?q=nonexistent-needle-xyz")
            assert st == 200 and f3["total"] == 4 and f3["filtered"] == 0 and len(f3["items"]) == 0

            # DELETE /api/permissions/audit auth + clear + restart persistence
            assert gw.req("DELETE", "/api/permissions/audit", use_auth=False)[0] == 401
            assert gw.req("DELETE", "/api/permissions/audit")[0] == 200
            st, _, after_del = gw.req("GET", "/api/permissions/audit")
            assert st == 200 and after_del["total"] == 0 and after_del["filtered"] == 0 and len(after_del["items"]) == 0
        finally:
            gw.close()

        gw2 = GatewayRunner(home, api_key="secret-ac4")
        try:
            st, _, after_restart = gw2.req("GET", "/api/permissions/audit")
            assert st == 200 and after_restart["total"] == 0
        finally:
            gw2.close()

    return "extended AuditEntry fields, combined filters + limit pre-truncation filtered=3, empty match, DELETE clear + restart persistence, /api/permissions compat verified"


if __name__ == "__main__":
    only = set(a.lower() for a in sys.argv[1:])
    cases = [
        ("ac1", "AC1: SSE auth, CORS, snapshot, Last-Event-ID & slow-consumer lag", test_ac1_sse_auth_cors_reconnect_and_lag),
        ("ac2", "AC2: Pending prompt, config bounds, aliases, concurrent pending, save_rule, timeouts & modes", test_ac2_pending_config_decision_aliases_save_rule_timeouts_and_concurrent),
        ("ac3", "AC3: Rules CRUD, 17 unsafe paths (POST+PUT), boundary, multi-target, concurrency & persistence", test_ac3_rules_security_boundaries_put_validation_multi_target_and_persistence),
        ("ac4", "AC4: Audit multi-filters, limit filtered count, DELETE clear & /api/permissions compat", test_ac4_audit_filters_limit_clear_and_compat),
    ]
    for key, label, fn in cases:
        if not only or key in only:
            run_case(label, fn)

    print("\n=== SUMMARY ===", flush=True)
    failed = [r for r in results if r[1] != "PASS"]
    for name, status, detail in results:
        print(f"  {status}: {name} -> {detail}")
    sys.exit(1 if failed else 0)
