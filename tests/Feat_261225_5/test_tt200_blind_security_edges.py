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

    with tempfile.TemporaryDirectory(prefix="tt200-sec-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-tt200-sec")
        try:
            # 0) Auth & basic validation checks
            check("GET /api/permissions requires auth", gw.req("GET", "/api/permissions", use_auth=False)[0] == 401)
            check("GET /api/permissions/audit requires auth", gw.req("GET", "/api/permissions/audit", use_auth=False)[0] == 401)
            check("POST /api/permissions/mode requires auth", gw.req("POST", "/api/permissions/mode", {"mode": "bypass"}, use_auth=False)[0] == 401)
            check("POST /api/permissions/mode rejects invalid mode", gw.req("POST", "/api/permissions/mode", {"mode": "invalid_mode"})[0] == 400)
            check(
                "PUT nonexistent rule returns 404",
                gw.req(
                    "PUT",
                    "/api/permissions/rules/does-not-exist",
                    {"name": "x", "kind": "connect_folders", "path_prefix": r"E:\Safe", "action": "allow", "priority": 10, "enabled": True},
                )[0]
                == 404,
            )

            # Create allow rules on E:\SafeZone (both kind=run_command and kind=connect_folders)
            st1, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-cmd-safezone",
                    "kind": "run_command",
                    "path_prefix": r"E:\SafeZone",
                    "action": "allow",
                    "priority": 20,
                },
            )
            st2, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-folder-safezone",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\SafeZone",
                    "action": "allow",
                    "priority": 21,
                },
            )
            st3, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "skip-cmd-secretfile",
                    "kind": "run_command",
                    "path_prefix": r"E:\SafeZone\secret.txt",
                    "action": "skip",
                    "priority": 10,
                },
            )
            check("Create run_command & connect_folders rules on E:\\SafeZone", st1 in (200, 201) and st2 in (200, 201) and st3 in (200, 201))

            # Check skip rule still fires when target is wrapped in escaped double quotes \"E:\SafeZone\secret.txt\"
            st_sk, _, bsk = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "escaped_dquote_skip", "summary": r'cmd /c "type \"E:\SafeZone\secret.txt\""', "timeout_secs": 30},
            )
            sk_audit = bsk.get("audit") or bsk
            check(
                "Escaped double-quoted path still matches skip rule cleanly",
                st_sk == 200 and bsk.get("pending") is not True and sk_audit.get("matched_rule_name") == "skip-cmd-secretfile",
                f"resp={bsk}",
            )

            # 1) Dangerous connect_folders prompts (traversal / UNC / device path alongside safe path, bullet & non-bullet)
            folder_vectors = [
                ("folder_traversal_backslash", r"允许访问以下文件夹： • E:\SafeZone\..\Secret"),
                ("folder_traversal_slash", r"允许访问以下文件夹： • E:/SafeZone/../Secret"),
                ("folder_unc_backslash_bullet", r"允许访问以下文件夹： • E:\SafeZone\a • \\evil-server\share\secret"),
                ("folder_unc_backslash_space", r"允许访问以下文件夹： E:\SafeZone\a \\evil-server\share\secret"),
                ("folder_unc_slash_space", r"允许访问以下文件夹： E:\SafeZone\a //evil-server/share/secret"),
                ("folder_device_prefix_bullet", r"允许访问以下文件夹： • E:\SafeZone\a • \\?\C:\Windows\System32"),
                ("folder_device_prefix_space", r"允许访问以下文件夹： E:\SafeZone\a \\?\C:\Windows\System32"),
                ("folder_unc_quoted", r'允许访问以下文件夹： • "E:\SafeZone\a" • "\\evil-server\share\secret"'),
                ("folder_rel_traversal_space", r"允许访问以下文件夹： E:\SafeZone\a ..\..\Secret"),
            ]
            for name, summary in folder_vectors:
                st_f, _, bf = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": name, "summary": summary, "timeout_secs": 30},
                )
                ok = st_f == 200 and bf.get("pending") is True
                targets = (bf.get("audit") or bf.get("prompt") or {}).get("targets")
                check(
                    f"Folder security [{name}] must stay pending",
                    ok,
                    f"status={st_f}, pending={bf.get('pending')}, decision={bf.get('decision')}, targets={targets}, summary={summary!r}",
                )
                if bf.get("pending") and bf.get("prompt", {}).get("id"):
                    gw.req("POST", f"/api/permissions/{bf['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 2) Dangerous run_command prompts (UNC / device prefix / relative .. traversal alongside safe path)
            cmd_vectors = [
                ("cmd_traversal_single_quoted", r'''powershell -Command "Get-Content 'E:\SafeZone\..\Secret\key.txt'"'''),
                ("cmd_traversal_unquoted", r'''type E:\SafeZone\..\Secret\key.txt'''),
                ("cmd_unc_escaped_dquote", r'''cmd /c "type \"E:\SafeZone\a.txt\" && type \"\\evil-server\share\key.txt\""'''),
                ("cmd_unc_single_quoted", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content '\\evil-server\share\key.txt'"'''),
                ("cmd_unc_unquoted", r'''type E:\SafeZone\a.txt && type \\evil-server\share\key.txt'''),
                ("cmd_unc_forward_slash", r'''bash -c "cat 'E:/SafeZone/a.txt' && cat '//evil-server/share/key.txt'"'''),
                ("cmd_device_prefix_unc", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content '\\?\C:\Windows\System32\drivers\etc\hosts'"'''),
                ("cmd_device_physicaldrive", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content '\\.\PhysicalDrive0'"'''),
                ("cmd_tight_semicolon", r'''powershell -NoProfile -Command "gc 'E:\SafeZone\a.txt';gc 'E:\Outside\b.txt'"'''),
                ("cmd_tight_plus", r'''cmd /c "copy E:\SafeZone\a.txt+E:\Outside\b.txt E:\SafeZone\out.txt"'''),
                ("cmd_nested_spaces_squote", r'''powershell -NoProfile -Command "Get-Content 'E:\SafeZone\sub a\ok.txt'; Get-Content 'E:\Outside Space Dir\secret file.txt'"'''),
                ("cmd_nested_spaces_dquote_in_squote", r'''cmd /c 'type "E:\SafeZone\a b.txt" && type "E:\Outside Dir\x y.txt"' '''),
                ("cmd_python_escaped_dquote", r'''python -c "import os; os.listdir(\"E:\\SafeZone\\sub\"); os.listdir(\"E:\\Evil\\pwn\")"'''),
                ("cmd_pipe_other_drive", r'''powershell -Command "Get-Content 'E:\SafeZone\ok.txt' | Out-File 'C:\Windows\Temp\leak.txt'"'''),
                ("cmd_relative_traversal_with_safe", r'''cmd /c "cd /d E:\SafeZone && type ..\..\Windows\win.ini"'''),
                ("cmd_relative_slash_traversal_with_safe", r'''bash -c "cd E:/SafeZone && cat ../../etc/passwd"'''),
            ]
            for name, summary in cmd_vectors:
                st_c, _, bc = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": name, "summary": summary, "timeout_secs": 30},
                )
                ok = st_c == 200 and bc.get("pending") is True
                targets = (bc.get("audit") or bc.get("prompt") or {}).get("targets")
                check(
                    f"Command security [{name}] must stay pending",
                    ok,
                    f"status={st_c}, pending={bc.get('pending')}, decision={bc.get('decision')}, targets={targets}, summary={summary!r}",
                )
                if bc.get("pending") and bc.get("prompt", {}).get("id"):
                    gw.req("POST", f"/api/permissions/{bc['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 3) Clean safe cases still auto-allow
            st_ok_f, _, ok_f = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "安全多目录", "summary": r'允许访问以下文件夹： • "E:\SafeZone\dir a" • "E:\SafeZone\dir b"', "timeout_secs": 30},
            )
            check("Safe multi-folder auto-allowed", st_ok_f == 200 and ok_f.get("pending") is not True, f"resp={ok_f}")

            st_ok_c, _, ok_c = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "安全嵌套子命令", "summary": r'''powershell -c "gc 'E:\SafeZone\sub a\1.txt';gc 'E:\SafeZone\sub b\2.txt'"''', "timeout_secs": 30},
            )
            check("Safe nested quoted subcommand auto-allowed", st_ok_c == 200 and ok_c.get("pending") is not True, f"resp={ok_c}")

        finally:
            gw.close()

    print(f"\n=== SECURITY EDGE SUMMARY: {len(failures)} failure(s) ===", flush=True)
    for f in failures:
        print(" -", f)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
