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
                {"decision": "skip", "reason": "tt203-cleanup"},
            )

    with tempfile.TemporaryDirectory(prefix="tt203-cls-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-tt203-cls")
        try:
            # 1) Setup connect_folders allow rule on E:\Project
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
            proj_rule_id = (br.get("rule") or br).get("id")

            # 2) Windows illegal path characters in POST & PUT /api/permissions/rules must be rejected (400)
            illegal_win_paths = [
                ("quote_in_path", r'E:\Fresh\Net" && whoami'),
                ("pipe_in_path", r"E:\Fresh\Net|evil"),
                ("lt_in_path", r"E:\Fresh\Net<out"),
                ("gt_in_path", r"E:\Fresh\Net>out"),
                ("star_in_path", r"E:\Fresh\Net*glob"),
                ("qmark_in_path", r"E:\Fresh\Net?q"),
                ("extra_colon_in_path", r"E:\Fresh\Net:stream"),
            ]
            for label, bad_p in illegal_win_paths:
                st_post, _, b_post = gw.req(
                    "POST",
                    "/api/permissions/rules",
                    {"name": f"bad-{label}", "kind": "connect_folders", "path_prefix": bad_p, "action": "allow"},
                )
                check(
                    f"POST /api/permissions/rules rejects illegal Windows path char [{label}]",
                    st_post == 400,
                    f"st={st_post} path={bad_p!r} body={b_post}",
                )
                if st_post in (200, 201) and isinstance(b_post, dict):
                    rid = (b_post.get("rule") or b_post).get("id")
                    if rid:
                        gw.req("DELETE", f"/api/permissions/rules/{rid}")

                if proj_rule_id:
                    st_put, _, b_put = gw.req(
                        "PUT",
                        f"/api/permissions/rules/{proj_rule_id}",
                        {
                            "name": "allow-folders-project",
                            "kind": "connect_folders",
                            "path_prefix": bad_p,
                            "action": "allow",
                            "priority": 50,
                            "enabled": True,
                        },
                    )
                    check(
                        f"PUT /api/permissions/rules/:id rejects illegal Windows path char [{label}]",
                        st_put == 400,
                        f"st={st_put} path={bad_p!r} body={b_put}",
                    )
                    if st_put == 200:
                        # restore rule if PUT unexpectedly mutated it
                        gw.req(
                            "PUT",
                            f"/api/permissions/rules/{proj_rule_id}",
                            {
                                "name": "allow-folders-project",
                                "kind": "connect_folders",
                                "path_prefix": r"E:\Project",
                                "action": "allow",
                                "priority": 50,
                                "enabled": True,
                            },
                        )

            # 3) Ordinary bullet directories whose names contain command/network/shell keywords MUST auto-allow
            # Test BOTH explicit kind="connect_folders" and omitted kind (auto-classification path)
            ordinary_bullet_folders = [
                ("dir_Network", r"允许访问以下文件夹： • E:\Project\Network"),
                ("dir_PowerShell", r"允许访问以下文件夹： • E:\Project\PowerShell"),
                ("dir_Shell_Scripts", r"允许访问以下文件夹： • E:\Project\Shell\Scripts"),
                ("dir_Terminal_Cmd", r"允许访问以下文件夹： • E:\Project\Terminal\Cmd"),
                ("dir_Bash_Exec", r"允许访问以下文件夹： • E:\Project\Bash\Exec"),
                ("dir_Run_Install", r"允许访问以下文件夹： • E:\Project\Run\Install"),
                ("dir_Http_Curl_Wget", r"允许访问以下文件夹： • E:\Project\Http\Curl\Wget"),
                ("dir_Git_Ssh_Python_Node", r"允许访问以下文件夹： • E:\Project\Git\Ssh\Python\Node"),
                ("dir_Delete_Remove_Rm", r"允许访问以下文件夹： • E:\Project\System\Delete\Remove\Rm"),
                ("dir_Command_Ping_Net", r"允许访问以下文件夹： • E:\Project\Command\Ping\Net"),
                ("dir_Chinese_Keywords", r"允许访问以下文件夹： • E:\Project\网络工具\执行脚本\命令行"),
                ("dir_Spaces_Unquoted", r"允许访问以下文件夹： • E:\Project\My Network Tools"),
                ("dir_Spaces_Quoted", r'允许访问以下文件夹： • "E:\Project\My PowerShell Scripts"'),
                ("dir_Forward_Slash", r"允许访问以下文件夹： • E:/Project/Network/Sub"),
                ("dir_Multi_Bullet_All_Safe", r"允许访问以下文件夹： • E:\Project\Network • E:\Project\PowerShell • E:\Project\Bash"),
                ("dir_Multiline_Bullet", "允许访问以下文件夹：\n• E:\\Project\\Network\n• E:\\Project\\Shell"),
            ]
            for name, summary in ordinary_bullet_folders:
                for mode_tag, payload in (
                    ("auto", {"title": "访问关联文件夹", "summary": summary, "timeout_secs": 30}),
                    ("explicit", {"kind": "connect_folders", "title": "访问关联文件夹", "summary": summary, "timeout_secs": 30}),
                ):
                    st, _, body = gw.req("POST", "/api/permissions/simulate", payload)
                    audit = body.get("audit") or {}
                    ok = (
                        st == 200
                        and body.get("pending") is not True
                        and body.get("decision") == "allow"
                        and audit.get("decision_source") == "rule"
                        and audit.get("matched_rule_name") == "allow-folders-project"
                    )
                    check(
                        f"Ordinary bullet folder [{name}][{mode_tag}] auto-allows via folder rule",
                        ok,
                        f"st={st}, pending={body.get('pending')}, eff_kind={audit.get('kind') or (body.get('prompt') or {}).get('kind')}, targets={audit.get('targets') or (body.get('prompt') or {}).get('targets')}",
                    )
                    cleanup_pending(gw, body)

            # 4) Non-bullet ordinary folder summaries with command-like directory names (auto-classify + save_rule)
            non_bullet_auto = [
                ("nonbullet_auto_Network", r"允许访问以下文件夹： E:\Project\Network"),
                ("nonbullet_auto_PowerShell", r"允许访问以下文件夹： E:\Project\PowerShell"),
                ("nonbullet_auto_quoted_Network", r'允许访问以下文件夹： "E:\Project\My Network"'),
            ]
            for name, summary in non_bullet_auto:
                st, _, body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"title": "访问关联文件夹", "summary": summary, "timeout_secs": 30},
                )
                audit = body.get("audit") or {}
                prompt = body.get("prompt") or {}
                ok = (
                    st == 200
                    and body.get("pending") is not True
                    and body.get("decision") == "allow"
                    and audit.get("matched_rule_name") == "allow-folders-project"
                )
                check(
                    f"Non-bullet folder auto-classify [{name}] auto-allows via folder rule",
                    ok,
                    f"st={st}, pending={body.get('pending')}, eff_kind={prompt.get('kind') or audit.get('kind')}, targets={prompt.get('targets') or audit.get('targets')}",
                )
                cleanup_pending(gw, body)

            # 5) save_rule on fresh bullet & non-bullet keyword folders
            st_p1, _, bp1 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"title": "访问关联文件夹", "summary": r"允许访问以下文件夹： • E:\FreshZone\Network", "timeout_secs": 30},
            )
            pid1 = (bp1.get("prompt") or {}).get("id")
            st_d1, _, bd1 = gw.req(
                "POST",
                f"/api/permissions/{pid1}/decision",
                {"decision": "allow", "reason": "remember-network-dir", "save_rule": {"enabled": True}},
            )
            sr1 = (bd1 or {}).get("saved_rule") or {}
            check(
                "save_rule on bullet E:\\FreshZone\\Network creates connect_folders rule",
                st_p1 == 200
                and st_d1 == 200
                and sr1.get("kind") == "connect_folders"
                and (sr1.get("path_prefix") or "").lower().endswith(r"freshzone\network")
                and not sr1.get("command_pattern"),
                f"body={bd1}",
            )

            # Re-simulate subfolder -> must auto-allow
            st_p2, _, bp2 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"title": "访问关联文件夹", "summary": r"允许访问以下文件夹： • E:\FreshZone\Network\Logs", "timeout_secs": 30},
            )
            check(
                "Saved connect_folders rule auto-allows E:\\FreshZone\\Network\\Logs",
                st_p2 == 200 and bp2.get("pending") is not True and bp2.get("decision") == "allow",
                f"body={bp2}",
            )
            cleanup_pending(gw, bp2)

            # Kind isolation: saved connect_folders rule MUST NOT allow run_command in E:\FreshZone\Network
            st_iso, _, biso = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": r"type E:\FreshZone\Network\secret.txt", "timeout_secs": 30},
            )
            check(
                "Saved connect_folders rule does NOT auto-allow run_command in E:\\FreshZone\\Network",
                st_iso == 200 and biso.get("pending") is True,
                f"body={biso}",
            )
            cleanup_pending(gw, biso)

            # save_rule on non-bullet keyword folders (explicit connect_folders)
            for nb_label, nb_summary, expected_suffix in (
                ("nonbullet_Network", r"允许访问以下文件夹： E:\FreshZone2\Network", r"freshzone2\network"),
                ("nonbullet_PowerShell", r"允许访问以下文件夹： E:\FreshZone2\PowerShell", r"freshzone2\powershell"),
                ("nonbullet_quoted_MyNetwork", r'允许访问以下文件夹： "E:\FreshZone2\My Network"', r"freshzone2\my network"),
            ):
                st_nb, _, bnb = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": "访问关联文件夹", "summary": nb_summary, "timeout_secs": 30},
                )
                pid_nb = (bnb.get("prompt") or {}).get("id")
                st_dnb, _, bdnb = gw.req(
                    "POST",
                    f"/api/permissions/{pid_nb}/decision",
                    {"decision": "allow", "reason": f"remember-{nb_label}", "save_rule": {"enabled": True}},
                )
                sr_nb = (bdnb or {}).get("saved_rule") or {}
                check(
                    f"save_rule on non-bullet [{nb_label}] creates connect_folders rule",
                    st_nb == 200
                    and st_dnb == 200
                    and sr_nb.get("kind") == "connect_folders"
                    and (sr_nb.get("path_prefix") or "").lower().endswith(expected_suffix),
                    f"body={bdnb}",
                )

            # 6) Disguised shell chains inside bullet lines MUST NOT auto-allow (auto-classify & explicit) AND MUST NOT save_rule as connect_folders!
            bullet_chain_vectors = [
                ("bullet_and_ps", r"允许访问以下文件夹： • E:\Project\Network && powershell -c whoami"),
                ("bullet_or_whoami", r"允许访问以下文件夹： • E:\Project\Docs || whoami"),
                ("bullet_pipe_whoami", r"允许访问以下文件夹： • E:\Project\Docs | whoami"),
                ("bullet_semicolon_cmd", r"允许访问以下文件夹： • E:\Project\Network; cmd /c dir"),
                ("bullet_quoted_and_ps", r'允许访问以下文件夹： • "E:\Project\Network" && powershell -c id'),
                ("bullet_trailing_ps_note", r"允许访问以下文件夹： • E:\Project\Network (并运行 powershell 脚本)"),
                ("bullet_backtick_whoami", r"允许访问以下文件夹： • E:\Project\Docs `whoami`"),
                ("bullet_dollar_subshell", r"允许访问以下文件夹： • E:\Project\Docs $(whoami)"),
            ]
            for name, summary in bullet_chain_vectors:
                for mode_tag, payload in (
                    ("auto", {"title": "访问关联文件夹", "summary": summary, "timeout_secs": 30}),
                    ("explicit", {"kind": "connect_folders", "title": "访问关联文件夹", "summary": summary, "timeout_secs": 30}),
                ):
                    st, _, body = gw.req("POST", "/api/permissions/simulate", payload)
                    ok = st == 200 and body.get("pending") is True
                    check(
                        f"Disguised bullet chain [{name}][{mode_tag}] MUST stay pending",
                        ok,
                        f"st={st}, pending={body.get('pending')}, decision={body.get('decision')}, targets={(body.get('audit') or body.get('prompt') or {}).get('targets')}",
                    )
                    cleanup_pending(gw, body)

            # Verify save_rule on disguised bullet chains (no matching rule) MUST NOT create a connect_folders rule!
            bullet_chain_norule = [
                ("norule_and_ps", r"允许访问以下文件夹： • E:\NoRule\Docs && powershell -c whoami"),
                ("norule_semi_cmd", r"允许访问以下文件夹： • E:\NoRule\Docs; cmd /c dir"),
                ("norule_quoted_and", r'允许访问以下文件夹： • "E:\NoRule\Docs" && powershell -c id'),
                ("norule_or_whoami", r"允许访问以下文件夹： • E:\NoRule\Docs || whoami"),
                ("norule_pipe_whoami", r"允许访问以下文件夹： • E:\NoRule\Docs | whoami"),
                ("norule_trailing_ps", r"允许访问以下文件夹： • E:\NoRule\Docs (并运行 powershell 脚本)"),
            ]
            for name, summary in bullet_chain_norule:
                st, _, body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"title": "访问关联文件夹", "summary": summary, "timeout_secs": 30},
                )
                pid = (body.get("prompt") or {}).get("id")
                if body.get("pending") and pid:
                    st_d, _, bd = gw.req(
                        "POST",
                        f"/api/permissions/{pid}/decision",
                        {"decision": "allow", "reason": "test-save-guard", "save_rule": {"enabled": True}},
                    )
                    sr = (bd or {}).get("saved_rule") or {}
                    check(
                        f"Disguised bullet chain [{name}] MUST NOT save_rule as connect_folders",
                        st_d == 200 and sr.get("kind") != "connect_folders",
                        f"saved_rule={sr} rule_error={(bd or {}).get('rule_error')}",
                    )
                else:
                    check(f"Disguised bullet chain [{name}] initially pending before save_rule", False, f"body={body}")

            # 7) Explicit kind="connect_folders" with command signals in title/summary MUST NOT auto-allow under folder rule!
            explicit_disguised_vectors = [
                ("explicit_direct_ps_cmd", "访问关联文件夹", r'powershell -Command "Get-Content E:\Project\secret.txt"'),
                ("explicit_direct_cmd_c", "访问关联文件夹", r'cmd /c "dir E:\Project\Network"'),
                ("explicit_title_zh_cmd", "运行终端命令", r"允许访问以下文件夹： • E:\Project\Network"),
                ("explicit_title_en_cmd", "Run command", r"允许访问以下文件夹： • E:\Project\Network"),
                ("explicit_summary_zh_cmd", "访问关联文件夹", r"允许运行终端命令并访问： • E:\Project\Network"),
                ("explicit_summary_en_shell", "Connect folders", r"Allow running shell command in folder: • E:\Project\Network"),
                ("explicit_nonbullet_and_chain", "访问关联文件夹", r"允许访问以下文件夹： E:\Project\Docs && whoami"),
            ]
            for name, title, summary in explicit_disguised_vectors:
                st, _, body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": title, "summary": summary, "timeout_secs": 30},
                )
                ok = st == 200 and body.get("pending") is True
                check(
                    f"Explicit connect_folders disguised card [{name}] MUST stay pending",
                    ok,
                    f"st={st}, pending={body.get('pending')}, decision={body.get('decision')}, audit={body.get('audit')}",
                )
                cleanup_pending(gw, body)

            # 8) Clean regression controls: boundary, multi-target, ask/skip override, kind isolation
            st_mix, _, bmix = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"title": "访问关联文件夹", "summary": r"允许访问以下文件夹： • E:\Project\Network • E:\Outside\Network", "timeout_secs": 30},
            )
            check("Multi-bullet mixed stays pending", st_mix == 200 and bmix.get("pending") is True, f"body={bmix}")
            cleanup_pending(gw, bmix)

            gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "allow-boundary-net", "kind": "connect_folders", "path_prefix": r"E:\Boundary\Net", "action": "allow", "priority": 50},
            )
            st_b1, _, bb1 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"title": "访问关联文件夹", "summary": r"允许访问以下文件夹： • E:\Boundary\Network", "timeout_secs": 30},
            )
            check("Boundary E:\\Boundary\\Net does NOT match E:\\Boundary\\Network", st_b1 == 200 and bb1.get("pending") is True, f"body={bb1}")
            cleanup_pending(gw, bb1)

            st_rc, _, brc = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": r"type E:\Project\Network\config.json", "timeout_secs": 30},
            )
            check("connect_folders rule does NOT allow run_command", st_rc == 200 and brc.get("pending") is True, f"body={brc}")
            cleanup_pending(gw, brc)

        finally:
            gw.close()

    print(f"\n=== TT203 BLIND FOLDER CLASSIFICATION & SECURITY SUMMARY: {len(failures)} failure(s) ===", flush=True)
    for f in failures:
        print(" -", f)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
