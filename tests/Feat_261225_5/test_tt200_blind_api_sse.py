import http.client
import json
import socket
import sys
import tempfile
import time
import traceback
from pathlib import Path

from tt200_helpers import GatewayRunner, SseClient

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


def test_ac1_sse_auth_cors_reconnect_and_lag():
    with tempfile.TemporaryDirectory(prefix="tt200-ac1-") as tmp:
        gw = GatewayRunner(Path(tmp) / "auth", api_key="secret-tt200-ac1")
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
            c_x = SseClient(gw.port, headers={"x-api-key": "secret-tt200-ac1"})
            assert c_x.status_code == 200 and "text/event-stream" in (c_x.content_type or "")
            snap1 = c_x.next_event(timeout=5)
            assert snap1["event"] == "snapshot"
            d = snap1["data"]
            for k in ("permission_mode", "project_timeout_secs", "timeout_action", "pending", "rules", "audit"):
                assert k in d, f"snapshot missing '{k}'"
            c_x.close()

            # 2) Bearer auth + live events sequence monotonicity
            c_b = SseClient(gw.port, headers={"Authorization": "Bearer secret-tt200-ac1"})
            assert c_b.status_code == 200
            snap_b = c_b.next_event(timeout=5)
            assert snap_b["event"] == "snapshot"
            seen_ids = [int(snap_b["id"])] if (snap_b["id"] and str(snap_b["id"]).isdigit()) else []

            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            seen_ids.append(int(c_b.wait_for(lambda e: e["event"] == "permission_mode_changed")[0]["id"]))

            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200
            seen_ids.append(int(c_b.wait_for(lambda e: e["event"] == "permission_mode_changed")[0]["id"]))

            st, _, sim_ev = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "SSE序号", "summary": "echo sse-200", "timeout_secs": 30},
            )
            assert st == 200 and sim_ev.get("pending") is True
            pid = sim_ev["prompt"]["id"]
            seen_ids.append(int(c_b.wait_for(lambda e: e["event"] == "permission_pending")[0]["id"]))

            assert gw.req("POST", f"/api/permissions/{pid}/decision", {"decision": "skip", "reason": "seq"})[0] == 200
            seen_ids.append(int(c_b.wait_for(lambda e: e["event"] == "permission_resolved")[0]["id"]))

            for idx in range(1, len(seen_ids)):
                assert seen_ids[idx] >= seen_ids[idx - 1], f"Non-monotonic IDs: {seen_ids}"
            last_id = seen_ids[-1]
            c_b.close()

            # 3) Disconnect -> mutate -> Last-Event-ID reconnect without stale overwrite
            assert gw.req("POST", "/api/permissions/mode", {"mode": "bypass"})[0] == 200
            assert gw.req("POST", "/api/permissions/mode", {"mode": "project"})[0] == 200
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "reconnect-rule-tt200", "kind": "connect_folders", "path_prefix": r"E:\TT200Rec", "action": "allow", "priority": 10},
            )[0] in (200, 201)
            _, _, p_resp = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "重连挂起", "summary": "echo rec-200", "timeout_secs": 40},
            )
            rec_pid = p_resp["prompt"]["id"]

            c_rec = SseClient(gw.port, headers={"Authorization": "Bearer secret-tt200-ac1", "Last-Event-ID": str(last_id)})
            assert c_rec.status_code == 200
            ev_first = c_rec.next_event(timeout=5)
            assert ev_first["event"] == "snapshot"
            snap_data = ev_first["data"]
            assert snap_data.get("permission_mode") == "project"
            assert any(r.get("name") == "reconnect-rule-tt200" for r in snap_data.get("rules", []))
            assert any(p.get("id") == rec_pid for p in snap_data.get("pending", []))
            snap_id = int(ev_first["id"]) if (ev_first["id"] and str(ev_first["id"]).isdigit()) else last_id
            for qev in c_rec.drain_events(0.35):
                if qev["id"] and str(qev["id"]).isdigit():
                    assert int(qev["id"]) >= snap_id, f"Stale event {qev} after snapshot {snap_id}"
                if qev["event"] == "permission_mode_changed" and isinstance(qev["data"], dict):
                    assert (qev["data"].get("permission_mode") or qev["data"].get("mode")) != "bypass"

            assert gw.req("POST", f"/api/permissions/{rec_pid}/decision", {"decision": "skip", "reason": "cleanup"})[0] == 200
            ev_after, _ = c_rec.wait_for(lambda e: e["event"] == "permission_resolved")
            if ev_after["id"] and str(ev_after["id"]).isdigit():
                assert int(ev_after["id"]) > snap_id
            c_rec.close()

            # 4) Malformed / extreme Last-Event-ID resilience
            for bad_id in ("", "not-a-number", "0", "-5", "999999999999"):
                c_inv = SseClient(gw.port, headers={"Authorization": "Bearer secret-tt200-ac1", "Last-Event-ID": bad_id})
                assert c_inv.status_code == 200, f"Last-Event-ID={bad_id!r} got {c_inv.status_code}"
                assert c_inv.next_event(timeout=5)["event"] == "snapshot"
                c_inv.close()

            # 5) Slow consumer lag recovery (220 burst events)
            c_slow = SseClient(gw.port, headers={"Authorization": "Bearer secret-tt200-ac1"}, read_paused=True)
            assert c_slow.status_code == 200
            conn = http.client.HTTPConnection("127.0.0.1", gw.port, timeout=10)
            conn.connect()
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            hdrs_ka = {"Authorization": "Bearer secret-tt200-ac1", "Content-Type": "application/json", "Connection": "keep-alive"}
            for i in range(220):
                conn.request("POST", "/api/permissions/mode", body=json.dumps({"mode": "bypass" if i % 2 == 0 else "project"}), headers=hdrs_ka)
                r = conn.getresponse()
                r.read()
                assert r.status == 200
            conn.close()
            c_slow.resume()
            time.sleep(0.4)
            assert gw.req(
                "POST",
                "/api/permissions/rules",
                {"name": "post-lag-tt200", "kind": "connect_folders", "path_prefix": r"E:\TT200PostLag", "action": "allow", "priority": 20},
            )[0] in (200, 201)
            _, seen_lag = c_slow.wait_for(
                lambda e: e["event"] == "permission_rules_changed"
                or (
                    e["event"] == "snapshot"
                    and any(r.get("name") == "post-lag-tt200" for r in (e["data"].get("rules", []) if isinstance(e["data"], dict) else []))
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

    return "AC1 verified: 401/200 auth, CORS 403/200, monotonic IDs, Last-Event-ID non-overwrite & lag resync"


def test_ac2_pending_exact_cmd_kind_isolation_timeouts_and_modes():
    with tempfile.TemporaryDirectory(prefix="tt200-ac2-") as tmp:
        gw = GatewayRunner(Path(tmp), api_key="secret-tt200-ac2")
        sse = SseClient(gw.port, headers={"Authorization": "Bearer secret-tt200-ac2"})
        try:
            _ = sse.next_event(timeout=5)

            # 1) Config auth & boundaries
            assert gw.req("POST", "/api/permissions/config", {"project_timeout_secs": 30}, use_auth=False)[0] == 401
            for bad_secs in (0, 4, 601, 9999):
                assert gw.req("POST", "/api/permissions/config", {"project_timeout_secs": bad_secs})[0] == 400
            assert gw.req("POST", "/api/permissions/config", {"timeout_action": "auto_allow"})[0] == 400
            for ok_secs in (5, 600, 30):
                st, _, body = gw.req("POST", "/api/permissions/config", {"project_timeout_secs": ok_secs, "timeout_action": "skip"})
                assert st == 200 and body.get("project_timeout_secs") == ok_secs

            # 2) Simulate auth, prompt metadata, aliases deny/reject, duplicate 404, invalid 400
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
                assert gw.req("POST", f"/api/permissions/{pid}/decision", {"decision": "allow"})[0] == 404
            assert gw.req("POST", "/api/permissions/nonexistent-200/decision", {"decision": "allow"})[0] == 404
            assert gw.req("POST", "/api/permissions/nonexistent-200/decision", {"decision": "maybe"})[0] == 400

            # 3) Exact-command save_rule: char-by-char whitespace + injection + control chars
            cmd_double_space = "python -c 'print(1  2)'"
            cmd_single_space = "python -c 'print(1 2)'"
            st_c, _, sim_ws = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "双空格精确命令", "summary": cmd_double_space, "timeout_secs": 30},
            )
            assert st_c == 200 and sim_ws.get("pending") is True
            st_cd, _, cd_body = gw.req(
                "POST",
                f"/api/permissions/{sim_ws['prompt']['id']}/decision",
                {"decision": "allow", "reason": "沉淀双空格精确命令", "save_rule": {"enabled": True}},
            )
            assert st_cd == 200, f"save_rule failed: {st_cd} {cd_body}"

            st_h, _, hit_same = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "双空格复验", "summary": cmd_double_space, "timeout_secs": 30},
            )
            assert st_h == 200 and hit_same.get("pending") is not True
            assert (hit_same.get("audit") or hit_same).get("decision_source") == "rule"

            st_diff, _, diff_ws = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "单空格差异复验", "summary": cmd_single_space, "timeout_secs": 30},
            )
            assert st_diff == 200 and diff_ws.get("pending") is True, (
                f"DEFECT: single-space cmd {cmd_single_space!r} matched double-space rule: {diff_ws}"
            )
            gw.req("POST", f"/api/permissions/{diff_ws['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            for bad_variant in (
                f"{cmd_double_space} && rm -rf /",
                f"{cmd_double_space}; whoami",
                f"{cmd_double_space}\nwhoami",
                f"{cmd_double_space}\t--extra",
            ):
                st_v, _, v_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": "注入变体", "summary": bad_variant, "timeout_secs": 30},
                )
                assert st_v == 200 and v_body.get("pending") is True, (
                    f"SECURITY DEFECT: variant {bad_variant!r} falsely auto-allowed: {v_body}"
                )
                gw.req("POST", f"/api/permissions/{v_body['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 3b) save_rule kind isolation: run_command referencing a folder must NOT auto-allow connect_folders
            cmd_with_dir = r'''powershell -Command "dir 'E:\TT200CmdOnly\sub'"'''
            st_cd1, _, sim_cd1 = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "含目录命令沉淀", "summary": cmd_with_dir, "timeout_secs": 30},
            )
            assert st_cd1 == 200 and sim_cd1.get("pending") is True
            assert gw.req(
                "POST",
                f"/api/permissions/{sim_cd1['prompt']['id']}/decision",
                {"decision": "allow", "reason": "仅放行该命令", "save_rule": {"enabled": True}},
            )[0] == 200
            st_cf_chk, _, cf_chk = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "connect_folders", "title": "同名文件夹请求", "summary": r"允许访问以下文件夹： • E:\TT200CmdOnly\sub", "timeout_secs": 30},
            )
            assert st_cf_chk == 200 and cf_chk.get("pending") is True, (
                f"DEFECT: run_command save_rule leaked into connect_folders: {cf_chk}"
            )
            gw.req("POST", f"/api/permissions/{cf_chk['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 3c) Control chars rejected 400 in exact command_pattern & never persisted via save_rule
            for bad_cmd_ctrl in ("git\tstatus", "git\nstatus", "git\rstatus", "git\x00status", "git\x1bstatus"):
                st_r1, _, b1 = gw.req(
                    "POST",
                    "/api/permissions/rules",
                    {"name": "bad-ctrl-exact", "kind": "run_command", "command_pattern": bad_cmd_ctrl, "exact_command": True, "action": "allow"},
                )
                assert st_r1 == 400, f"exact command_pattern control char {bad_cmd_ctrl!r} MUST be 400, got {st_r1}: {b1}"

            st_ctrl_sim, _, ctrl_sim = gw.req(
                "POST",
                "/api/permissions/simulate",
                {"kind": "run_command", "title": "含换行命令", "summary": "echo hello\nwhoami", "timeout_secs": 30},
            )
            assert st_ctrl_sim == 200 and ctrl_sim.get("pending") is True
            st_ctrl_dec, _, _ = gw.req(
                "POST",
                f"/api/permissions/{ctrl_sim['prompt']['id']}/decision",
                {"decision": "allow", "reason": "尝试沉淀含控制符命令", "save_rule": {"enabled": True}},
            )
            rules_now = gw.req("GET", "/api/permissions/rules")[2].get("rules", [])
            for r in rules_now:
                val = r.get("command_pattern") or ""
                assert not any(ord(ch) < 32 or ord(ch) == 127 for ch in val), (
                    f"DEFECT: control char persisted in rule command_pattern: {r}"
                )
            if st_ctrl_dec != 200:
                gw.req("POST", f"/api/permissions/{ctrl_sim['prompt']['id']}/decision", {"decision": "skip", "reason": "cleanup"})

            # 4) Timeout auto-handling: skip & block (5s)
            for t_action in ("skip", "block"):
                assert gw.req("POST", "/api/permissions/config", {"project_timeout_secs": 5, "timeout_action": t_action})[0] == 200
                st_to, _, to_body = gw.req(
                    "POST",
                    "/api/permissions/simulate",
                    {"kind": "run_command", "title": f"超时-{t_action}", "summary": f"tt200-timeout-{t_action}"},
                )
                assert st_to == 200 and to_body.get("pending") is True
                to_pid = to_body["prompt"]["id"]
                sse.wait_for(
                    lambda e: e["event"] == "permission_resolved"
                    and (e["data"].get("id") == to_pid or f"tt200-timeout-{t_action}" in str(e["data"])),
                    timeout=9,
                )
                assert len(gw.req("GET", "/api/permissions")[2].get("pending", [])) == 0
                st_a, _, a_body = gw.req("GET", f"/api/permissions/audit?source=timeout&q=tt200-timeout-{t_action}")
                assert st_a == 200 and a_body.get("filtered", 0) >= 1
                to_entry = a_body["items"][0]
                assert to_entry.get("decision_source") == "timeout"
                assert isinstance(to_entry.get("duration_ms"), int) and to_entry["duration_ms"] >= 4000
                assert gw.req("POST", f"/api/permissions/{to_pid}/decision", {"decision": "allow"})[0] == 404

            # 5) Non-project modes regression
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

    return "AC2 verified: config bounds, aliases, exact-cmd whitespace/ctrl-char safety, kind isolation, timeouts & non-project modes"


if __name__ == "__main__":
    only = set(a.lower() for a in sys.argv[1:])
    cases = [
        ("ac1", "AC1: SSE auth, CORS, monotonic IDs, Last-Event-ID non-overwrite & lag resync", test_ac1_sse_auth_cors_reconnect_and_lag),
        ("ac2", "AC2: Pending prompt, exact-cmd safety, kind isolation, timeouts & modes", test_ac2_pending_exact_cmd_kind_isolation_timeouts_and_modes),
    ]
    for key, label, fn in cases:
        if not only or key in only:
            run_case(label, fn)

    print("\n=== SUMMARY ===", flush=True)
    failed = [r for r in results if r[1] != "PASS"]
    for name, status, detail in results:
        print(f"  {status}: {name} | {detail}")
    sys.exit(1 if failed else 0)
