import base64
import concurrent.futures
import hashlib
import http.client
import json
import os
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TT192_BIN = REPO_ROOT / "target" / "tt192" / "debug" / "gemini-bridge.exe"


def find_gateway_bin() -> Path:
    if TT192_BIN.exists():
        return TT192_BIN
    raise FileNotFoundError(f"Expected isolated TT192 binary at {TT192_BIN}")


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
    def __init__(self, home: Path, api_key: str | None = "tt192-secret", perm_mode: str = "project"):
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

        local_bin = self.home / "gemini-bridge.exe"
        if not local_bin.exists():
            shutil.copy2(find_gateway_bin(), local_bin)

        args = [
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

    def drain_events(self, wait_secs: float = 0.25) -> list[dict]:
        end = time.time() + wait_secs
        collected = []
        while time.time() < end:
            try:
                collected.append(self.events.get(timeout=max(0.02, end - time.time())))
            except queue.Empty:
                break
        return collected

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
        results.append((name, "PASS", f"{elapsed:.2f}s ; {detail}"))
        print(f"[PASS] {name} ({elapsed:.2f}s): {detail}", flush=True)
    except Exception as exc:
        elapsed = time.time() - t0
        tb = traceback.format_exc()
        results.append((name, "FAIL", f"{elapsed:.2f}s ; {exc}"))
        print(f"[FAIL] {name} ({elapsed:.2f}s): {exc}\n{tb}", flush=True)


def test_ac1_sse_auth_cors_sequence_monotonicity_and_lag():
    with tempfile.TemporaryDirectory(prefix="tt192-ac1-") as tmp:
        gw = GatewayRunner(Path(tmp) / "auth", api_key="secret-ac1")
        try:
            # 1) Auth rejections
            for hdrs, desc in (
                ({}, "no key"),
                ({"Authorization": "Bearer wrong"}, "bad bearer"),
                ({"x-api-key": "wrong"}, "bad x-api-key"),
            ):
                c = SseClient(gw.port, headers=hdrs)
                assert c.status_code == 401, f"Expected 401 for {desc}, got {c.status_code}"
                c.close()

            # x-api-key auth + initial snapshot schema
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

            # 2) Bearer auth + live events sequence monotonicity
            c_b = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1"})
            assert c_b.status_code == 200
            snap_b = c_b.next_event(timeout=5)
            assert snap_b["event"] == "snapshot"
            seen_ids = []
            if snap_b["id"] is not None and str(snap_b["id"]).isdigit():
                seen_ids.append(int(snap_b["id"]))

            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            ev_m1, _ = c_b.wait_for(lambda e: e["event"] == "permission_mode_changed")
            seen_ids.append(int(ev_m1["id"]))

            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200
            ev_m2, _ = c_b.wait_for(lambda e: e["event"] == "permission_mode_changed")
            seen_ids.append(int(ev_m2["id"]))

            st, _, sim_ev = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "SSE序号校验", "summary": "echo sse-seq", "timeout_secs": 30},
            )
            assert st == 200 and sim_ev.get("pending") is True
            pid_seq = sim_ev["prompt"]["id"]
            ev_pend, _ = c_b.wait_for(lambda e: e["event"] == "permission_pending")
            seen_ids.append(int(ev_pend["id"]))

            assert gw.req("POST", f"/api/permissions/{pid_seq}/decision", {"decision": "skip", "reason": "seq"})[0] == 200
            ev_res, _ = c_b.wait_for(lambda e: e["event"] == "permission_resolved")
            seen_ids.append(int(ev_res["id"]))

            for idx in range(1, len(seen_ids)):
                assert seen_ids[idx] >= seen_ids[idx - 1], f"Non-monotonic SSE event IDs: {seen_ids}"
            assert seen_ids[-1] > seen_ids[0] or len(seen_ids) >= 4, f"Expected advancing IDs: {seen_ids}"
            last_id = seen_ids[-1]
            c_b.close()

            # 3) Disconnect -> multi-step state mutations -> Last-Event-ID reconnect without stale overwrite
            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200
            st_r, _, r_resp = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "reconnect-rule-tt192",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\TT192ReconnectSafe",
                    "action": "allow",
                    "priority": 10,
                },
            )
            assert st_r in (200, 201), f"Create rule failed: {st_r} {r_resp}"
            st_p, _, p_resp = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "重连挂起项", "summary": "echo after-disc", "timeout_secs": 40},
            )
            assert st_p == 200 and p_resp.get("pending") is True
            rec_pid = p_resp["prompt"]["id"]

            c_rec = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1", "Last-Event-ID": str(last_id)})
            assert c_rec.status_code == 200
            ev_first = c_rec.next_event(timeout=5)
            assert ev_first["event"] == "snapshot", f"Reconnect must start with snapshot, got {ev_first}"
            snap_data = ev_first["data"]
            assert snap_data.get("permission_mode") == "project", f"Expected mode=project in snapshot: {snap_data}"
            assert any(r.get("name") == "reconnect-rule-tt192" for r in snap_data.get("rules", []))
            assert any(p.get("id") == rec_pid for p in snap_data.get("pending", []))

            snap_id = int(ev_first["id"]) if (ev_first["id"] is not None and str(ev_first["id"]).isdigit()) else last_id
            queued = c_rec.drain_events(0.35)
            for qev in queued:
                if qev["id"] is not None and str(qev["id"]).isdigit():
                    assert int(qev["id"]) >= snap_id, f"Stale event ID {qev['id']} emitted after snapshot ID {snap_id}: {qev}"
                if qev["event"] == "permission_mode_changed" and isinstance(qev["data"], dict):
                    mode_val = qev["data"].get("permission_mode") or qev["data"].get("mode")
                    assert mode_val != "bypass", f"Stale bypass mode replayed after project snapshot: {qev}"

            # Live event after reconnect must advance ID cleanly
            assert gw.req("POST", f"/api/permissions/{rec_pid}/decision", {"decision": "skip", "reason": "cleanup"})[0] == 200
            ev_after, _ = c_rec.wait_for(lambda e: e["event"] == "permission_resolved")
            if ev_after["id"] is not None and str(ev_after["id"]).isdigit():
                assert int(ev_after["id"]) > snap_id, f"Expected live event id > {snap_id}, got {ev_after['id']}"
            c_rec.close()

            # 4) Invalid / future Last-Event-ID resilience
            for bad_id in ("not-a-number", "0", "-5", "9999999999"):
                c_inv = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1", "Last-Event-ID": bad_id})
                assert c_inv.status_code == 200, f"Last-Event-ID={bad_id} failed: {c_inv.status_code}"
                assert c_inv.next_event(timeout=5)["event"] == "snapshot"
                c_inv.close()

            # 5) Slow consumer lag recovery (220 burst events)
            c_slow = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac1"}, read_paused=True)
            assert c_slow.status_code == 200
            conn = http.client.HTTPConnection("127.0.0.1", gw.port, timeout=10)
            conn.connect()
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            hdrs_ka = {"Authorization": "Bearer secret-ac1", "Content-Type": "application/json", "Connection": "keep-alive"}
            for i in range(220):
                m = "bypass" if i % 2 == 0 else "project"
                conn.request("POST", "/api/permissions/mode", body=json.dumps({"mode": m}), headers=hdrs_ka)
                r = conn.getresponse()
                r.read()
                assert r.status == 200
            conn.close()
            c_slow.resume()
            time.sleep(0.4)
            st, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "post-lag-tt192",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\TT192PostLag",
                    "action": "allow",
                    "priority": 20,
                },
            )
            assert st in (200, 201)
            _, seen_lag = c_slow.wait_for(
                lambda e: e["event"] == "permission_rules_changed"
                or (
                    e["event"] == "snapshot"
                    and any(
                        r.get("name") == "post-lag-tt192"
                        for r in (e["data"].get("rules", []) if isinstance(e["data"], dict) else [])
                    )
                ),
                timeout=8,
            )
            assert sum(1 for e in seen_lag if e["event"] == "snapshot") >= 1
            c_slow.close()
        finally:
            gw.close()

        # 6) No-api-key CORS origin protection
        gw_noauth = GatewayRunner(Path(tmp) / "noauth", api_key=None)
        try:
            for untrusted in ("https://evil.example", "http://127.0.0.1:1420"):
                c_evil = SseClient(gw_noauth.port, headers={"Origin": untrusted})
                assert c_evil.status_code == 403, f"Untrusted origin {untrusted} must be 403, got {c_evil.status_code}"
                c_evil.close()
            for trusted in ("http://tauri.localhost", "tauri://localhost", f"http://127.0.0.1:{gw_noauth.port}"):
                c_ok = SseClient(gw_noauth.port, headers={"Origin": trusted})
                assert c_ok.status_code == 200, f"Trusted origin {trusted} must be 200, got {c_ok.status_code}"
                assert c_ok.next_event(timeout=5)["event"] == "snapshot"
                c_ok.close()
        finally:
            gw_noauth.close()

    return "401/200 auth, CORS 403/200, monotonic event IDs, Last-Event-ID non-overwrite reconnect, 220-event lag resync verified"


def test_ac2_pending_config_aliases_exact_cmd_save_rule_timeouts_and_modes():
    with tempfile.TemporaryDirectory(prefix="tt192-ac2-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-ac2")
        sse = SseClient(gw.port, headers={"Authorization": "Bearer secret-ac2"})
        try:
            _ = sse.next_event(timeout=5)

            # 1) Config auth & boundary validation (5..600s, skip/block)
            assert gw.req("POST", "/api/permissions/config", {"project_timeout_secs": 30}, use_auth=False)[0] == 401
            for bad_secs in (0, 4, 601, 9999):
                st, _, body = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": bad_secs})
                assert st == 400, f"project_timeout_secs={bad_secs} must be 400, got {st}: {body}"
            assert gw.req("POST", "/api/permissions/config", {"timeout_action": "auto_allow"})[0] == 400
            for ok_secs in (5, 600, 30):
                st, _, body = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": ok_secs, "timeout_action": "skip"})
                assert st == 200 and body.get("project_timeout_secs") == ok_secs

            # 2) Simulate auth & decision aliases (deny / reject)
            assert gw.req("POST", "/api/permissions/simulate", {"kind": "connect_folders", "summary": "x"}, use_auth=False)[0] == 401
            for alias in ("deny", "reject"):
                st_s, _, sim_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": f"别名-{alias}", "summary": f"echo alias-{alias}", "timeout_secs": 30},
                )
                assert st_s == 200 and sim_body.get("pending") is True
                prompt = sim_body["prompt"]
                pid = prompt["id"]
                assert prompt.get("timeout_secs") == 30 and prompt.get("expires_at")
                now_ms = int(time.time() * 1000)
                assert isinstance(prompt.get("expires_at_ms"), int) and now_ms + 15000 < prompt["expires_at_ms"] < now_ms + 45000
                sse.wait_for(lambda e: e["event"] == "permission_pending", timeout=6)

                assert gw.req("POST", f"/api/permissions/{pid}/decision", {"decision": alias, "reason": f"原因-{alias}"})[0] == 200
                sse.wait_for(lambda e: e["event"] == "permission_resolved", timeout=6)
                st_a, _, a_body = gw.req("GET", f"/api/permissions/audit?q=alias-{alias}")
                assert st_a == 200 and a_body.get("filtered", 0) >= 1
                assert a_body["items"][0].get("decision_source") == "manual"
                assert gw.req("POST", f"/api/permissions/{pid}/decision", {"decision": "allow"})[0] == 404

            assert gw.req("POST", "/api/permissions/nonexistent-999/decision", {"decision": "allow"})[0] == 404
            assert gw.req("POST", "/api/permissions/nonexistent-999/decision", {"decision": "maybe"})[0] == 400

            # 3) Concurrent multiple pending items
            _, _, sm1 = gw.req("POST", "/api/permissions/simulate", {"kind": "run_command", "title": "并发1", "summary": "echo c1", "timeout_secs": 40})
            _, _, sm2 = gw.req("POST", "/api/permissions/simulate", {"kind": "run_command", "title": "并发2", "summary": "echo c2", "timeout_secs": 20})
            id1, id2 = sm1["prompt"]["id"], sm2["prompt"]["id"]
            assert gw.req("POST", f"/api/permissions/{id2}/decision", {"decision": "allow", "reason": "放行2"})[0] == 200
            assert [x["id"] for x in gw.req("GET", "/api/permissions")[2].get("pending", [])] == [id1]
            assert gw.req("POST", f"/api/permissions/{id1}/decision", {"decision": "skip", "reason": "跳过1"})[0] == 200

            # 4) save_rule for connect_folders (allow & skip) + boundary safety
            _, _, sim_fa = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "关联目录", "summary": r"允许访问以下文件夹： • E:\TT192SaveAllow", "timeout_secs": 30},
            )
            assert gw.req(
                "POST",
                f"/api/permissions/{sim_fa['prompt']['id']}/decision",
                {"decision": "allow", "reason": "记住目录放行", "save_rule": {"enabled": True}},
            )[0] == 200
            _, _, hit_fa = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "关联目录", "summary": r"允许访问以下文件夹： • E:\TT192SaveAllow\sub", "timeout_secs": 30},
            )
            assert hit_fa.get("pending") is not True and (hit_fa.get("audit") or hit_fa).get("decision_source") == "rule"

            _, _, sim_fs = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "关联目录", "summary": r"允许访问以下文件夹： • E:\TT192SaveSkip", "timeout_secs": 30},
            )
            assert gw.req(
                "POST",
                f"/api/permissions/{sim_fs['prompt']['id']}/decision",
                {"decision": "skip", "reason": "记住目录拒绝", "save_rule": {"enabled": True}},
            )[0] == 200
            _, _, hit_fs = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "关联目录", "summary": r"允许访问以下文件夹： • E:\TT192SaveSkip\child", "timeout_secs": 30},
            )
            assert hit_fs.get("pending") is not True and (hit_fs.get("audit") or hit_fs).get("decision_source") == "rule"

            # 5) save_rule for run_command: exact command matches, chained malicious command MUST NOT auto-allow!
            st_c, _, sim_cmd = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "git status --short", "timeout_secs": 30},
            )
            assert st_c == 200 and sim_cmd.get("pending") is True
            st_cd, _, cd_body = gw.req(
                "POST",
                f"/api/permissions/{sim_cmd['prompt']['id']}/decision",
                {"decision": "allow", "reason": "沉淀精确命令规则", "save_rule": {"enabled": True}},
            )
            assert st_cd == 200, f"save_rule on run_command failed: {st_cd} {cd_body}"

            # Exact command hits saved rule
            st_ch, _, hit_cmd = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "git status --short", "timeout_secs": 30},
            )
            assert st_ch == 200 and hit_cmd.get("pending") is not True, f"Exact saved command did not hit rule: {hit_cmd}"
            assert (hit_cmd.get("audit") or hit_cmd).get("decision_source") == "rule"

            # Chained command injection MUST NOT be auto-allowed by the saved rule for 'git status --short'!
            st_inj, _, inj_cmd = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "git status --short && rm -rf /", "timeout_secs": 30},
            )
            assert st_inj == 200 and inj_cmd.get("pending") is True, (
                f"SECURITY DEFECT: save_rule for 'git status --short' falsely auto-allowed chained 'git status --short && rm -rf /': {inj_cmd}"
            )
            assert gw.req("POST", f"/api/permissions/{inj_cmd['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})[0] == 200

            # 6) Timeout auto-handling: skip & block (5s)
            for t_action in ("skip", "block"):
                assert gw.req("POST", "/api/permissions/config", {"project_timeout_secs": 5, "timeout_action": t_action})[0] == 200
                st_to, _, to_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": f"超时-{t_action}", "summary": f"tt192-timeout-{t_action}"},
                )
                assert st_to == 200 and to_body.get("pending") is True
                to_pid = to_body["prompt"]["id"]
                sse.wait_for(
                    lambda e: e["event"] == "permission_resolved"
                    and (e["data"].get("id") == to_pid or f"tt192-timeout-{t_action}" in str(e["data"])),
                    timeout=9,
                )
                assert len(gw.req("GET", "/api/permissions")[2].get("pending", [])) == 0
                st_a, _, a_body = gw.req("GET", f"/api/permissions/audit?source=timeout&q=tt192-timeout-{t_action}")
                assert st_a == 200 and a_body.get("filtered", 0) >= 1
                to_entry = a_body["items"][0]
                assert to_entry.get("decision_source") == "timeout"
                assert isinstance(to_entry.get("duration_ms"), int) and to_entry["duration_ms"] >= 4000
                assert gw.req("POST", f"/api/permissions/{to_pid}/decision", {"decision": "allow"})[0] == 404

            # 7) Non-project modes regression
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

    return "config bounds, aliases, concurrent pending, folder+exact-cmd save_rule (injection blocked), timeout skip/block, non-project modes verified"


def test_ac3_rules_security_multi_target_priority_and_atomic_persistence():
    with tempfile.TemporaryDirectory(prefix="tt192-ac3-") as tmp:
        home = Path(tmp) / "persist"
        gw = GatewayRunner(home, api_key="secret-ac3")
        try:
            # 1) Auth on rules endpoints
            assert gw.req("GET", "/api/permissions/rules", use_auth=False)[0] == 401
            assert gw.req("POST", "/api/permissions/rules", {"name": "x", "kind": "run_command", "command_contains": "ls", "action": "allow"}, use_auth=False)[0] == 401

            # 2) 18 malicious path_prefix vectors on POST
            bad_paths = [
                "E:\\Proj\\x00bad".replace("\\x00", "\x00"),
                "E:\\Proj\\line\nbreak",
                "E:\\Proj\\tab\there",
                "E:\\Proj\\cr\rhere",
                "E:\\Proj\\esc\x1bhere",
                "E:\\Proj\\del\x7fhere",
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
                    {"name": "bad-path", "kind": "connect_folders", "path_prefix": bp, "action": "allow"},
                )
                assert st == 400, f"POST path {bp!r} MUST be 400, got {st}: {body}"

            # 3) Create allow rule for E:\Proj & check PUT unsafe path rejections
            st, _, r1 = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-proj",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\Proj",
                    "action": "allow",
                    "priority": 100,
                    "reason": "项目主目录放行",
                },
            )
            assert st in (200, 201), f"Create allow-proj failed: {st} {r1}"
            r1_id = (r1.get("rule") or r1).get("id")
            assert r1_id

            for bad_put in (r"E:\Proj\..\Escape", r"\\server\share", "relative/dir", "E:\\Proj\x00nul"):
                st_p, _, p_body = gw.req(
                    "PUT",
                    f"/api/permissions/rules/{r1_id}",
                    {"name": "allow-proj", "kind": "connect_folders", "path_prefix": bad_put, "action": "allow", "priority": 100, "enabled": True},
                )
                assert st_p == 400, f"PUT path {bad_put!r} MUST be 400, got {st_p}: {p_body}"

            # Strict directory boundary + slash/case normalization
            for ok_target in (r"E:\Proj", r"E:\Proj\sub\file.rs", "e:/proj/SubDir"):
                st, _, body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": "关联文件夹", "summary": f"允许访问以下文件夹： • {ok_target}", "timeout_secs": 30},
                )
                assert st == 200 and body.get("pending") is not True
                assert (body.get("audit") or body).get("decision_source") == "rule"

            for sib_target in (r"E:\Project2\secret", r"E:\Proj.bak\file"):
                st, _, sib_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": "关联文件夹", "summary": f"允许访问以下文件夹： • {sib_target}", "timeout_secs": 30},
                )
                assert st == 200 and sib_body.get("pending") is True, f"{sib_target} falsely matched E:\\Proj: {sib_body}"
                gw.req("POST", f"/api/permissions/{sib_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 4) Multi-target security: partial allow stays pending; full allow under E:\Proj hits; skip/ask ANY target wins
            st, _, partial = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "多目录", "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\OutsideDir\b", "timeout_secs": 30},
            )
            assert st == 200 and partial.get("pending") is True
            gw.req("POST", f"/api/permissions/{partial['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            st, _, both_ok = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "多目录", "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\Proj\b", "timeout_secs": 30},
            )
            assert st == 200 and both_ok.get("pending") is not True
            assert (both_ok.get("audit") or both_ok).get("decision_source") == "rule"

            # skip rule on ANY target overrides allow
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "skip-danger", "kind": "connect_folders", "path_prefix": r"E:\DangerDir", "action": "skip", "priority": 50},
            )[0] in (200, 201)
            st, _, multi_skip = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "多目录", "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\DangerDir\x", "timeout_secs": 30},
            )
            assert st == 200 and multi_skip.get("pending") is not True
            ms_audit = multi_skip.get("audit") or multi_skip
            assert ms_audit.get("decision_source") == "rule"
            assert ms_audit.get("decision") in ("skip", "denied", "skipped") or multi_skip.get("decision") == "skip"

            # ask rule with higher priority (priority=10) overrides allow (priority=100)
            st, _, r_ask = gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "ask-sensitive", "kind": "connect_folders", "path_prefix": r"E:\Proj\Sensitive", "action": "ask", "priority": 10},
            )
            assert st in (200, 201)
            r_ask_id = (r_ask.get("rule") or r_ask).get("id")
            st, _, ask_hit = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "多目录", "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\Proj\Sensitive\key.pem", "timeout_secs": 30},
            )
            assert st == 200 and ask_hit.get("pending") is True
            gw.req("POST", f"/api/permissions/{ask_hit['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # Disable ask rule via PUT -> lower-priority allow takes over
            assert gw.req(
                "PUT",
                f"/api/permissions/rules/{r_ask_id}",
                {"name": "ask-sensitive", "kind": "connect_folders", "path_prefix": r"E:\Proj\Sensitive", "action": "ask", "priority": 10, "enabled": False},
            )[0] == 200
            st, _, after_dis = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "关联文件夹", "summary": r"允许访问以下文件夹： • E:\Proj\Sensitive\key.pem", "timeout_secs": 30},
            )
            assert st == 200 and after_dis.get("pending") is not True

            # Equal priority tie-breaker (priority, created_at, id)
            st_t1, _, rt1 = gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "tie-first-allow", "kind": "connect_folders", "path_prefix": r"E:\TieDir", "action": "allow", "priority": 30},
            )
            time.sleep(0.02)
            st_t2, _, rt2 = gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "tie-second-skip", "kind": "connect_folders", "path_prefix": r"E:\TieDir", "action": "skip", "priority": 30},
            )
            assert st_t1 in (200, 201) and st_t2 in (200, 201)
            _, _, tie_res = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "同优先级测试", "summary": r"允许访问以下文件夹： • E:\TieDir\doc.md", "timeout_secs": 30},
            )
            tie_audit = tie_res.get("audit") or tie_res
            assert tie_audit.get("matched_rule_name") == "tie-first-allow", f"Expected earlier rule tie-first-allow to win: {tie_res}"

            # Command keyword rule + kind isolation
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "block-rm", "kind": "run_command", "command_contains": "rm -rf", "action": "skip", "priority": 5},
            )[0] in (200, 201)
            st, _, cmd_hit = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "bash -c 'rm -rf /tmp/demo'", "timeout_secs": 30},
            )
            assert st == 200 and cmd_hit.get("pending") is not True and (cmd_hit.get("audit") or cmd_hit).get("decision_source") == "rule"
            assert gw.req("DELETE", "/api/permissions/rules/nonexistent-rule-id")[0] == 404

            # 5) Concurrent mixed rule + audit persistence stress (zero .gb-tmp-* residue)
            def mixed_worker(idx):
                if idx < 12:
                    return gw.req(
                        "POST",
                        "/api/permissions/rules",
                        {"name": f"conc-rule-{idx}", "kind": "run_command", "command_contains": f"conc-cmd-{idx}", "action": "allow", "priority": 60 + idx},
                    )[0]
                return gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": f"并发审计-{idx}", "summary": rf"允许访问以下文件夹： • E:\Proj\c{idx}", "timeout_secs": 30},
                )[0]

            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
                codes = list(ex.map(mixed_worker, range(18)))
            assert all(c in (200, 201) for c in codes), f"Concurrent mixed writes failed: {codes}"

            assert gw.rules_path.exists() and gw.audit_path.exists()
            assert isinstance(json.loads(gw.rules_path.read_text(encoding="utf-8")), (list, dict))
            assert isinstance(json.loads(gw.audit_path.read_text(encoding="utf-8")), (list, dict))
            tmp_files = [p.name for p in home.iterdir() if ".gb-tmp-" in p.name]
            assert not tmp_files, f"Temp file residue found: {tmp_files}"

            rules_count_before = len(gw.req("GET", "/api/permissions/rules")[2].get("rules", []))
            audit_total_before = gw.req("GET", "/api/permissions/audit")[2].get("total", 0)
        finally:
            gw.close()

        # 6) Restart gateway -> verify rules & audit fully persisted and active
        gw2 = GatewayRunner(home, api_key="secret-ac3")
        try:
            assert len(gw2.req("GET", "/api/permissions/rules")[2].get("rules", [])) == rules_count_before
            assert gw2.req("GET", "/api/permissions/audit")[2].get("total", 0) == audit_total_before and audit_total_before > 0
            st, _, hit_after = gw2.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "rm -rf /tmp/x", "timeout_secs": 30},
            )
            assert st == 200 and hit_after.get("pending") is not True
        finally:
            gw2.close()

    return "18 unsafe paths rejected on POST+PUT, boundaries, multi-target, priority tie-break, 18x concurrent atomic persistence & restart verified"


def test_ac4_audit_filters_limit_clear_and_restart_persistence():
    with tempfile.TemporaryDirectory(prefix="tt192-ac4-") as tmp:
        home = Path(tmp) / "audit"
        gw = GatewayRunner(home, api_key="secret-ac4")
        try:
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "审计规则Alpha", "kind": "connect_folders", "path_prefix": r"E:\AuditAlpha", "action": "allow", "priority": 10, "reason": "Alpha自动放行"},
            )[0] in (200, 201)
            for i in range(3):
                assert gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": f"Alpha-{i}", "summary": rf"允许访问以下文件夹： • E:\AuditAlpha\p{i}", "timeout_secs": 30},
                )[0] == 200

            # Manual skip entry
            _, _, sim_m = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "手工审批项", "summary": "echo manual-skip-cmd", "timeout_secs": 30},
            )
            assert gw.req("POST", f"/api/permissions/{sim_m['prompt']['id']}/decision", {"decision": "skip", "reason": "手工跳过原因核验"})[0] == 200

            # Mode bypass entry
            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            assert gw.req("POST", "/api/permissions/simulate", {"kind": "run_command", "title": "BypassCmd", "summary": "echo hello-audit-keyword"})[0] == 200
            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200

            st, _, perm_compat = gw.req("GET", "/api/permissions")
            assert st == 200
            for k in ("permission_mode", "project_timeout_secs", "timeout_action", "pending", "rules", "audit", "auto_approved_total", "auto_skipped_total"):
                assert k in perm_compat, f"GET /api/permissions missing '{k}'"

            st, _, all_a = gw.req("GET", "/api/permissions/audit")
            assert st == 200 and all_a["total"] == 5
            rule_entries = [x for x in all_a["items"] if x.get("decision_source") == "rule"]
            assert len(rule_entries) == 3
            for fld in ("decision_source", "reason", "matched_rule_id", "matched_rule_name", "duration_ms"):
                assert fld in rule_entries[0], f"Audit entry missing '{fld}'"
            assert rule_entries[0]["matched_rule_name"] == "审计规则Alpha"

            # Pre-truncation filtered count with limit=2: total=5, filtered=3, items=2
            st, _, f1 = gw.req("GET", "/api/permissions/audit?source=rule&kind=connect_folders&limit=2")
            assert st == 200 and f1["total"] == 5 and f1["filtered"] == 3 and len(f1["items"]) == 2

            # Combined decision + mode + case-insensitive q
            st, _, f2 = gw.req("GET", "/api/permissions/audit?decision=allow&mode=bypass&q=HELLO-AUDIT-KEYWORD")
            assert st == 200 and f2["filtered"] == 1 and len(f2["items"]) == 1

            # Manual source + reason q (URL-encoded UTF-8)
            q_enc = urllib.parse.quote("手工跳过原因核验")
            st, _, f_man = gw.req("GET", f"/api/permissions/audit?source=manual&q={q_enc}")
            assert st == 200 and f_man["filtered"] == 1, f"f_man={f_man}"

            # Empty match
            st, _, f3 = gw.req("GET", "/api/permissions/audit?q=nonexistent-needle-xyz")
            assert st == 200 and f3["total"] == 5 and f3["filtered"] == 0 and len(f3["items"]) == 0

            # DELETE clear + auth
            assert gw.req("DELETE", "/api/permissions/audit", use_auth=False)[0] == 401
            assert gw.req("DELETE", "/api/permissions/audit")[0] == 200
            st, _, after_del = gw.req("GET", "/api/permissions/audit")
            assert st == 200 and after_del["total"] == 0 and after_del["filtered"] == 0 and len(after_del["items"]) == 0
        finally:
            gw.close()

        # Verify empty audit persists across restart AND new audit after restart persists too
        gw2 = GatewayRunner(home, api_key="secret-ac4")
        try:
            assert gw2.req("GET", "/api/permissions/audit")[2]["total"] == 0
            assert gw2.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "重启后新增", "summary": r"允许访问以下文件夹： • E:\AuditAlpha\after", "timeout_secs": 30},
            )[0] == 200
            assert gw2.req("GET", "/api/permissions/audit")[2]["total"] == 1
        finally:
            gw2.close()

    return "extended AuditEntry fields, combined filters + limit pre-truncation filtered=3/total=5, DELETE clear + restart re-append persistence verified"


if __name__ == "__main__":
    only = set(a.lower() for a in sys.argv[1:])
    cases = [
        ("ac1", "AC1: SSE auth, CORS, monotonic IDs, Last-Event-ID non-overwrite & lag resync", test_ac1_sse_auth_cors_sequence_monotonicity_and_lag),
        ("ac2", "AC2: Pending prompt, config bounds, aliases, folder+exact-cmd save_rule, timeouts & modes", test_ac2_pending_config_aliases_exact_cmd_save_rule_timeouts_and_modes),
        ("ac3", "AC3: Rules CRUD, 18 unsafe paths (POST+PUT), boundaries, multi-target, priority & persistence", test_ac3_rules_security_multi_target_priority_and_atomic_persistence),
        ("ac4", "AC4: Audit multi-filters, limit filtered count, DELETE clear & restart persistence", test_ac4_audit_filters_limit_clear_and_restart_persistence),
    ]
    for key, label, fn in cases:
        if not only or key in only:
            run_case(label, fn)

    print("\n=== SUMMARY ===", flush=True)
    failed = [r for r in results if r[1] != "PASS"]
    for name, status, detail in results:
        print(f"  {status}: {name} | {detail}")
    sys.exit(1 if failed else 0)
