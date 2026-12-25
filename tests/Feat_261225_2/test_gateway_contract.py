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
    snapshot = Path(tempfile.gettempdir()) / "gemini-bridge-tt133.exe"
    for c in (
        snapshot,
        WORKTREE_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "debug" / "gemini-bridge.exe",
        REPO_ROOT / "target" / "release" / "gemini-bridge.exe",
    ):
        if c.exists():
            return c
    raise FileNotFoundError("gemini-bridge.exe not found")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_req(port: int, method: str, path: str, headers=None, body=None):
    url = f"http://127.0.0.1:{port}{path}"
    hdrs = dict(headers or {})
    data = None
    if body is not None:
        data = body.encode("utf-8") if isinstance(body, str) else json.dumps(body).encode("utf-8")
        hdrs.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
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
            ["git", "diff", "--name-only", "a001e5d..HEAD"],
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


if __name__ == "__main__":
    unittest.main(verbosity=2)
