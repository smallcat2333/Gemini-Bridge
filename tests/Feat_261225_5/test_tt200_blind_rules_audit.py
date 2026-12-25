import concurrent.futures
import json
import sys
import tempfile
import time
import traceback
import urllib.parse
from pathlib import Path

from tt200_helpers import GatewayRunner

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


def test_ac3_rules_paths_nested_subcommands_multi_target_and_atomic_persistence():
    with tempfile.TemporaryDirectory(prefix="tt200-ac3-") as tmp:
        home = Path(tmp) / "persist"
        gw = GatewayRunner(home, api_key="secret-tt200-ac3")
        try:
            # 1) Auth on rules endpoints
            assert gw.req("GET", "/api/permissions/rules", use_auth=False)[0] == 401
            assert gw.req("POST", "/api/permissions/rules", {"name": "x", "kind": "run_command", "command_pattern": "ls", "action": "allow"}, use_auth=False)[0] == 401

            # 2) 18 malicious path_prefix vectors on POST
            bad_paths = [
                "E:\\Proj\x00bad",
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

            # 3) Create allow rule for E:\Proj (connect_folders) & check PUT unsafe path rejections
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
            assert st in (200, 201)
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

            for sib_target in (r"E:\Project2\secret", r"E:\Proj.bak\file", r"E:\Proj_2\file"):
                st, _, sib_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": "关联文件夹", "summary": f"允许访问以下文件夹： • {sib_target}", "timeout_secs": 30},
                )
                assert st == 200 and sib_body.get("pending") is True, f"{sib_target} falsely matched E:\\Proj: {sib_body}"
                gw.req("POST", f"/api/permissions/{sib_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 3b) Command-vs-folder kind isolation: connect_folders rule on E:\Proj MUST NOT auto-allow run_command!
            for cmd_like_folder in (
                r'powershell -NoProfile -Command "Get-ChildItem E:\Proj\sub"',
                r"允许访问以下文件夹： • E:\Proj\sub",
                r'cmd /c "cd /d \"E:\Proj\" && dir"',
            ):
                st_iso, _, iso_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": "执行命令防误归类", "summary": cmd_like_folder, "timeout_secs": 30},
                )
                assert st_iso == 200 and iso_body.get("pending") is True, (
                    f"SECURITY DEFECT: connect_folders allow rule auto-allowed run_command {cmd_like_folder!r}: {iso_body}"
                )
                gw.req("POST", f"/api/permissions/{iso_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 3c) Quoted subcommands with nested drive paths (zero-omission path extraction!)
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-cmd-safedir",
                    "kind": "run_command",
                    "path_prefix": r"E:\SafeCmdDir",
                    "action": "allow",
                    "priority": 45,
                    "reason": "受信任命令目录放行",
                },
            )[0] in (200, 201)

            # Nested drive path(s) ALL inside E:\SafeCmdDir -> auto-allow
            for ok_quoted_cmd in (
                r'''powershell -NoProfile -Command "Get-Content 'E:\SafeCmdDir\ok.txt'"''',
                r'''cmd /c "copy \"E:\SafeCmdDir\a.txt\" \"E:\SafeCmdDir\b.txt\""''',
                r'''python -c "open(r'E:\SafeCmdDir\one.txt'); open(r'E:\SafeCmdDir\two.txt')"''',
            ):
                st_qc, _, qc_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": "引号子命令全命中", "summary": ok_quoted_cmd, "timeout_secs": 30},
                )
                assert st_qc == 200 and qc_body.get("pending") is not True, (
                    f"Quoted subcommand inside SafeCmdDir failed to match allow rule: {ok_quoted_cmd!r} -> {qc_body}"
                )
                assert (qc_body.get("audit") or qc_body).get("matched_rule_name") == "allow-cmd-safedir"

            # Nested drive paths where AT LEAST ONE path is OUTSIDE E:\SafeCmdDir -> MUST NOT auto-allow!
            for mixed_quoted_cmd in (
                r'''powershell -NoProfile -Command "Get-Content 'E:\SafeCmdDir\ok.txt'; Get-Content 'E:\OutsideDir\secret.txt'"''',
                r'''cmd /c "type \"E:\SafeCmdDir\a.txt\" && type \"E:\OutsideDir\secret.txt\""''',
                r'''python -c "open(r'E:\SafeCmdDir\a.txt'); open(r'E:\OutsideDir\secret.txt')"''',
                r'''bash -c "cat 'E:/SafeCmdDir/a.txt' && cat 'E:/OutsideDir/secret.txt'"''',
                r'''cmd /c "tool --in='E:\SafeCmdDir\a.txt' --out='E:\OutsideDir\secret.txt'"''',
                r'''cmd /c "copy \"E:\SafeCmdDir\a.txt\" \"E:\Outside Space\secret.txt\""''',
                r'''powershell -Command "Get-Content 'E:\SafeCmdDir2\secret.txt'"''',
                r'''cmd /c "type \"E:\SafeCmdDir_bak\secret.txt\""''',
                r'''echo no paths at all''',
            ):
                st_mq, _, mq_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": "引号子命令越界防漏", "summary": mixed_quoted_cmd, "timeout_secs": 30},
                )
                assert st_mq == 200 and mq_body.get("pending") is True, (
                    f"SECURITY DEFECT: quoted subcommand with outside/sibling/missing path falsely auto-allowed: {mixed_quoted_cmd!r} -> {mq_body}"
                )
                gw.req("POST", f"/api/permissions/{mq_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # Nested quoted subcommand hitting a higher-priority skip rule on an outside path
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "skip-cmd-danger",
                    "kind": "run_command",
                    "path_prefix": r"E:\DangerCmdDir",
                    "action": "skip",
                    "priority": 15,
                    "reason": "禁止命令访问敏感目录",
                },
            )[0] in (200, 201)
            st_dq, _, dq_body = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "run_command",
                    "title": "引号子命令命中跳过",
                    "summary": r'''powershell -Command "Get-Content 'E:\SafeCmdDir\a.txt'; Get-Content 'E:\DangerCmdDir\secret.key'"''',
                    "timeout_secs": 30,
                },
            )
            assert st_dq == 200 and dq_body.get("pending") is not True, f"Nested danger path failed to trigger skip rule: {dq_body}"
            dq_audit = dq_body.get("audit") or dq_body
            assert dq_audit.get("decision_source") == "rule" and dq_audit.get("matched_rule_name") == "skip-cmd-danger"
            assert dq_audit.get("decision") in ("skip", "denied", "skipped") or dq_body.get("decision") == "skip"

            # Nested quoted subcommand hitting a higher-priority ask rule inside SafeCmdDir
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "ask-cmd-sensitive",
                    "kind": "run_command",
                    "path_prefix": r"E:\SafeCmdDir\Sensitive",
                    "action": "ask",
                    "priority": 12,
                    "reason": "命令触及敏感子目录必须人工询问",
                },
            )[0] in (200, 201)
            st_aq, _, aq_body = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "run_command",
                    "title": "引号子命令命中询问",
                    "summary": r'''python -c "open(r'E:\SafeCmdDir\a.txt'); open(r'E:\SafeCmdDir\Sensitive\token.json')"''',
                    "timeout_secs": 30,
                },
            )
            assert st_aq == 200 and aq_body.get("pending") is True, f"Nested sensitive path bypassed ask rule: {aq_body}"
            gw.req("POST", f"/api/permissions/{aq_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 4) Quoted paths with spaces (single, multi-target allow, partial, sibling, save_rule)
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {
                    "name": "allow-space-proj",
                    "kind": "connect_folders",
                    "path_prefix": r"E:\My Space Project",
                    "action": "allow",
                    "priority": 40,
                    "reason": "带空格项目目录放行",
                },
            )[0] in (200, 201)

            st, _, sp1 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "带空格目录1", "summary": r'允许访问以下文件夹： "E:\My Space Project\src dir\main.rs"', "timeout_secs": 30},
            )
            assert st == 200 and sp1.get("pending") is not True
            assert (sp1.get("audit") or sp1).get("decision_source") == "rule"

            st, _, sp2 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "带空格双目录放行",
                    "summary": r'允许访问以下文件夹： • "E:\My Space Project\sub a" • "E:\My Space Project\sub b"',
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and sp2.get("pending") is not True

            st, _, sp_part = gw.req(
                "POST",
                "/api/permissions/simulate",
                {
                    "kind": "connect_folders",
                    "title": "带空格半命中",
                    "summary": r'允许访问以下文件夹： • "E:\My Space Project\sub a" • "E:\Other Space Dir\secret file"',
                    "timeout_secs": 30,
                },
            )
            assert st == 200 and sp_part.get("pending") is True
            gw.req("POST", f"/api/permissions/{sp_part['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            st, _, sp_sib = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "带空格兄弟前缀", "summary": r'允许访问以下文件夹： "E:\My Space Project 2\secret"', "timeout_secs": 30},
            )
            assert st == 200 and sp_sib.get("pending") is True
            gw.req("POST", f"/api/permissions/{sp_sib['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            st, _, sp_save = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "沉淀带空格目录", "summary": r'允许访问以下文件夹： "E:\Saved Space Dir\Work Area"', "timeout_secs": 30},
            )
            assert st == 200 and sp_save.get("pending") is True
            assert gw.req(
                "POST",
                f"/api/permissions/{sp_save['prompt']['id']}/decision",
                {"decision": "allow", "reason": "记住带空格目录", "save_rule": {"enabled": True}},
            )[0] == 200
            st, _, sp_rehit = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "复验沉淀空格目录", "summary": r'允许访问以下文件夹： "E:\Saved Space Dir\Work Area\child"', "timeout_secs": 30},
            )
            assert st == 200 and sp_rehit.get("pending") is not True

            # 5) Multi-target skip / ask override & priority tie-break
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "skip-danger", "kind": "connect_folders", "path_prefix": r"E:\DangerDir", "action": "skip", "priority": 50},
            )[0] in (200, 201)
            st, _, multi_skip = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "多目录跳过", "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\DangerDir\x", "timeout_secs": 30},
            )
            assert st == 200 and multi_skip.get("pending") is not True
            ms_audit = multi_skip.get("audit") or multi_skip
            assert ms_audit.get("decision_source") == "rule"
            assert ms_audit.get("decision") in ("skip", "denied", "skipped") or multi_skip.get("decision") == "skip"

            st, _, r_ask = gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "ask-sensitive", "kind": "connect_folders", "path_prefix": r"E:\Proj\Sensitive", "action": "ask", "priority": 10},
            )
            r_ask_id = (r_ask.get("rule") or r_ask).get("id")
            st, _, ask_hit = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "多目录询问", "summary": r"允许访问以下文件夹： • E:\Proj\a • E:\Proj\Sensitive\key.pem", "timeout_secs": 30},
            )
            assert st == 200 and ask_hit.get("pending") is True
            gw.req("POST", f"/api/permissions/{ask_hit['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            assert gw.req(
                "PUT",
                f"/api/permissions/rules/{r_ask_id}",
                {"name": "ask-sensitive", "kind": "connect_folders", "path_prefix": r"E:\Proj\Sensitive", "action": "ask", "priority": 10, "enabled": False},
            )[0] == 200
            st, _, after_dis = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "停用询问后放行", "summary": r"允许访问以下文件夹： • E:\Proj\Sensitive\key.pem", "timeout_secs": 30},
            )
            assert st == 200 and after_dis.get("pending") is not True

            # Equal priority tie-breaker (priority, created_at, id)
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "tie-first-allow", "kind": "connect_folders", "path_prefix": r"E:\TieDir", "action": "allow", "priority": 30},
            )[0] in (200, 201)
            time.sleep(1.1)
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "tie-second-skip", "kind": "connect_folders", "path_prefix": r"E:\TieDir", "action": "skip", "priority": 30},
            )[0] in (200, 201)
            _, _, tie_res = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "同优先级测试", "summary": r"允许访问以下文件夹： • E:\TieDir\doc.md", "timeout_secs": 30},
            )
            assert (tie_res.get("audit") or tie_res).get("matched_rule_name") == "tie-first-allow"

            assert gw.req("DELETE", "/api/permissions/rules/nonexistent-rule-200")[0] == 404

            # 5b) Command rule exact/contains boundary + POST/PUT control-char handling
            for bad_post_cmd in ("git\tstatus", "git\nstatus", "git\rstatus", "git\x00status", "git\x1bstatus"):
                st_bpost, _, bpost_body = gw.req(
                    "POST",
                    "/api/permissions/rules",
                    {"name": "bad-ctrl-post", "kind": "run_command", "command_pattern": bad_post_cmd, "exact_command": True, "action": "allow", "priority": 20},
                )
                assert st_bpost == 400, f"POST exact command_pattern control char {bad_post_cmd!r} MUST be 400, got {st_bpost}: {bpost_body}"

            st_ce, _, ce_body = gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "exact-git-status", "kind": "run_command", "command_pattern": "git status --short", "exact_command": True, "action": "allow", "priority": 20},
            )
            assert st_ce in (200, 201)
            ce_rule = ce_body.get("rule") or ce_body
            assert ce_rule.get("command_pattern") == "git status --short" and ce_rule.get("exact_command") is True
            ce_id = ce_rule["id"]

            for bad_put_cmd in ("git\tstatus", "git\nstatus", "git\rstatus", "git\x00status", "git\x1bstatus"):
                st_bp, _, bp_body = gw.req(
                    "PUT",
                    f"/api/permissions/rules/{ce_id}",
                    {"name": "exact-git-status", "kind": "run_command", "command_pattern": bad_put_cmd, "exact_command": True, "action": "allow", "priority": 20, "enabled": True},
                )
                assert st_bp == 400, f"PUT exact command_pattern control char {bad_put_cmd!r} MUST be 400, got {st_bp}: {bp_body}"

            st_ok1, _, ok1 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "执行命令", "summary": "git status --short", "timeout_secs": 30},
            )
            assert st_ok1 == 200 and ok1.get("pending") is not True
            assert (ok1.get("audit") or ok1).get("matched_rule_name") == "exact-git-status"

            for non_exact in (
                "git  status --short",
                "git status --short && echo pwned",
                "git status --short\necho pwned",
                "git status --short; whoami",
                "git status --short | findstr x",
                "将运行命令 git status --short 并删除文件",
            ):
                st_ne, _, ne_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": "非精确命令", "summary": non_exact, "timeout_secs": 30},
                )
                assert st_ne == 200 and ne_body.get("pending") is True
                gw.req("POST", f"/api/permissions/{ne_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            st_sub, _, _ = gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "kw-cargo-check", "kind": "run_command", "command_pattern": "cargo check", "exact_command": False, "action": "allow", "priority": 25},
            )
            assert st_sub in (200, 201)
            st_sub_hit, _, sub_hit = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "关键词命中", "summary": "cargo check --all-targets", "timeout_secs": 30},
            )
            assert st_sub_hit == 200 and sub_hit.get("pending") is not True
            assert (sub_hit.get("audit") or sub_hit).get("matched_rule_name") == "kw-cargo-check"

            # 6) 18-thread concurrent mixed rule + audit atomic writes (0 .gb-tmp-* residue)
            def mixed_worker(idx):
                if idx < 12:
                    return gw.req(
                        "POST",
                        "/api/permissions/rules",
                        {"name": f"conc-rule-{idx}", "kind": "run_command", "command_pattern": f"conc-cmd-{idx}", "exact_command": False, "action": "allow", "priority": 60 + idx},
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

            rules_before = len(gw.req("GET", "/api/permissions/rules")[2].get("rules", []))
            audit_before = gw.req("GET", "/api/permissions/audit")[2].get("total", 0)
        finally:
            gw.close()

        # 7) Restart gateway -> rules & audit preserved
        gw2 = GatewayRunner(home, api_key="secret-tt200-ac3")
        try:
            assert len(gw2.req("GET", "/api/permissions/rules")[2].get("rules", [])) == rules_before
            assert gw2.req("GET", "/api/permissions/audit")[2].get("total", 0) == audit_before and audit_before > 0
        finally:
            gw2.close()

    return "AC3 verified: 18 unsafe paths POST+PUT, cmd/folder isolation, nested quoted-subcommand paths, quoted spaces, multi-target, tie-break, 18x atomic write & restart"


def test_ac4_audit_filters_clear_restart_and_cross_process_clear():
    with tempfile.TemporaryDirectory(prefix="tt200-ac4-") as tmp:
        shared_dir = Path(tmp) / "shared"
        shared_dir.mkdir(parents=True, exist_ok=True)
        shared_rules = shared_dir / "permission-rules.json"
        shared_audit = shared_dir / "permission-audit.json"

        gw = GatewayRunner(Path(tmp) / "gw1", api_key="secret-tt200-ac4", rules_path=shared_rules, audit_path=shared_audit)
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

            _, _, sim_m = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "手工审批项", "summary": "echo manual-skip-cmd", "timeout_secs": 30},
            )
            assert gw.req("POST", f"/api/permissions/{sim_m['prompt']['id']}/decision", {"decision": "skip", "reason": "手工跳过原因核验"})[0] == 200

            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            assert gw.req("POST", "/api/permissions/simulate", {"kind": "run_command", "title": "BypassCmd", "summary": "echo hello-audit-keyword"})[0] == 200
            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200

            st, _, perm_compat = gw.req("GET", "/api/permissions")
            assert st == 200
            for k in ("permission_mode", "project_timeout_secs", "timeout_action", "pending", "rules", "audit", "auto_approved_total", "auto_skipped_total"):
                assert k in perm_compat

            st, _, all_a = gw.req("GET", "/api/permissions/audit")
            assert st == 200 and all_a["total"] == 5
            rule_entries = [x for x in all_a["items"] if x.get("decision_source") == "rule"]
            assert len(rule_entries) == 3
            for fld in ("decision_source", "reason", "matched_rule_id", "matched_rule_name", "duration_ms"):
                assert fld in rule_entries[0]

            # Pre-truncation filtered count with limit=2: total=5, filtered=3, items=2
            st, _, f1 = gw.req("GET", "/api/permissions/audit?source=rule&kind=connect_folders&limit=2")
            assert st == 200 and f1["total"] == 5 and f1["filtered"] == 3 and len(f1["items"]) == 2

            # Combined decision + mode + case-insensitive q
            st, _, f2 = gw.req("GET", "/api/permissions/audit?decision=allow&mode=bypass&q=HELLO-AUDIT-KEYWORD")
            assert st == 200 and f2["filtered"] == 1 and len(f2["items"]) == 1

            # Manual source + UTF-8 Chinese reason q
            q_enc = urllib.parse.quote("手工跳过原因核验")
            st, _, f_man = gw.req("GET", f"/api/permissions/audit?source=manual&q={q_enc}")
            assert st == 200 and f_man["filtered"] == 1

            # Empty match
            st, _, f3 = gw.req("GET", "/api/permissions/audit?q=nonexistent-needle-200")
            assert st == 200 and f3["total"] == 5 and f3["filtered"] == 0 and len(f3["items"]) == 0

            # Cross-process clear test
            gw2 = GatewayRunner(Path(tmp) / "gw2", api_key="secret-tt200-ac4", rules_path=shared_rules, audit_path=shared_audit)
            try:
                assert gw2.req("GET", "/api/permissions/audit")[2]["total"] == 5
                assert gw2.req("DELETE", "/api/permissions/audit", use_auth=False)[0] == 401
                assert gw2.req("DELETE", "/api/permissions/audit")[0] == 200
                assert gw2.req("GET", "/api/permissions/audit")[2]["total"] == 0

                assert gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "connect_folders", "title": "跨进程清空后新增", "summary": r"允许访问以下文件夹： • E:\AuditAlpha\after_cross_clear", "timeout_secs": 30},
                )[0] == 200
            finally:
                gw2.close()
        finally:
            gw.close()

        gw3 = GatewayRunner(Path(tmp) / "gw3", api_key="secret-tt200-ac4", rules_path=shared_rules, audit_path=shared_audit)
        try:
            st, _, after_cross = gw3.req("GET", "/api/permissions/audit")
            assert st == 200 and after_cross["total"] == 1, (
                f"DEFECT: cross-process cleared audit entries resurrected! expected total=1, got {after_cross}"
            )
            assert "after_cross_clear" in str(after_cross["items"][0])
            assert gw3.req("DELETE", "/api/permissions/audit")[0] == 200
        finally:
            gw3.close()

        gw4 = GatewayRunner(Path(tmp) / "gw4", api_key="secret-tt200-ac4", rules_path=shared_rules, audit_path=shared_audit)
        try:
            assert gw4.req("GET", "/api/permissions/audit")[2]["total"] == 0
        finally:
            gw4.close()

    return "AC4 verified: extended AuditEntry fields, multi-filters + limit pre-truncation, DELETE clear, restart & cross-process clear non-resurrection"


if __name__ == "__main__":
    only = set(a.lower() for a in sys.argv[1:])
    cases = [
        ("ac3", "AC3: Rules CRUD, 18 unsafe paths, nested quoted-subcommand paths, multi-target & atomic persistence", test_ac3_rules_paths_nested_subcommands_multi_target_and_atomic_persistence),
        ("ac4", "AC4: Audit multi-filters, limit filtered count, DELETE clear, restart & cross-process clear", test_ac4_audit_filters_clear_restart_and_cross_process_clear),
    ]
    for key, label, fn in cases:
        if not only or key in only:
            run_case(label, fn)

    print("\n=== SUMMARY ===", flush=True)
    failed = [r for r in results if r[1] != "PASS"]
    for name, status, detail in results:
        print(f"  {status}: {name} | {detail}")
    sys.exit(1 if failed else 0)
