"""Demand-derived black-box contract tests for Feat_261225_2 (AC1, AC2, AC4, AC5, AC6)."""
import json
import os
import socket
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO_ROOT = Path(__file__).resolve().parents[2]
WORKTREE_ROOT = REPO_ROOT.parents[1]


def find_gateway_bin() -> Path:
    env_bin = os.environ.get("GEMINI_BRIDGE_BIN")
    candidates = []
    if env_bin:
        candidates.append(Path(env_bin))
    candidates.extend([
        WORKTREE_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "release" / "gemini-bridge.exe",
        Path(tempfile.gettempdir()) / "gemini-bridge-tt133.exe",
    ])
    for c in candidates:
        if c.exists():
            return c
    raise FileNotFoundError("gemini-bridge.exe not found")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


_DIRECT_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http_req(port: int, method: str, path: str, headers=None, body=None):
    url = f"http://127.0.0.1:{port}{path}"
    hdrs = dict(headers or {})
    data = None
    if body is not None:
        data = body.encode("utf-8") if isinstance(body, str) else json.dumps(body).encode("utf-8")
        hdrs.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with _DIRECT_OPENER.open(req, timeout=15) as r:
            return r.status, r.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", errors="replace")


class RunningGateway:
    def __init__(self, cdp_port: int, api_key=None):
        self.temp_dir = tempfile.TemporaryDirectory(prefix="gb-contract-")
        self.home = Path(self.temp_dir.name)
        self.port = pick_free_port()
        log_path = self.home / "gw.log"
        self.log_f = open(log_path, "w", encoding="utf-8")
        args = [
            str(find_gateway_bin()),
            "serve",
            "--host", "127.0.0.1",
            "--port", str(self.port),
            "--cdp-port", str(cdp_port),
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
                code, _ = http_req(self.port, "GET", "/api/status")
                if code == 200:
                    return
            except Exception:
                time.sleep(0.15)
        self.stop()
        raise RuntimeError(f"gateway timeout: {log_path.read_text(encoding='utf-8')}")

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


class Feat2612252GatewayContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._pw = sync_playwright().start()
        cls.cdp_port = pick_free_port()
        cls._browser = None
        for channel in ("msedge", "chrome", None):
            try:
                kw = {"headless": True, "args": [f"--remote-debugging-port={cls.cdp_port}"]}
                if channel:
                    kw["channel"] = channel
                cls._browser = cls._pw.chromium.launch(**kw)
                break
            except Exception:
                continue
        if cls._browser is None:
            raise RuntimeError("No Chromium/Edge available for CDP fixture")
        cls.secret = "gb-contract-secret-key-98765"
        cls.gw_open = RunningGateway(cls.cdp_port, api_key=None)
        cls.gw_auth = RunningGateway(cls.cdp_port, api_key=cls.secret)

    @classmethod
    def tearDownClass(cls):
        for g in (getattr(cls, "gw_open", None), getattr(cls, "gw_auth", None)):
            if g:
                g.stop()
        if getattr(cls, "_browser", None):
            cls._browser.close()
        if getattr(cls, "_pw", None):
            cls._pw.stop()

    def test_ac1_and_ac6_static_invariants(self):
        pi_src = (REPO_ROOT / "src" / "web" / "pi_config.rs").read_text(encoding="utf-8")
        self.assertNotIn("Box::leak", pi_src, "AC1: src/web/pi_config.rs must not contain Box::leak")

        tauri_conf = json.loads((REPO_ROOT / "harness" / "src-tauri" / "tauri.conf.json").read_text(encoding="utf-8"))
        min_h = tauri_conf["app"]["windows"][0]["minHeight"]
        self.assertLessEqual(min_h, 480, f"High-DPI guard: minHeight should be <= 480, got {min_h}")

        diff = subprocess.check_output(
            ["git", "diff", "--name-only", "master...HEAD"],
            cwd=str(REPO_ROOT),
            text=True,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000),
        )
        self.assertNotIn("src/web/console.html", diff, "AC6: src/web/console.html must remain untouched")

    def test_ac1_pi_install_contract_and_non_destructive_merge(self):
        gw = self.gw_open
        code, body = http_req(gw.port, "GET", "/api/pi/status")
        self.assertEqual(code, 200, body)
        d0 = json.loads(body)
        self.assertIs(d0.get("ok"), True)
        self.assertEqual(d0.get("status"), "ok")
        self.assertIs(d0["pi"]["installed"], False)
        self.assertEqual(d0["pi"]["model_count"], len(d0["pi"]["model_ids"]))

        # Pre-seed unrelated provider
        models_path = gw.home / ".pi" / "agent" / "models.json"
        models_path.parent.mkdir(parents=True, exist_ok=True)
        models_path.write_text(
            json.dumps({
                "userMeta": "keep-me",
                "providers": {
                    "custom-provider": {
                        "baseUrl": "http://127.0.0.1:9999/v1",
                        "apiKey": "keep-key",
                        "models": [{"id": "m1"}],
                    }
                },
            }),
            encoding="utf-8",
        )

        code, body = http_req(gw.port, "POST", "/api/pi/install", body={})
        self.assertEqual(code, 200, body)
        d1 = json.loads(body)
        self.assertIs(d1.get("ok"), True)
        self.assertEqual(d1.get("status"), "ok")
        self.assertIs(d1["pi"]["installed"], True)
        self.assertGreater(d1["pi"]["model_count"], 0)
        self.assertEqual(d1["pi"]["model_count"], len(d1["pi"]["model_ids"]))

        on_disk = json.loads(models_path.read_text(encoding="utf-8"))
        self.assertEqual(on_disk["userMeta"], "keep-me")
        self.assertEqual(on_disk["providers"]["custom-provider"]["apiKey"], "keep-key")
        self.assertIn(str(gw.port), on_disk["providers"]["gemini-bridge"]["baseUrl"])

        # /api/status aligns pi_integration.model_count and auth_required: false
        code, body = http_req(gw.port, "GET", "/api/status")
        self.assertEqual(code, 200)
        st = json.loads(body)
        self.assertIs(st.get("auth_required"), False)
        self.assertIs(st["pi_integration"]["installed"], True)
        self.assertEqual(st["pi_integration"]["model_count"], len(st["pi_integration"]["model_ids"]))

    def test_ac2_api_key_auth_enforcement_and_redaction(self):
        gw = self.gw_auth
        secret = self.secret

        # /api/status is accessible without key, reports auth_required: true, and NEVER leaks secret
        code, body = http_req(gw.port, "GET", "/api/status")
        self.assertEqual(code, 200)
        self.assertNotIn(secret, body, "SECURITY: /api/status leaked API key!")
        self.assertIs(json.loads(body).get("auth_required"), True)

        protected_gets = ["/api/pi/status", "/api/traces", "/v1/models", "/api/clients/claude/status"]
        for ep in protected_gets:
            code, _ = http_req(gw.port, "GET", ep)
            self.assertEqual(code, 401, f"GET {ep} without key should be 401")
            code, _ = http_req(gw.port, "GET", ep, headers={"Authorization": "Bearer wrong", "x-api-key": "wrong"})
            self.assertEqual(code, 401, f"GET {ep} with wrong key should be 401")

        code, _ = http_req(gw.port, "POST", "/api/pi/install", body={})
        self.assertEqual(code, 401)
        code, _ = http_req(gw.port, "POST", "/api/browser/open", body={})
        self.assertEqual(code, 401)

        # Valid Bearer and x-api-key both succeed
        for ep in protected_gets:
            code, body = http_req(gw.port, "GET", ep, headers={"Authorization": f"Bearer {secret}"})
            self.assertEqual(code, 200, f"GET {ep} Bearer failed: {body}")
            code, body = http_req(gw.port, "GET", ep, headers={"x-api-key": secret})
            self.assertEqual(code, 200, f"GET {ep} x-api-key failed: {body}")

        # Authenticated Pi install writes secret into models.json
        code, body = http_req(gw.port, "POST", "/api/pi/install", headers={"Authorization": f"Bearer {secret}"}, body={})
        self.assertEqual(code, 200, body)
        self.assertIs(json.loads(body).get("ok"), True)
        on_disk = json.loads((gw.home / ".pi" / "agent" / "models.json").read_text(encoding="utf-8"))
        self.assertEqual(on_disk["providers"]["gemini-bridge"]["apiKey"], secret)

    def test_ac4_claude_code_non_destructive_merge_and_corrupt_json(self):
        gw = self.gw_open
        code, body = http_req(gw.port, "GET", "/api/clients/claude/status")
        self.assertEqual(code, 200, body)
        d0 = json.loads(body)
        self.assertIs(d0.get("ok"), True)
        self.assertIs(d0["claude"]["installed"], False)

        settings_path = gw.home / ".claude" / "settings.json"
        settings_path.parent.mkdir(parents=True, exist_ok=True)
        settings_path.write_text(
            json.dumps({
                "theme": "dark",
                "permissions": {"allow": ["Read"]},
                "env": {"CUSTOM_KEEP": "yes"},
            }),
            encoding="utf-8",
        )

        code, body = http_req(gw.port, "POST", "/api/clients/claude/install", body={"model": "gemini-4-neon"})
        self.assertEqual(code, 200, body)
        d1 = json.loads(body)
        self.assertIs(d1.get("ok"), True)
        self.assertIs(d1["claude"]["installed"], True)

        on_disk = json.loads(settings_path.read_text(encoding="utf-8"))
        self.assertEqual(on_disk["theme"], "dark")
        self.assertEqual(on_disk["permissions"], {"allow": ["Read"]})
        self.assertEqual(on_disk["env"]["CUSTOM_KEEP"], "yes")
        self.assertEqual(on_disk["env"]["ANTHROPIC_BASE_URL"], f"http://127.0.0.1:{gw.port}")
        self.assertEqual(on_disk["env"]["ANTHROPIC_MODEL"], "gemini-4-neon")

        # Corrupt JSON returns error without crashing server
        settings_path.write_text("{ broken json", encoding="utf-8")
        code, _ = http_req(gw.port, "POST", "/api/clients/claude/install", body={})
        self.assertGreaterEqual(code, 400)
        code, _ = http_req(gw.port, "GET", "/api/status")
        self.assertEqual(code, 200)

    def test_ac5_traces_compatibility_and_query_filtering(self):
        gw = self.gw_open
        code, body = http_req(gw.port, "GET", "/api/traces")
        self.assertEqual(code, 200, body)
        self.assertIsInstance(json.loads(body)["traces"], list)

        code, body = http_req(
            gw.port,
            "GET",
            "/api/traces?protocol=openai&status=ok&model=gemini-4-neon&q=hello",
        )
        self.assertEqual(code, 200, body)
        self.assertIsInstance(json.loads(body)["traces"], list)

        # Verify filter params return valid JSON even when no Google-logged-in session exists
        for qs in (
            "?protocol=openai",
            "?protocol=anthropic&status=error",
            "?model=gemini-4-neon&q=probe",
            "?protocol=all&status=all&model=all",
        ):
            code, body = http_req(gw.port, "GET", f"/api/traces{qs}")
            self.assertEqual(code, 200, f"GET /api/traces{qs} failed: {body}")
            parsed = json.loads(body)
            self.assertIn("traces", parsed)
            self.assertIsInstance(parsed["traces"], list)

    def test_ac3_cli_headed_cold_start_and_gateway_reuse_preserve_browser_on_cli_exit(self):
        """Verify BOTH RV400 recovery paths on real Windows Job Object + real Chrome/Edge CDP:
        1) Default headed CLI cold-starts a browser on a free CDP port and exits (login probe / timeout)
           -> closing the CLI Job handle MUST keep the browser alive.
        2) Gateway attaches to and reuses that same browser while CLI runs & exits
           -> browser AND gateway CDP session remain healthy after CLI exits and Job closes.
        """
        if os.name != "nt":
            self.skipTest("Windows Job Object lifecycle regression test")

        import ctypes
        from ctypes import wintypes

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION = 9
        JOB_OBJECT_LIMIT_BREAKAWAY_OK = 0x0000_0800
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x0000_2000
        PROCESS_SET_QUOTA = 0x0100
        PROCESS_TERMINATE = 0x0001

        class LARGE_INTEGER(ctypes.Structure):
            _fields_ = [("QuadPart", ctypes.c_longlong)]

        class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", LARGE_INTEGER),
                ("PerJobUserTimeLimit", LARGE_INTEGER),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class IO_COUNTERS(ctypes.Structure):
            _fields_ = [(n, ctypes.c_ulonglong) for n in (
                "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
                "ReadTransferCount", "WriteTransferCount", "OtherTransferCount",
            )]

        class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
                ("IoInfo", IO_COUNTERS),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        kernel32.CreateJobObjectW.argtypes = [wintypes.LPVOID, wintypes.LPCWSTR]
        kernel32.CreateJobObjectW.restype = wintypes.HANDLE
        kernel32.SetInformationJobObject.argtypes = [wintypes.HANDLE, wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD]
        kernel32.SetInformationJobObject.restype = wintypes.BOOL
        kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        kernel32.OpenProcess.restype = wintypes.HANDLE
        kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
        kernel32.AssignProcessToJobObject.restype = wintypes.BOOL
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle.restype = wintypes.BOOL

        def assign_to_cli_job(pid: int):
            job = kernel32.CreateJobObjectW(None, None)
            self.assertTrue(job, "CreateJobObjectW failed")
            info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
            info.BasicLimitInformation.LimitFlags = (
                JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            )
            ok = kernel32.SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                ctypes.byref(info),
                ctypes.sizeof(info),
            )
            self.assertTrue(ok, "SetInformationJobObject failed")
            proc_h = kernel32.OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, False, pid)
            self.assertTrue(proc_h, "OpenProcess failed")
            try:
                assigned = kernel32.AssignProcessToJobObject(job, proc_h)
                self.assertTrue(assigned, "AssignProcessToJobObject failed")
            finally:
                kernel32.CloseHandle(proc_h)
            return job

        def fetch_cdp_version(port: int):
            code, body = http_req(port, "GET", "/json/version")
            if code != 200:
                return None
            return json.loads(body)

        def close_cdp_browser_on_port(port: int):
            # Cleanly close all browser processes using this CDP port via PowerShell CIM query
            ps = (
                f"Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -like '*--remote-debugging-port={port}*' }} "
                f"| ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}"
            )
            subprocess.run(
                ["powershell", "-NoProfile", "-NonInteractive", "-Command", ps],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000),
                timeout=10,
            )

        cdp_port_1 = pick_free_port()
        cdp_port_2 = pick_free_port()
        gw_port = pick_free_port()
        temp_dir = tempfile.TemporaryDirectory(prefix="gb-cli-browser-life-")
        tmp_root = Path(temp_dir.name)
        gw_proc = None
        cli1_proc = None
        cli2_proc = None
        job1 = None
        job2 = None
        open_files = []
        try:
            creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)

            def make_cli_env(profile_name: str):
                env = os.environ.copy()
                # Keep real LOCALAPPDATA intact for Chrome runtime while isolating profile dir
                env["GEMINI_BRIDGE_PROFILE_DIR"] = str(tmp_root / profile_name)
                return env

            def open_log(name: str):
                f = open(tmp_root / name, "w", encoding="utf-8")
                open_files.append(f)
                return f

            # Path 1: Standalone default headed Web CDP cold-start via CLI (no browser on cdp_port_1 yet)
            cli1_out = open_log("cli1.out.log")
            cli1_err = open_log("cli1.err.log")
            cli1_proc = subprocess.Popen(
                [
                    str(find_gateway_bin()),
                    "run",
                    "--driver", "cdp",
                    "--cdp-port", str(cdp_port_1),
                    "--timeout", "6",
                    "--prompt", "ping",
                ],
                env=make_cli_env("profile-1"),
                stdin=subprocess.DEVNULL,
                stdout=cli1_out,
                stderr=cli1_err,
                creationflags=creationflags,
            )
            job1 = assign_to_cli_job(cli1_proc.pid)

            version_cold_1 = None
            deadline = time.time() + 20
            while time.time() < deadline:
                try:
                    version_cold_1 = fetch_cdp_version(cdp_port_1)
                    if version_cold_1 and version_cold_1.get("webSocketDebuggerUrl"):
                        break
                except Exception:
                    pass
                time.sleep(0.25)

            self.assertIsNotNone(version_cold_1, "Path 1: Default headed CLI failed to cold-start CDP browser")
            ws_url_1 = version_cold_1["webSocketDebuggerUrl"]
            self.assertNotIn(
                "Headless",
                version_cold_1.get("User-Agent", ""),
                f"Path 1: Expected default headed browser on cold start, got UA={version_cold_1.get('User-Agent')}",
            )

            # Wait for CLI #1 to finish naturally (e.g. unauthenticated login prompt / timeout) and drop Job
            cli1_proc.wait(timeout=25)
            kernel32.CloseHandle(job1)
            job1 = None
            time.sleep(0.6)

            version_after_cli1 = fetch_cdp_version(cdp_port_1)
            self.assertIsNotNone(version_after_cli1, "Path 1: Cold-started headed browser died after CLI exited")
            self.assertEqual(
                version_after_cli1.get("webSocketDebuggerUrl"),
                ws_url_1,
                "Path 1: Cold-started browser instance changed after CLI exited",
            )
            close_cdp_browser_on_port(cdp_port_1)

            # Path 2: CLI #2 cold-starts headed browser, gateway attaches & reuses it, then CLI #2 exits
            cli2_out = open_log("cli2.out.log")
            cli2_err = open_log("cli2.err.log")
            env2 = make_cli_env("profile-2")
            cli2_proc = subprocess.Popen(
                [
                    str(find_gateway_bin()),
                    "run",
                    "--driver", "cdp",
                    "--cdp-port", str(cdp_port_2),
                    "--timeout", "8",
                    "--prompt", "ping-reuse",
                ],
                env=env2,
                stdin=subprocess.DEVNULL,
                stdout=cli2_out,
                stderr=cli2_err,
                creationflags=creationflags,
            )
            job2 = assign_to_cli_job(cli2_proc.pid)

            version_cold_2 = None
            deadline = time.time() + 20
            while time.time() < deadline:
                try:
                    version_cold_2 = fetch_cdp_version(cdp_port_2)
                    if version_cold_2 and version_cold_2.get("webSocketDebuggerUrl"):
                        break
                except Exception:
                    pass
                time.sleep(0.25)

            self.assertIsNotNone(version_cold_2, "Path 2: CLI #2 failed to cold-start CDP browser")
            ws_url_2 = version_cold_2["webSocketDebuggerUrl"]

            # Attach gateway to cdp_port_2 while CLI #2 is active so gateway reuses CLI #2's browser
            gw_log = open_log("gw_reuse.log")
            gw_proc = subprocess.Popen(
                [
                    str(find_gateway_bin()),
                    "serve",
                    "--host", "127.0.0.1",
                    "--port", str(gw_port),
                    "--cdp-port", str(cdp_port_2),
                    "--profile-dir", str(tmp_root / "profile-2"),
                    "--no-magpie-usage",
                ],
                env=env2,
                stdin=subprocess.DEVNULL,
                stdout=gw_log,
                stderr=gw_log,
                creationflags=creationflags,
            )

            gw_ready = False
            deadline = time.time() + 20
            while time.time() < deadline:
                if gw_proc.poll() is not None:
                    break
                try:
                    code, _ = http_req(gw_port, "GET", "/api/status")
                    if code == 200:
                        gw_ready = True
                        break
                except Exception:
                    pass
                time.sleep(0.2)
            self.assertTrue(gw_ready, f"Path 2: Gateway failed to reuse cold-started browser on :{cdp_port_2}")

            # Wait for CLI #2 to finish naturally and close its Job handle
            cli2_proc.wait(timeout=25)
            kernel32.CloseHandle(job2)
            job2 = None
            time.sleep(0.6)

            # Assert BOTH shared browser AND gateway remain healthy and connected
            version_after_cli2 = fetch_cdp_version(cdp_port_2)
            self.assertIsNotNone(version_after_cli2, "Path 2: Shared browser died after CLI #2 exited")
            self.assertEqual(
                version_after_cli2.get("webSocketDebuggerUrl"),
                ws_url_2,
                "Path 2: Shared browser was replaced after CLI #2 exited",
            )
            code, body = http_req(gw_port, "GET", "/api/status")
            self.assertEqual(code, 200, f"Path 2: Gateway /api/status failed after CLI exit: {body}")
            st = json.loads(body)
            stats = st.get("stats", {})
            self.assertEqual(stats.get("cdp_port"), cdp_port_2, f"Unexpected /api/status stats: {stats}")
            self.assertIs(stats.get("headless"), False, f"Expected headed host: {stats}")
            code_sess, body_sess = http_req(gw_port, "GET", "/api/sessions")
            self.assertEqual(code_sess, 200, f"Path 2: Gateway /api/sessions failed after CLI exit: {body_sess}")
            # Actively exercise gateway's live CDP WebSocket after CLI #2 exited
            code_open, body_open = http_req(gw_port, "POST", "/api/browser/open", body={})
            self.assertEqual(code_open, 200, f"Path 2: Gateway live CDP /api/browser/open failed after CLI exit: {body_open}")
        finally:
            for j in (job1, job2):
                if j:
                    try:
                        kernel32.CloseHandle(j)
                    except Exception:
                        pass
            for p in (cli1_proc, cli2_proc, gw_proc):
                if p and p.poll() is None:
                    try:
                        p.kill()
                        p.wait(timeout=3)
                    except Exception:
                        pass
            for f in open_files:
                try:
                    f.close()
                except Exception:
                    pass
            for p_num in (cdp_port_1, cdp_port_2):
                try:
                    close_cdp_browser_on_port(p_num)
                except Exception:
                    pass
            time.sleep(0.3)
            try:
                temp_dir.cleanup()
            except Exception:
                pass


if __name__ == "__main__":
    unittest.main(verbosity=2)
