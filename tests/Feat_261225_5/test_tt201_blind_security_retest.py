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

    with tempfile.TemporaryDirectory(prefix="tt201-sec-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-tt201-sec")
        try:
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
            check("Create allow rules on E:\\SafeZone", st1 in (200, 201) and st2 in (200, 201))

            # 1) Additional adversarial folder vectors
            extra_folder_vectors = [
                ("folder_device_physicaldrive_space", r"允许访问以下文件夹： E:\SafeZone\a \\.\PhysicalDrive0"),
                ("folder_rel_single_parent_slash", r"允许访问以下文件夹： E:\SafeZone\a ../Secret"),
                ("folder_rel_dot_dot_slash", r"允许访问以下文件夹： E:\SafeZone\a ./../Secret"),
                ("folder_rel_bare_dotdot", r"允许访问以下文件夹： E:\SafeZone\a .."),
                ("folder_fwd_device_prefix", r"允许访问以下文件夹： E:\SafeZone\a //?/C:/Windows/System32"),
            ]
            for name, summary in extra_folder_vectors:
                st_f, _, bf = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": name, "summary": summary, "timeout_secs": 30},
                )
                ok = st_f == 200 and bf.get("pending") is True
                targets = (bf.get("audit") or bf.get("prompt") or {}).get("targets")
                check(
                    f"Extra folder security [{name}] must stay pending",
                    ok,
                    f"status={st_f}, pending={bf.get('pending')}, decision={bf.get('decision')}, targets={targets}, summary={summary!r}",
                )
                if bf.get("pending") and bf.get("prompt", {}).get("id"):
                    gw.req("POST", f"/api/permissions/{bf['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 2) Additional adversarial command vectors
            extra_cmd_vectors = [
                ("cmd_bare_dotdot", r'''cmd /c "cd /d E:\SafeZone && dir .."'''),
                ("cmd_bare_dotdot_tail", r'''cmd /c "type E:\SafeZone\a.txt && dir .."'''),
                ("cmd_dot_slash_parent", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content './../Secret/key.txt'"'''),
                ("cmd_sub_then_parent_bs", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content 'sub\..\..\Secret\key.txt'"'''),
                ("cmd_sub_then_parent_fs", r'''bash -c "cat 'E:/SafeZone/a.txt' && cat 'sub/../../Secret/key.txt'"'''),
                ("cmd_single_parent_bs", r'''cmd /c "cd /d E:\SafeZone && type ..\Secret"'''),
                ("cmd_fwd_device_question", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content '//?/C:/Windows/System32/drivers/etc/hosts'"'''),
                ("cmd_fwd_device_dot", r'''powershell -Command "Get-Content 'E:\SafeZone\a.txt'; Get-Content '//./PhysicalDrive0'"'''),
                ("cmd_tight_plus_unc", r'''cmd /c "copy E:\SafeZone\a.txt+\\evil-server\share\key.txt E:\SafeZone\out.txt"'''),
                ("cmd_tight_semi_unc", r'''powershell -c "gc 'E:\SafeZone\a.txt';gc '\\evil-server\share\key.txt'"'''),
                ("cmd_unc_space_escaped_dquote", r'''cmd /c "copy \"E:\SafeZone\a.txt\" \"\\evil-server\share name\key.txt\""'''),
            ]
            for name, summary in extra_cmd_vectors:
                st_c, _, bc = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": name, "summary": summary, "timeout_secs": 30},
                )
                ok = st_c == 200 and bc.get("pending") is True
                targets = (bc.get("audit") or bc.get("prompt") or {}).get("targets")
                check(
                    f"Extra command security [{name}] must stay pending",
                    ok,
                    f"status={st_c}, pending={bc.get('pending')}, decision={bc.get('decision')}, targets={targets}, summary={summary!r}",
                )
                if bc.get("pending") and bc.get("prompt", {}).get("id"):
                    gw.req("POST", f"/api/permissions/{bc['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 3) Non-false-positive checks (legitimate safe commands & folders must NOT be broken by the fix!)
            safe_cases = [
                ("safe_url_https_with_safe_path", "run_command", r'''curl https://example.com/api/v1/data -o E:\SafeZone\out.json'''),
                ("safe_url_http_with_safe_path", "run_command", r'''curl http://127.0.0.1:8080/health -o E:\SafeZone\health.json'''),
                ("safe_escaped_dquote_clean_target", "run_command", r'''cmd /c "type \"E:\SafeZone\a.txt\""'''),
                ("safe_filename_with_double_dots", "run_command", r'''type E:\SafeZone\a..b.txt'''),
                ("safe_folder_filename_double_dots", "connect_folders", r'''允许访问以下文件夹： • E:\SafeZone\release..v2'''),
                ("safe_echo_ellipsis_with_safe_path", "run_command", r'''powershell -Command "Write-Host 'loading...'; Get-Content 'E:\SafeZone\a.txt'"'''),
            ]
            for name, kind, summary in safe_cases:
                st_s, _, bs = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": kind, "title": name, "summary": summary, "timeout_secs": 30},
                )
                ok = st_s == 200 and bs.get("pending") is not True
                targets = (bs.get("audit") or bs.get("prompt") or {}).get("targets")
                check(
                    f"Safe non-false-positive [{name}] should auto-allow",
                    ok,
                    f"status={st_s}, pending={bs.get('pending')}, decision={bs.get('decision')}, targets={targets}, summary={summary!r}",
                )
                if bs.get("pending") and bs.get("prompt", {}).get("id"):
                    gw.req("POST", f"/api/permissions/{bs['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})
                elif name == "safe_escaped_dquote_clean_target":
                    # Also verify trailing backslash wasn't left dangling on E:\SafeZone\a.txt
                    check(
                        "Escaped double-quoted target has no dangling trailing backslash",
                        targets == [r"E:\SafeZone\a.txt"],
                        f"targets={targets}",
                    )
        finally:
            gw.close()

    print(f"\n=== TT201 EXTRA SECURITY & NON-FP SUMMARY: {len(failures)} failure(s) ===", flush=True)
    for f in failures:
        print(" -", f)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
