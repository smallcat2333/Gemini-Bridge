import base64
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
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TT197_BIN = REPO_ROOT / "target" / "tt197" / "debug" / "gemini-bridge.exe"


def find_gateway_bin() -> Path:
    if TT197_BIN.exists():
        return TT197_BIN
    raise FileNotFoundError(f"Expected isolated TT197 binary at {TT197_BIN}")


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
    def __init__(
        self,
        home: Path,
        api_key: str | None = "tt197-secret",
        perm_mode: str = "project",
        rules_path: Path | None = None,
        audit_path: Path | None = None,
    ):
        self.home = home
        self.home.mkdir(parents=True, exist_ok=True)
        self.port = pick_free_port()
        self.mock_cdp = start_mock_cdp()
        self.cdp_port = self.mock_cdp.server_address[1]
        self.api_key = api_key
        self.rules_path = rules_path or (self.home / "permission-rules.json")
        self.audit_path = audit_path or (self.home / "permission-audit.json")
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
