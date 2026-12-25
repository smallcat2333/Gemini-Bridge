use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    listener.local_addr().unwrap().port()
}

fn start_mock_cdp_server() -> u16 {
    let std_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cdp");
    let port = std_listener.local_addr().unwrap().port();
    std_listener
        .set_nonblocking(true)
        .expect("set nonblocking");
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("mock cdp rt");
        rt.block_on(async move {
            use futures_util::StreamExt;
            use tokio::io::AsyncWriteExt;
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut peek = [0u8; 2048];
                    let Ok(n) = stream.peek(&mut peek).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&peek[..n]);
                    if head.to_ascii_lowercase().contains("upgrade: websocket") {
                        if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                            while let Some(Ok(_)) = ws.next().await {}
                        }
                        return;
                    }
                    let mut drain = vec![0u8; n];
                    let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut drain).await;
                    let first_line = head.lines().next().unwrap_or("");
                    let body = if first_line.contains("/json/version") {
                        format!(
                            r#"{{"Browser":"HeadlessChrome/130.0.0.0","Protocol-Version":"1.3","User-Agent":"Mozilla/5.0","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/mock"}}"#
                        )
                    } else {
                        "[]".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
    });
    port
}

struct TestGateway {
    child: Child,
    port: u16,
    rules_path: PathBuf,
    audit_path: PathBuf,
}

impl TestGateway {
    fn start(temp_dir: PathBuf, api_key: &str, perm_mode: &str) -> Self {
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let port = pick_free_port();
        let cdp_port = start_mock_cdp_server();
        let rules_path = temp_dir.join("permission-rules.json");
        let audit_path = temp_dir.join("permission-audit.json");
        let accounts_path = temp_dir.join("accounts.json");

        let log_path = temp_dir.join("gw-stderr.log");
        let stderr_file = std::fs::File::create(&log_path).expect("create stderr log");
        let bin = env!("CARGO_BIN_EXE_gemini-bridge");
        let mut cmd = Command::new(bin);
        cmd.args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--cdp-port",
            &cdp_port.to_string(),
            "--headless",
            "--no-magpie-usage",
            "--permission-mode",
            perm_mode,
            "--api-key",
            api_key,
        ])
        .env("GEMINI_BRIDGE_PERMISSION_RULES_PATH", &rules_path)
        .env("GEMINI_BRIDGE_PERMISSION_AUDIT_PATH", &audit_path)
        .env("GEMINI_BRIDGE_ACCOUNTS_PATH", &accounts_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let child = cmd.spawn().expect("spawn gemini-bridge serve");
        let gw = Self {
            child,
            port,
            rules_path,
            audit_path,
        };
        gw.wait_ready(&log_path);
        gw
    }

    fn wait_ready(&self, log_path: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if let Ok((status, _)) = raw_http(self.port, "GET", "/health", &[], None) {
                if status == 200 {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        let log = std::fs::read_to_string(log_path).unwrap_or_default();
        panic!("gateway on port {} did not become ready in time. stderr:\n{}", self.port, log);
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn raw_http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if body.is_some() {
        stream.write_all(body_bytes)?;
    }

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let is_chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    let decoded_body = if is_chunked {
        decode_chunked(rest)
    } else {
        rest.to_string()
    };
    Ok((status, decoded_body))
}

fn decode_chunked(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((len_line, after)) = rest.split_once("\r\n") {
        let len_hex = len_line.split(';').next().unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(len_hex, 16) else {
            break;
        };
        if n == 0 {
            break;
        }
        if after.len() < n {
            out.push_str(after);
            break;
        }
        out.push_str(&after[..n]);
        rest = after[n..].strip_prefix("\r\n").unwrap_or(&after[n..]);
    }
    out
}

fn open_sse_stream(
    port: u16,
    headers: &[(&str, &str)],
) -> (u16, BufReader<TcpStream>) {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect sse");
    stream
        .set_read_timeout(Some(Duration::from_secs(6)))
        .expect("set sse read timeout");
    let mut req = format!(
        "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n"
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write sse req");
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("read status");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read header");
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
    }
    (status, reader)
}

fn read_next_sse_event(reader: &mut BufReader<TcpStream>) -> Option<(Option<String>, String, String)> {
    let mut id: Option<String> = None;
    let mut event = "message".to_string();
    let mut data_lines: Vec<String> = Vec::new();
    let mut saw_any = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        // Ignore chunk-size hex lines in HTTP/1.1 chunked responses
        if !trimmed.contains(':') && !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if trimmed.is_empty() {
            if saw_any && !data_lines.is_empty() {
                return Some((id, event, data_lines.join("\n")));
            }
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let val = v.strip_prefix(' ').unwrap_or(v);
            match k {
                "event" => {
                    event = val.to_string();
                    saw_any = true;
                }
                "id" => {
                    id = Some(val.to_string());
                    saw_any = true;
                }
                "data" => {
                    data_lines.push(val.to_string());
                    saw_any = true;
                }
                _ => {}
            }
        }
    }
}

#[test]
fn feat_261225_5_sse_auth_rules_approval_timeout_and_persistence_e2e() {
    let temp_dir = std::env::temp_dir().join(format!(
        "gb_feat5_e2e_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let api_key = "feat5-secret-key";
    let gw = TestGateway::start(temp_dir.clone(), api_key, "project");
    let auth_bearer = ("Authorization", "Bearer feat5-secret-key");
    let auth_xkey = ("x-api-key", api_key);

    // 1. AC1: /api/events rejects missing/invalid key with 401
    let (st_noauth, _) = raw_http(gw.port, "GET", "/api/events", &[], None).unwrap();
    assert_eq!(st_noauth, 401, "/api/events must require API key when configured");
    let (st_bad, _) = raw_http(
        gw.port,
        "GET",
        "/api/events",
        &[("Authorization", "Bearer wrong")],
        None,
    )
    .unwrap();
    assert_eq!(st_bad, 401);

    // 2. AC1: /api/events connects with x-api-key and sends initial snapshot
    let (st_sse, mut sse_reader) = open_sse_stream(gw.port, &[auth_xkey]);
    assert_eq!(st_sse, 200);
    let (_snap_id, snap_ev, snap_data) =
        read_next_sse_event(&mut sse_reader).expect("initial snapshot event");
    assert_eq!(snap_ev, "snapshot");
    let snap_val: Value = serde_json::from_str(&snap_data).unwrap();
    assert_eq!(snap_val["permission_mode"], "project");

    // 3. AC3: Path safety validation rejects traversal, UNC, device, relative paths
    for bad_path in [
        "E:\\Project\\..\\Secret",
        "\\\\?\\C:\\Windows",
        "\\\\.\\PhysicalDrive0",
        "\\\\server\\share\\dir",
        "relative\\dir",
        "C:drive-relative",
    ] {
        let body = json!({
            "name": "bad",
            "kind": "connect_folders",
            "path_prefix": bad_path,
            "action": "allow"
        })
        .to_string();
        let (st, _) =
            raw_http(gw.port, "POST", "/api/permissions/rules", &[auth_bearer], Some(&body))
                .unwrap();
        assert_eq!(st, 400, "path_prefix '{bad_path}' must be rejected with 400");
    }

    // 4. AC3: Rule CRUD + priority + boundary + multi-target safety
    let create_allow = json!({
        "name": "放行安全目录",
        "priority": 20,
        "kind": "connect_folders",
        "path_prefix": "E:/SafeWorkspace/",
        "action": "allow",
        "reason": "信任目录"
    })
    .to_string();
    let (st, resp_allow) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/rules",
        &[auth_bearer],
        Some(&create_allow),
    )
    .unwrap();
    assert_eq!(st, 201);
    let allow_val: Value = serde_json::from_str(&resp_allow).unwrap();
    let allow_rule_id = allow_val["rule"]["id"].as_str().unwrap().to_string();
    assert_eq!(allow_val["rule"]["path_prefix"], "E:\\SafeWorkspace");

    // Verify SSE broadcast for rules change
    let (ev_id_1, ev_name_1, _) =
        read_next_sse_event(&mut sse_reader).expect("rules changed event");
    assert_eq!(ev_name_1, "permission_rules_changed");
    let last_seen_id = ev_id_1.expect("event should have id");

    // Create higher-priority skip rule on sub-directory
    let create_skip = json!({
        "name": "拦截敏感子目录",
        "priority": 10,
        "kind": "connect_folders",
        "path_prefix": "E:\\SafeWorkspace\\Secrets",
        "action": "skip",
        "reason": "禁止访问密钥"
    })
    .to_string();
    let (st, _) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/rules",
        &[auth_bearer],
        Some(&create_skip),
    )
    .unwrap();
    assert_eq!(st, 201);
    let _ = read_next_sse_event(&mut sse_reader);

    // Simulate safe folder -> auto-allowed by rule
    let sim_safe = json!({
        "kind": "connect_folders",
        "title": "关联文件夹",
        "summary": "允许访问以下文件夹： • E:\\SafeWorkspace\\app"
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_safe),
    )
    .unwrap();
    assert_eq!(st, 200);
    let sim_safe_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(sim_safe_val["pending"], false);
    assert_eq!(sim_safe_val["decision"], "allow");
    assert_eq!(sim_safe_val["decision_source"], "rule");

    // Simulate secret subfolder -> auto-skipped by higher-priority rule
    let sim_secret = json!({
        "kind": "connect_folders",
        "title": "关联文件夹",
        "summary": "允许访问以下文件夹： • E:\\SafeWorkspace\\Secrets\\env"
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_secret),
    )
    .unwrap();
    assert_eq!(st, 200);
    let sim_sec_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(sim_sec_val["pending"], false);
    assert_eq!(sim_sec_val["decision"], "skip");
    assert_eq!(sim_sec_val["decision_source"], "rule");

    // Simulate sibling prefix E:\SafeWorkspace2 -> MUST NOT match allow rule -> suspends pending!
    let sim_boundary = json!({
        "kind": "connect_folders",
        "title": "关联文件夹",
        "summary": "允许访问以下文件夹： • E:\\SafeWorkspace2\\other",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_boundary),
    )
    .unwrap();
    assert_eq!(st, 200);
    let sim_bnd_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(sim_bnd_val["pending"], true);
    let pending_id = sim_bnd_val["prompt"]["id"].as_str().unwrap().to_string();
    assert!(sim_bnd_val["prompt"]["expires_at_ms"].as_u64().unwrap() > 0);

    // 5. AC2: Submit manual decision with custom reason and save_rule
    let dec_body = json!({
        "decision": "allow",
        "reason": "人工核验通过 SafeWorkspace2",
        "save_rule": { "scope": "dir", "name": "临时放行 SafeWorkspace2" }
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{pending_id}/decision"),
        &[auth_bearer],
        Some(&dec_body),
    )
    .unwrap();
    assert_eq!(st, 200);
    let dec_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(dec_val["decision"], "allow");
    assert_eq!(dec_val["saved_rule"]["path_prefix"], "E:\\SafeWorkspace2\\other");

    // 5b. RV438 P1 #1: RunCommand save_rule MUST preserve command_pattern and NEVER allow other commands in same dir
    let sim_cmd_1 = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "cargo test --manifest-path E:\\CmdDir\\Cargo.toml",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_1),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd1_id = serde_json::from_str::<Value>(&body).unwrap()["prompt"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{cmd1_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"allow","save_rule":{}}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd_dec_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        cmd_dec_val["saved_rule"]["exact_command"], true,
        "command save_rule must enforce exact_command matching: {cmd_dec_val}"
    );
    assert_eq!(
        cmd_dec_val["saved_rule"]["command_pattern"],
        "cargo test --manifest-path E:\\CmdDir\\Cargo.toml"
    );
    // Exact same command in same dir MUST auto-allow via the saved rule
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_1),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd1_repeat: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(cmd1_repeat["pending"], false);
    assert_eq!(cmd1_repeat["decision"], "allow");
    assert_eq!(cmd1_repeat["decision_source"], "rule");

    // RV444 P1 #1: Same approved prefix with APPENDED operation MUST NOT auto-allow!
    let sim_cmd_appended = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "cargo test --manifest-path E:\\CmdDir\\Cargo.toml && rm -rf E:\\CmdDir",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_appended),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd_app_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        cmd_app_val["pending"], true,
        "command containing approved prefix plus appended ops must NOT auto-allow: {cmd_app_val}"
    );
    let cmd_app_id = cmd_app_val["prompt"]["id"].as_str().unwrap().to_string();
    let (st, _) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{cmd_app_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"skip","reason":"拦截附加命令"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);

    // RV447 P1 #1: Meaningful consecutive whitespace in command/path must NOT be collapsed!
    let sim_cmd_space_2 = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "rm \"E:\\CmdDir\\a  b.txt\"",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_space_2),
    )
    .unwrap();
    assert_eq!(st, 200);
    let space2_id = serde_json::from_str::<Value>(&body).unwrap()["prompt"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{space2_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"allow","save_rule":{"scope":"command"}}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    let space2_dec: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(space2_dec["saved_rule"]["exact_command"], true);
    assert_eq!(
        space2_dec["saved_rule"]["command_pattern"],
        "rm \"E:\\CmdDir\\a  b.txt\""
    );
    // Single-space variant targets a DIFFERENT file and MUST NOT auto-allow!
    let sim_cmd_space_1 = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "rm \"E:\\CmdDir\\a b.txt\"",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_space_1),
    )
    .unwrap();
    assert_eq!(st, 200);
    let space1_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        space1_val["pending"], true,
        "single-space command variant must NOT match double-space exact rule: {space1_val}"
    );
    let space1_id = space1_val["prompt"]["id"].as_str().unwrap().to_string();
    let (st, _) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{space1_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"skip","reason":"拦截不同空格文件"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);

    // Control characters (e.g. tab/newline) in raw command must be refused BEFORE trimming
    let sim_cmd_ctrl = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "cargo test\t--manifest-path E:\\CmdDir\\Cargo.toml",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_ctrl),
    )
    .unwrap();
    assert_eq!(st, 200);
    let ctrl_id = serde_json::from_str::<Value>(&body).unwrap()["prompt"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{ctrl_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"allow","save_rule":{"scope":"command"}}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    let ctrl_dec: Value = serde_json::from_str(&body).unwrap();
    assert!(ctrl_dec["saved_rule"].is_null());
    assert!(ctrl_dec["rule_error"].as_str().is_some());

    // Truncated command summary ending with ellipsis must be refused for quick save_rule
    let sim_cmd_trunc = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "cargo test --manifest-path E:\\CmdDir\\Cargo.toml ...",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_trunc),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd_trunc_id = serde_json::from_str::<Value>(&body).unwrap()["prompt"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{cmd_trunc_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"allow","save_rule":{"scope":"command"}}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    let trunc_dec: Value = serde_json::from_str(&body).unwrap();
    assert!(trunc_dec["saved_rule"].is_null());
    assert!(trunc_dec["rule_error"].as_str().is_some());

    // A DIFFERENT command mentioning the same directory E:\CmdDir must NOT be auto-allowed!
    let sim_cmd_2 = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "rm -rf E:\\CmdDir\\Cargo.toml",
        "timeout_secs": 30
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_cmd_2),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd2_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        cmd2_val["pending"], true,
        "different command in same dir must NOT be auto-allowed by previous command rule"
    );
    let cmd2_id = cmd2_val["prompt"]["id"].as_str().unwrap().to_string();
    // Unknown scope in save_rule must NOT create a wildcard rule
    let (st, body) = raw_http(
        gw.port,
        "POST",
        &format!("/api/permissions/{cmd2_id}/decision"),
        &[auth_bearer],
        Some(r#"{"decision":"skip","save_rule":{"scope":"bogus_scope"}}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    let cmd2_dec: Value = serde_json::from_str(&body).unwrap();
    assert!(cmd2_dec["saved_rule"].is_null());
    assert!(cmd2_dec["rule_error"].as_str().is_some());

    // 6. AC2: Config validation + timeout auto-skip closed loop
    let (st_bad_cfg, _) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/config",
        &[auth_bearer],
        Some(r#"{"project_timeout_secs":1}"#),
    )
    .unwrap();
    assert_eq!(st_bad_cfg, 400);

    let (st_cfg, _) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/config",
        &[auth_bearer],
        Some(r#"{"project_timeout_secs":5,"timeout_action":"skip"}"#),
    )
    .unwrap();
    assert_eq!(st_cfg, 200);

    let sim_timeout = json!({
        "kind": "run_command",
        "title": "命令执行",
        "summary": "echo timeout-check-marker",
        "timeout_secs": 5
    })
    .to_string();
    let (st, body) = raw_http(
        gw.port,
        "POST",
        "/api/permissions/simulate",
        &[auth_bearer],
        Some(&sim_timeout),
    )
    .unwrap();
    assert_eq!(st, 200);
    let sim_to_val: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(sim_to_val["pending"], true);

    // Wait for 5s timeout auto-skip to settle
    std::thread::sleep(Duration::from_millis(5500));

    // 7. AC4: Audit filtering by source=timeout & q=timeout-check-marker
    let (st, audit_timeout_body) = raw_http(
        gw.port,
        "GET",
        "/api/permissions/audit?source=timeout&q=timeout-check-marker",
        &[auth_bearer],
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let audit_to_val: Value = serde_json::from_str(&audit_timeout_body).unwrap();
    assert_eq!(audit_to_val["filtered"], 1);
    assert_eq!(audit_to_val["items"][0]["decision"], "skip");
    assert_eq!(audit_to_val["items"][0]["decision_source"], "timeout");

    // Filter manual decisions
    let (st, audit_manual_body) = raw_http(
        gw.port,
        "GET",
        "/api/permissions/audit?source=manual&decision=allow&q=SafeWorkspace2",
        &[auth_bearer],
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let audit_man_val: Value = serde_json::from_str(&audit_manual_body).unwrap();
    assert_eq!(audit_man_val["filtered"], 1);
    assert_eq!(
        audit_man_val["items"][0]["reason"],
        "人工核验通过 SafeWorkspace2"
    );

    // Verify limit truncates returned items while preserving true pre-limit filtered count
    let (st, audit_limit_body) = raw_http(
        gw.port,
        "GET",
        "/api/permissions/audit?source=rule&kind=connect_folders&limit=1",
        &[auth_bearer],
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let audit_lim_val: Value = serde_json::from_str(&audit_limit_body).unwrap();
    assert_eq!(audit_lim_val["filtered"], 2);
    assert_eq!(audit_lim_val["items"].as_array().unwrap().len(), 1);

    // 8. AC1: Reconnect /api/events with Last-Event-ID receives snapshot & missed events
    drop(sse_reader);
    let (st_reconn, mut sse_reconn) = open_sse_stream(
        gw.port,
        &[auth_bearer, ("Last-Event-ID", last_seen_id.as_str())],
    );
    assert_eq!(st_reconn, 200);
    let (_, ev_reconn, data_reconn) =
        read_next_sse_event(&mut sse_reconn).expect("reconnect snapshot");
    assert_eq!(ev_reconn, "snapshot");
    let reconn_val: Value = serde_json::from_str(&data_reconn).unwrap();
    assert!(reconn_val["rules"].as_array().unwrap().len() >= 3);
    assert!(reconn_val["audit"].as_array().unwrap().len() >= 4);
    drop(sse_reconn);

    // 9. AC3: Update & Delete rule, then restart gateway to verify atomic disk persistence
    let upd_body = json!({
        "name": "更新后的安全目录规则",
        "priority": 15,
        "kind": "connect_folders",
        "path_prefix": "E:\\SafeWorkspace",
        "action": "allow",
        "enabled": false,
        "reason": "已临时停用"
    })
    .to_string();
    let (st, _) = raw_http(
        gw.port,
        "PUT",
        &format!("/api/permissions/rules/{allow_rule_id}"),
        &[auth_bearer],
        Some(&upd_body),
    )
    .unwrap();
    assert_eq!(st, 200);

    let rules_file = gw.rules_path.clone();
    let audit_file = gw.audit_path.clone();
    assert!(rules_file.is_file(), "rules file must be atomically persisted");
    assert!(audit_file.is_file(), "audit file must be atomically persisted");
    gw.stop();

    // Restart fresh gateway pointing at same persisted files
    let gw2 = TestGateway::start(temp_dir.clone(), api_key, "project");
    let (st, rules_after) =
        raw_http(gw2.port, "GET", "/api/permissions/rules", &[auth_bearer], None).unwrap();
    assert_eq!(st, 200);
    let rules_after_val: Value = serde_json::from_str(&rules_after).unwrap();
    let rules_arr = rules_after_val["rules"].as_array().unwrap();
    assert_eq!(rules_arr.len(), 5);
    assert!(
        rules_arr.iter().any(|r| {
            r["exact_command"] == true && r["command_pattern"] == "rm \"E:\\CmdDir\\a  b.txt\""
        }),
        "exact whitespace-sensitive command rule must persist verbatim across restart"
    );
    let updated_entry = rules_arr
        .iter()
        .find(|r| r["id"] == allow_rule_id)
        .expect("updated rule persisted across restart");
    assert_eq!(updated_entry["name"], "更新后的安全目录规则");
    assert_eq!(updated_entry["enabled"], false);

    let (st, audit_after) =
        raw_http(gw2.port, "GET", "/api/permissions/audit", &[auth_bearer], None).unwrap();
    assert_eq!(st, 200);
    let audit_after_val: Value = serde_json::from_str(&audit_after).unwrap();
    assert!(audit_after_val["total"].as_u64().unwrap() >= 4);

    // Delete rule and clear audit
    let (st, _) = raw_http(
        gw2.port,
        "DELETE",
        &format!("/api/permissions/rules/{allow_rule_id}"),
        &[auth_bearer],
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let (st, _) =
        raw_http(gw2.port, "DELETE", "/api/permissions/audit", &[auth_bearer], None).unwrap();
    assert_eq!(st, 200);

    gw2.stop();
    let _ = std::fs::remove_dir_all(&temp_dir);
}
