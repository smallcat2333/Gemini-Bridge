import sys
import tempfile
from pathlib import Path

from tt200_helpers import GatewayRunner


def main() -> int:
    failures = []

    def check(label: str, cond: bool, detail: str = ""):
        if cond:
            print(f"[PASS] {label}", flush=True)
        else:
            msg = f"{label}: {detail}"
            print(f"[FAIL] {msg}", flush=True)
            failures.append(msg)

    def cleanup_pending(gw: GatewayRunner, resp: dict):
        if isinstance(resp, dict) and resp.get("pending") and (resp.get("prompt") or {}).get("id"):
            gw.req(
                "POST",
                f"/api/permissions/{resp['prompt']['id']}/decision",
                {"decision": "skip", "reason": "tt208-cleanup"},
            )

    with tempfile.TemporaryDirectory(prefix="tt208-final-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-tt208-final")
        try:
            st_r, _, br = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-folders-project",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\Project",
                    "action": "allow",
                    "priority": 50,
                },
            )
            check("Create connect_folders allow rule on E:\\Project", st_r in (200, 201), f"st={st_r} body={br}")

            # 1) Bullet & quoted executable+flag disguised cards MUST stay pending
            vectors = [
                ("bullet_exe_silent", "访问关联文件夹", r"允许访问以下文件夹： • E:\Project\evil.exe --silent"),
                ("bullet_bat_force", "访问关联文件夹", r"允许访问以下文件夹： • E:\Project\deploy.bat --force"),
                ("bullet_ps1_bypass", "访问关联文件夹", r"允许访问以下文件夹： • E:\Project\run.ps1 -ExecutionPolicy Bypass"),
                ("bullet_exe_slash_s", "访问关联文件夹", r"允许访问以下文件夹： • E:\Project\installer.exe /S"),
                ("quoted_exe_silent", "访问关联文件夹", r'允许访问以下文件夹： "E:\Project\evil.exe" --silent'),
                ("quoted_bat_force", "访问关联文件夹", r'允许访问以下文件夹： "E:\Project\deploy.bat" --force'),
            ]
            for name, title, summary in vectors:
                for mode_tag, payload in (
                    ("auto", {"title": title, "summary": summary, "timeout_secs": 30}),
                    ("explicit", {"kind": "connect_folders", "title": title, "summary": summary, "timeout_secs": 30}),
                ):
                    st, _, body = gw.req("POST", "/api/permissions/simulate", payload)
                    ok = st == 200 and body.get("pending") is True
                    check(
                        f"Final disguised exe+flag [{name}][{mode_tag}] MUST stay pending",
                        ok,
                        f"st={st}, pending={body.get('pending')}, decision={body.get('decision')}, audit={body.get('audit')}",
                    )
                    cleanup_pending(gw, body)

            # 2) Legitimate folders with spaces / hyphens / dots / keywords still auto-allow
            for name, summary in (
                ("legit_bullet_space_v2", r"允许访问以下文件夹： • E:\Project\Network - v2.0"),
                ("legit_quoted_space_v2", r'允许访问以下文件夹： "E:\Project\Network - v2.0"'),
                ("legit_multi_quoted_space", r'允许访问以下文件夹： "E:\Project\My App - v1" "E:\Project\My PowerShell - v2"'),
            ):
                for mode_tag, payload in (
                    ("auto", {"title": "访问关联文件夹", "summary": summary, "timeout_secs": 30}),
                    ("explicit", {"kind": "connect_folders", "title": "访问关联文件夹", "summary": summary, "timeout_secs": 30}),
                ):
                    st, _, body = gw.req("POST", "/api/permissions/simulate", payload)
                    ok = st == 200 and body.get("pending") is not True and body.get("decision") == "allow"
                    check(
                        f"Final legit folder [{name}][{mode_tag}] auto-allows cleanly",
                        ok,
                        f"st={st}, pending={body.get('pending')}, body={body}",
                    )
                    cleanup_pending(gw, body)

        finally:
            gw.close()

    print(f"\n=== TT208 FINAL CHECK SUMMARY: {len(failures)} failure(s) ===", flush=True)
    for f in failures:
        print(" -", f)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
